"""Stdlib-only JSON Schema generator and docstring parser for `@worker.tool`."""

from __future__ import annotations

import collections.abc
import dataclasses
import enum
import inspect
import logging
import re
import sys
import types
import typing
from typing import Any, Callable, Mapping

from .context import WorkerInvocationContext

_logger = logging.getLogger(__name__)

_REQUIRED_TYPING = getattr(typing, "Required", None)
_NOT_REQUIRED_TYPING = getattr(typing, "NotRequired", None)
_UNION_TYPE = getattr(types, "UnionType", None)

_GOOGLE_SECTION_RE = re.compile(
    r"^(Args|Arguments|Parameters|Returns|Return|Raises|Yields|Note|Notes|Example|Examples)\s*:\s*$"
)
_GOOGLE_PARAM_RE = re.compile(r"^\s{2,}([A-Za-z_]\w*)(?:\s*\([^)]*\))?\s*:\s*(.*)$")
_SPHINX_PARAM_RE = re.compile(r"^:(?:param|parameter|arg|argument)\s+([A-Za-z_]\w*)\s*:\s*(.*)$")
_SPHINX_META_RE = re.compile(r"^:(?:type|rtype|returns?|raises?)\b.*:")
_NUMPY_PARAM_RE = re.compile(r"^([A-Za-z_]\w*)(?:\s*:\s*.*)?$")


def parse_docstring(doc: str | None) -> tuple[str, dict[str, str]]:
    """Extract summary prose and parameter descriptions from Google, NumPy, or Sphinx docstrings."""
    if not doc:
        return "", {}
    cleaned = inspect.cleandoc(doc)
    lines = cleaned.splitlines()
    if not lines:
        return "", {}

    summary_lines: list[str] = []
    params: dict[str, str] = {}

    i = 0
    in_summary = True
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()

        # Sphinx `:param name: ...`
        sphinx_match = _SPHINX_PARAM_RE.match(stripped)
        if sphinx_match:
            in_summary = False
            pname, first = sphinx_match.group(1), sphinx_match.group(2).strip()
            parts = [first] if first else []
            i += 1
            while i < len(lines):
                nxt = lines[i]
                nxt_stripped = nxt.strip()
                if (
                    not nxt_stripped
                    or _SPHINX_PARAM_RE.match(nxt_stripped)
                    or _SPHINX_META_RE.match(nxt_stripped)
                ):
                    break
                if nxt.startswith((" ", "\t")):
                    parts.append(nxt_stripped)
                    i += 1
                else:
                    break
            params[pname] = " ".join(parts).strip()
            continue

        if _SPHINX_META_RE.match(stripped):
            in_summary = False
            i += 1
            continue

        # NumPy section heading (`Parameters\n----------`)
        if (
            i + 1 < len(lines)
            and stripped in ("Parameters", "Returns", "Raises", "Notes", "Examples")
            and len(lines[i + 1].strip()) >= 3
            and set(lines[i + 1].strip()) <= {"-", "="}
        ):
            in_summary = False
            section_name = stripped
            i += 2
            while i < len(lines):
                if (
                    i + 1 < len(lines)
                    and lines[i].strip()
                    and len(lines[i + 1].strip()) >= 3
                    and set(lines[i + 1].strip()) <= {"-", "="}
                ):
                    break
                cur = lines[i]
                if section_name == "Parameters" and cur.strip() and not cur.startswith((" ", "\t")):
                    m = _NUMPY_PARAM_RE.match(cur.strip())
                    if m:
                        pname = m.group(1)
                        parts: list[str] = []
                        i += 1
                        while i < len(lines):
                            body = lines[i]
                            if not body.strip():
                                i += 1
                                break
                            if not body.startswith((" ", "\t")):
                                break
                            parts.append(body.strip())
                            i += 1
                        params[pname] = " ".join(parts).strip()
                        continue
                i += 1
            continue

        # Google section (`Args:`, `Parameters:`, `Returns:`, ...)
        google_match = _GOOGLE_SECTION_RE.match(stripped)
        if google_match:
            in_summary = False
            section = google_match.group(1)
            i += 1
            is_param_section = section in ("Args", "Arguments", "Parameters")
            current_param: str | None = None
            current_parts: list[str] = []
            while i < len(lines):
                cur = lines[i]
                cur_stripped = cur.strip()
                if cur_stripped and not cur.startswith((" ", "\t")):
                    break
                if is_param_section:
                    pm = _GOOGLE_PARAM_RE.match(cur)
                    if pm:
                        if current_param is not None:
                            params[current_param] = " ".join(current_parts).strip()
                        current_param = pm.group(1)
                        first = pm.group(2).strip()
                        current_parts = [first] if first else []
                        i += 1
                        continue
                    if current_param is not None and cur_stripped:
                        current_parts.append(cur_stripped)
                i += 1
            if current_param is not None:
                params[current_param] = " ".join(current_parts).strip()
            continue

        if in_summary:
            summary_lines.append(stripped)
        i += 1

    # Keep first paragraph / joined non-empty lines cleanly
    summary = " ".join(part for part in summary_lines if part).strip()
    return summary, params


