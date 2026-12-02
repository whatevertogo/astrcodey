"""Unit tests for stdlib-only `s5r.schema`."""

from __future__ import annotations

import enum
import unittest
from dataclasses import dataclass
from typing import Annotated, Literal, Optional, TypedDict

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


if __name__ == "__main__":
    unittest.main()
