"""Unit tests for stdlib-only `s5r.schema`."""

from __future__ import annotations

import enum
import unittest
from dataclasses import dataclass
from typing import Annotated, Any, Literal, Optional, TypedDict

from s5r import WorkerInvocationContext, parse_docstring, schema_from_callable


class _Color(enum.Enum):
    RED = "red"
    GREEN = "green"


class _FilterOptions(TypedDict, total=False):
    case_sensitive: bool
    limit: int


@dataclass
class _RangeConfig:
    start: int
    end: int = 10


@dataclass
class _Point:
    x: int
    y: int


@dataclass
class _Segment:
    start: _Point
    end: _Point


@dataclass
class _RecursiveNode:
    value: int
    next: _RecursiveNode | None = None


class _RecursiveDict(TypedDict, total=False):
    label: str
    child: _RecursiveDict


class SchemaGeneratorTest(unittest.TestCase):
    def test_google_numpy_and_sphinx_docstrings(self) -> None:
        google = """
        Search workspace files.

        Args:
            query (str): Pattern to search for.
            max_results: Maximum matches returned.

        Returns:
            Formatted search output.
        """
        summary, params = parse_docstring(google)
        self.assertEqual(summary, "Search workspace files.")
        self.assertEqual(
            params,
            {
                "query": "Pattern to search for.",
                "max_results": "Maximum matches returned.",
            },
        )

        numpy = """
        Count matching lines.

        Parameters
        ----------
        path : str
            Relative workspace file path.
        recursive : bool
            Recurse into subdirectories.
        """
        summary, params = parse_docstring(numpy)
        self.assertEqual(summary, "Count matching lines.")
        self.assertEqual(
            params,
            {
                "path": "Relative workspace file path.",
                "recursive": "Recurse into subdirectories.",
            },
        )

        sphinx = """
        Fetch item metadata.

        :param item_id: Target item identifier.
        :param include_raw: Attach raw JSON payload.
        :returns: Metadata dict.
        """
        summary, params = parse_docstring(sphinx)
        self.assertEqual(summary, "Fetch item metadata.")
        self.assertEqual(
            params,
            {
                "item_id": "Target item identifier.",
                "include_raw": "Attach raw JSON payload.",
            },
        )

    def test_primitives_collections_unions_enums_and_nested_structures(self) -> None:
        def search(
            ctx: WorkerInvocationContext,
            query: Annotated[str, "Override annotated query description"],
            tags: list[str],
            weights: dict[str, float],
            color: _Color,
            mode: Literal["fast", "full"] = "fast",
            limit: Optional[int] = None,
            filters: _FilterOptions | None = None,
            window: _RangeConfig | None = None,
        ) -> str:
            """Find items.

            Args:
                query: Docstring query description.
                tags: Tags filter.
            """
            return ""

        schema, takes_context = schema_from_callable(search)
        self.assertTrue(takes_context)
        self.assertEqual(schema["type"], "object")
        self.assertEqual(schema["required"], ["query", "tags", "weights", "color"])
        props = schema["properties"]
        self.assertNotIn("ctx", props)
        self.assertEqual(
            props["query"],
            {"type": "string", "description": "Override annotated query description"},
        )
        self.assertEqual(
            props["tags"],
            {
                "type": "array",
                "items": {"type": "string"},
                "description": "Tags filter.",
            },
        )
        self.assertEqual(
            props["weights"],
            {"type": "object", "additionalProperties": {"type": "number"}},
        )
        self.assertEqual(props["color"], {"type": "string", "enum": ["red", "green"]})
        self.assertEqual(props["mode"], {"type": "string", "enum": ["fast", "full"]})
        self.assertEqual(
            props["limit"], {"anyOf": [{"type": "integer"}, {"type": "null"}]}
        )
        self.assertEqual(
            props["filters"],
            {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "case_sensitive": {"type": "boolean"},
                            "limit": {"type": "integer"},
                        },
                    },
                    {"type": "null"},
                ]
            },
        )
        self.assertEqual(
            props["window"],
            {
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "start": {"type": "integer"},
                            "end": {"type": "integer"},
                        },
                        "required": ["start"],
                    },
                    {"type": "null"},
                ]
            },
        )

    def test_rejects_variadics_and_tracks_contextless_functions(self) -> None:
        def no_ctx(text: str) -> str:
            return text

        schema, takes_context = schema_from_callable(no_ctx)
        self.assertFalse(takes_context)
        self.assertEqual(schema["required"], ["text"])

        def bad_args(*args: str) -> str:
            return ""

        with self.assertRaises(TypeError):
            schema_from_callable(bad_args)

    def test_typed_context_param_is_not_hijacked_as_worker_context(self) -> None:
        def with_str_context(context: str, query: str) -> str:
            return f"{context}:{query}"

        schema, takes_context = schema_from_callable(with_str_context)
        self.assertFalse(takes_context)
        self.assertEqual(schema["required"], ["context", "query"])
        self.assertEqual(schema["properties"]["context"], {"type": "string"})

        def with_int_ctx(ctx: int, query: str) -> str:
            return f"{ctx}:{query}"

        schema, takes_context = schema_from_callable(with_int_ctx)
        self.assertFalse(takes_context)
        self.assertEqual(schema["required"], ["ctx", "query"])
        self.assertEqual(schema["properties"]["ctx"], {"type": "integer"})

        def with_untyped_context(context, query: str) -> str:
            return query

        schema, takes_context = schema_from_callable(with_untyped_context)
        self.assertTrue(takes_context)
        self.assertNotIn("context", schema["properties"])
        self.assertEqual(schema["required"], ["query"])

        def with_any_ctx(ctx: Any, query: str) -> str:
            return query

        schema, takes_context = schema_from_callable(with_any_ctx)
        self.assertTrue(takes_context)
        self.assertNotIn("ctx", schema["properties"])

    def test_recursive_types_raise_type_error_while_dags_succeed(self) -> None:
        def dag_tool(seg: _Segment) -> str:
            return ""

        schema, _ = schema_from_callable(dag_tool)
        self.assertEqual(schema["properties"]["seg"]["required"], ["start", "end"])
        self.assertEqual(
            schema["properties"]["seg"]["properties"]["start"]["required"], ["x", "y"]
        )

        def recursive_dc(node: _RecursiveNode) -> str:
            return ""

        with self.assertRaises(TypeError) as dc_err:
            schema_from_callable(recursive_dc)
        self.assertIn("recursive", str(dc_err.exception))

        def recursive_td(node: _RecursiveDict) -> str:
            return ""

        with self.assertRaises(TypeError) as td_err:
            schema_from_callable(recursive_td)
        self.assertIn("recursive", str(td_err.exception))

    def test_unresolvable_return_annotation_preserves_parameter_hints(self) -> None:
        def tool_with_missing_return(query: str, count: int = 3) -> "MissingReturnType":  # type: ignore[name-defined]
            return None  # type: ignore[return-value]

        schema, takes_context = schema_from_callable(tool_with_missing_return)
        self.assertFalse(takes_context)
        self.assertEqual(schema["required"], ["query"])
        self.assertEqual(schema["properties"]["query"], {"type": "string"})
        self.assertEqual(schema["properties"]["count"], {"type": "integer"})


if __name__ == "__main__":
    unittest.main()