def _eval_annotation_map(
    annotations: Mapping[str, Any],
    globalns: dict[str, Any],
    localns: dict[str, Any],
    *,
    skip_return: bool,
    owner: str,
) -> dict[str, Any]:
    resolved: dict[str, Any] = {}
    for name, ann in annotations.items():
        if skip_return and name == "return":
            continue
        if not isinstance(ann, str):
            resolved[name] = type(None) if ann is None else ann
            continue
        try:
            value = eval(ann, globalns, localns)
        except Exception as error:
            _logger.debug(
                "failed to resolve annotation %r on %s.%s: %s",
                ann,
                owner,
                name,
                error,
            )
            continue
        resolved[name] = type(None) if value is None else value
    return resolved


def _resolve_type_hints(fn: Callable[..., Any]) -> dict[str, Any]:
    localns: dict[str, Any] = {}
    closure = getattr(fn, "__closure__", None)
    code = getattr(fn, "__code__", None)
    if closure and code and len(closure) == len(code.co_freevars):
        for name, cell in zip(code.co_freevars, closure):
            try:
                localns[name] = cell.cell_contents
            except ValueError:
                pass
    try:
        return typing.get_type_hints(fn, localns=localns or None, include_extras=True)
    except Exception as error:
        _logger.debug(
            "get_type_hints failed for %r (%s); falling back to per-parameter resolution",
            fn,
            error,
        )
        annotations = getattr(fn, "__annotations__", None)
        if not isinstance(annotations, Mapping):
            return {}
        globalns = getattr(fn, "__globals__", {})
        return _eval_annotation_map(
            annotations,
            globalns,
            localns,
            skip_return=True,
            owner=getattr(fn, "__qualname__", repr(fn)),
        )


def _resolve_class_hints(tp: type[Any]) -> dict[str, Any]:
    localns: dict[str, Any] = {tp.__name__: tp}
    try:
        return typing.get_type_hints(tp, localns=localns, include_extras=True)
    except Exception as error:
        _logger.debug(
            "get_type_hints failed for class %s (%s); falling back to per-field resolution",
            tp.__qualname__,
            error,
        )
        module = sys.modules.get(tp.__module__)
        globalns = vars(module) if module is not None else {}
        annotations: dict[str, Any] = {}
        for base in reversed(tp.__mro__):
            base_ann = base.__dict__.get("__annotations__")
            if isinstance(base_ann, Mapping):
                annotations.update(base_ann)
        resolved = _eval_annotation_map(
            annotations,
            globalns,
            localns,
            skip_return=False,
            owner=tp.__qualname__,
        )
        for name, ann in annotations.items():
            resolved.setdefault(name, ann)
        return resolved


def _unwrap_annotated(tp: Any) -> tuple[Any, str | None]:
    origin = typing.get_origin(tp)
    if origin is typing.Annotated:
        args = typing.get_args(tp)
        inner, inner_desc = _unwrap_annotated(args[0])
        desc = inner_desc
        for meta in args[1:]:
            if isinstance(meta, str) and meta.strip():
                desc = meta.strip()
                break
        return inner, desc
    if origin is not None and origin in (_REQUIRED_TYPING, _NOT_REQUIRED_TYPING):
        inner_args = typing.get_args(tp)
        if inner_args:
            return _unwrap_annotated(inner_args[0])
    return tp, None


def _literal_schema(values: tuple[Any, ...]) -> dict[str, Any]:
    if not values:
        raise TypeError("Literal[] cannot be empty in tool schema")
    schema: dict[str, Any] = {"enum": list(values)}
    kinds = set()
    for val in values:
        if isinstance(val, bool):
            kinds.add("boolean")
        elif isinstance(val, int):
            kinds.add("integer")
        elif isinstance(val, float):
            kinds.add("number")
        elif isinstance(val, str):
            kinds.add("string")
        elif val is None:
            kinds.add("null")
        else:
            raise TypeError(f"unsupported Literal value in tool schema: {val!r}")
    if len(kinds) == 1:
        schema["type"] = next(iter(kinds))
    return schema


def _enum_schema(tp: type[enum.Enum]) -> dict[str, Any]:
    values = [member.value for member in tp]
    if not values:
        raise TypeError(f"Enum {tp.__name__} has no members")
    return _literal_schema(tuple(values))


def _is_typed_dict(tp: Any) -> bool:
    return (
        isinstance(tp, type)
        and issubclass(tp, dict)
        and hasattr(tp, "__required_keys__")
        and hasattr(tp, "__optional_keys__")
    )


def _mapping_object_schema(properties_map: Mapping[str, Any], required: list[str]) -> dict[str, Any]:
    schema: dict[str, Any] = {
        "type": "object",
        "properties": dict(properties_map),
    }
    if required:
        schema["required"] = required
    return schema


def _type_to_schema(
    tp: Any, *, _seen: frozenset[type[Any]] = frozenset()
) -> dict[str, Any]:
    tp, annotated_desc = _unwrap_annotated(tp)

    if tp is inspect.Parameter.empty or tp is Any:
        schema: dict[str, Any] = {}
    elif tp is type(None):
        schema = {"type": "null"}
    elif tp is bool:
        schema = {"type": "boolean"}
    elif tp is int:
        schema = {"type": "integer"}
    elif tp is float:
        schema = {"type": "number"}
    elif tp is str:
        schema = {"type": "string"}
    elif isinstance(tp, type) and issubclass(tp, enum.Enum):
        schema = _enum_schema(tp)
    elif _is_typed_dict(tp):
        if tp in _seen:
            raise TypeError(
                f"recursive type is not supported in tool schema: {tp.__name__}"
            )
        next_seen = _seen | {tp}
        hints = _resolve_class_hints(tp)
        required_keys = getattr(tp, "__required_keys__", frozenset())
        props: dict[str, Any] = {}
        req: list[str] = []
        for field_name, field_type in hints.items():
            props[field_name] = _type_to_schema(field_type, _seen=next_seen)
            if field_name in required_keys:
                req.append(field_name)
        schema = _mapping_object_schema(props, req)
    elif dataclasses.is_dataclass(tp) and isinstance(tp, type):
        if tp in _seen:
            raise TypeError(
                f"recursive type is not supported in tool schema: {tp.__name__}"
            )
        next_seen = _seen | {tp}
        hints = _resolve_class_hints(tp)
        props = {}
        req = []
        for field_info in dataclasses.fields(tp):
            field_type = hints.get(field_info.name, field_info.type)
            props[field_info.name] = _type_to_schema(field_type, _seen=next_seen)
            has_default = (
                field_info.default is not dataclasses.MISSING
                or field_info.default_factory is not dataclasses.MISSING
            )
            if not has_default:
                req.append(field_info.name)
        schema = _mapping_object_schema(props, req)
    else:
        origin = typing.get_origin(tp)
        args = typing.get_args(tp)
        if origin is typing.Literal:
            schema = _literal_schema(args)
        elif origin is typing.Union or (_UNION_TYPE is not None and origin is _UNION_TYPE):
            branches = [_type_to_schema(arg, _seen=_seen) for arg in args]
            schema = {"anyOf": branches}
        elif origin in (list, collections.abc.Sequence, set, frozenset):
            item_schema = _type_to_schema(args[0], _seen=_seen) if args else {}
            schema = {"type": "array", "items": item_schema}
            if origin in (set, frozenset):
                schema["uniqueItems"] = True
        elif origin is tuple:
            if len(args) == 2 and args[1] is Ellipsis:
                schema = {
                    "type": "array",
                    "items": _type_to_schema(args[0], _seen=_seen),
                }
            elif not args:
                schema = {"type": "array"}
            else:
                schema = {
                    "type": "array",
                    "prefixItems": [_type_to_schema(arg, _seen=_seen) for arg in args],
                    "minItems": len(args),
                    "maxItems": len(args),
                }
        elif origin in (dict, collections.abc.Mapping):
            if args and args[0] not in (str, Any):
                raise TypeError(
                    f"dict keys in tool schemas must be str (got {args[0]!r})"
                )
            value_schema = (
                _type_to_schema(args[1], _seen=_seen) if len(args) == 2 else {}
            )
            schema = {"type": "object", "additionalProperties": value_schema}
        elif tp is list or tp is set or tp is frozenset or tp is tuple:
            schema = {"type": "array"}
        elif tp is dict:
            schema = {"type": "object"}
        else:
            raise TypeError(f"unsupported parameter annotation in tool schema: {tp!r}")

    if annotated_desc and "description" not in schema:
        schema["description"] = annotated_desc
    return schema


def _is_context_param(param: inspect.Parameter, hint: Any) -> bool:
    if param.kind not in (
        inspect.Parameter.POSITIONAL_ONLY,
        inspect.Parameter.POSITIONAL_OR_KEYWORD,
    ):
        return False
    inner_hint, _ = _unwrap_annotated(hint)
    if inner_hint is WorkerInvocationContext:
        return True
    if (
        isinstance(inner_hint, str)
        and inner_hint.rsplit(".", 1)[-1] == "WorkerInvocationContext"
    ):
        return True
    if (
        isinstance(param.annotation, str)
        and param.annotation.rsplit(".", 1)[-1] == "WorkerInvocationContext"
    ):
        return True
    if param.name in ("ctx", "context"):
        return (
            param.annotation is inspect.Parameter.empty
            or inner_hint is Any
            or param.annotation is Any
            or param.annotation == "Any"
        )
    return False


def schema_from_callable(
    fn: Callable[..., Any], *, skip_context: bool = True
) -> tuple[dict[str, Any], bool]:
    """Generate a JSON Schema object and `takes_context` flag from a Python callable."""
    sig = inspect.signature(fn)
    hints = _resolve_type_hints(fn)
    _, param_docs = parse_docstring(inspect.getdoc(fn))

    properties: dict[str, Any] = {}
    required: list[str] = []
    takes_context = False

    params = list(sig.parameters.values())
    for index, param in enumerate(params):
        if param.kind in (
            inspect.Parameter.VAR_POSITIONAL,
            inspect.Parameter.VAR_KEYWORD,
        ):
            raise TypeError(
                f"@worker.tool does not support *{param.name} variadic parameters"
            )
        hint = hints.get(param.name, param.annotation)
        if skip_context and index == 0 and _is_context_param(param, hint):
            takes_context = True
            continue
        prop_schema = _type_to_schema(hint)
        if "description" not in prop_schema and param.name in param_docs and param_docs[param.name]:
            prop_schema["description"] = param_docs[param.name]
        properties[param.name] = prop_schema
        if param.default is inspect.Parameter.empty:
            required.append(param.name)

    return _mapping_object_schema(properties, required), takes_context
