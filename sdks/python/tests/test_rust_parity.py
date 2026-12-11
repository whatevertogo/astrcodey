"""Drift guard: Python mirror catalogs must match the Rust sources of truth.

Parses the Rust constant tables with stdlib regexes (no codegen): wire error
codes, extension capabilities, host operation wire names, and the hook mode
tables. Any manual-mirror drift on either side fails this test.
"""

from __future__ import annotations

import inspect
import re
import unittest
from pathlib import Path

import s5r
from s5r.errors import WireErrorCode
from s5r.host import HostOperation
from s5r.manifest import (
    _BLOCKING_ALLOWED,
    ALL_CAPABILITIES,
    ALL_LIFECYCLE_EVENTS,
    FIXED_HOOK_MODES,
    LifecycleEvent,
)
from s5r import protocol as protocol_module
from s5r.results import HandlerEffect, HostResource
from s5r.worker import _SUPPORTED_FEATURES

REPO_CRATES = Path(__file__).resolve().parents[3] / "crates"
RUST_CORE = REPO_CRATES / "astrcode-core" / "src"
RUST_SDK = REPO_CRATES / "astrcode-extension-sdk" / "src"
RUST_S5R_RUNTIME = REPO_CRATES / "astrcode-s5r-runtime" / "src"

# Features defined in Rust `astrcode-s5r-runtime` that the Python worker does
# not yet implement handlers for (`s5r.config.view` / `s5r.config.update`).
_PYTHON_UNIMPLEMENTED_FEATURES = {"FEATURE_CONFIG_API_V1": "config_api_v1"}


def _block(text: str, anchor: str) -> str:
    """Return the brace-delimited block following the first `anchor` occurrence."""
    open_brace = text.index("{", text.index(anchor))
    depth = 0
    for index in range(open_brace, len(text)):
        if text[index] == "{":
            depth += 1
        elif text[index] == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace + 1 : index]
    raise AssertionError(f"unterminated block after {anchor!r}")


def _snake(name: str) -> str:
    return re.sub(r"(?<=[a-z0-9])(?=[A-Z])", "_", name).lower()


def _class_strings(cls: type) -> set[str]:
    return {value for key, value in vars(cls).items() if not key.startswith("_")}


def _rust_macro_wires(path: Path, invocation: str) -> set[str]:
    body = _block(path.read_text(encoding="utf-8"), invocation)
    return set(re.findall(r'\w+ => "([^"]+)"', body))


def _rust_fixed_hook_modes(text: str) -> dict[str, str]:
    body = _block(text, "pub fn fixed_hook_mode")
    fixed: dict[str, str] = {}
    pending: list[str] = []
    for kind, name in re.findall(r"(LifecycleEvent|HookMode)::(\w+)", body):
        if kind == "LifecycleEvent":
            pending.append(_snake(name))
        else:
            for event in pending:
                fixed[event] = _snake(name)
            pending = []
    return fixed


def _rust_blocking_allowed(text: str) -> set[str]:
    events = set(
        re.findall(
            r"LifecycleEvent::(\w+)",
            _block(text, "fn lifecycle_event_allows_blocking"),
        )
    )
    events |= set(
        re.findall(r"LifecycleEvent::(\w+)", _block(text, "pub fn hook_mode_is_supported"))
    )
    return {_snake(event) for event in events}


def _strip_rust_comments(text: str) -> str:
    return re.sub(r"//[^\n]*", "", text)


def _rust_unit_enum_variants(path: Path, anchor: str) -> set[str]:
    body = _strip_rust_comments(_block(path.read_text(encoding="utf-8"), anchor))
    return {_snake(name) for name in re.findall(r"\b([A-Z][A-Za-z0-9]*)\s*,", body)}


def _rust_model_stream_events(path: Path) -> dict[str, frozenset[str]]:
    body = _strip_rust_comments(
        _block(path.read_text(encoding="utf-8"), "pub enum ModelStreamEvent")
    )
    events: dict[str, frozenset[str]] = {}
    index = 0
    while index < len(body):
        match = re.search(r"\b([A-Z][A-Za-z0-9]*)\b", body[index:])
        if match is None:
            break
        variant_name = _snake(match.group(1))
        cursor = index + match.end()
        while cursor < len(body) and body[cursor].isspace():
            cursor += 1
        if cursor < len(body) and body[cursor] == "{":
            depth = 0
            start = cursor + 1
            while cursor < len(body):
                if body[cursor] == "{":
                    depth += 1
                elif body[cursor] == "}":
                    depth -= 1
                    if depth == 0:
                        break
                cursor += 1
            fields_block = body[start:cursor]
            field_names = frozenset(re.findall(r"\b([a-z_][a-z0-9_]*)\s*:", fields_block))
            events[variant_name] = frozenset({"type"}) | field_names
            index = cursor + 1
        else:
            events[variant_name] = frozenset({"type"})
            index = cursor + 1
    return events


def _rust_protocol_features(path: Path) -> dict[str, str]:
    text = path.read_text(encoding="utf-8")
    return dict(
        re.findall(r'const\s+(FEATURE_[A-Z0-9_]+)\s*:\s*&str\s*=\s*"([^"]+)"\s*;', text)
    )


class RustParityTest(unittest.TestCase):
    def test_wire_error_codes_match(self) -> None:
        rust = _rust_macro_wires(RUST_SDK / "wire" / "error.rs", "wire_error_codes! {")
        self.assertEqual(_class_strings(WireErrorCode), rust)

    def test_capabilities_match(self) -> None:
        rust = _rust_macro_wires(
            RUST_SDK / "wire" / "capability.rs", "extension_capabilities! {"
        )
        self.assertEqual(set(ALL_CAPABILITIES), rust)

    def test_lifecycle_events_match(self) -> None:
        rust = _rust_unit_enum_variants(
            RUST_CORE / "hooks.rs", "pub enum LifecycleEvent"
        )
        self.assertEqual(_class_strings(LifecycleEvent), rust)
        self.assertEqual(set(ALL_LIFECYCLE_EVENTS), rust)

    def test_handler_effects_match(self) -> None:
        rust = _rust_unit_enum_variants(
            RUST_S5R_RUNTIME / "wire" / "effects.rs", "pub enum HandlerEffect"
        )
        self.assertEqual(_class_strings(HandlerEffect), rust)

    def test_host_resources_match(self) -> None:
        rust = _rust_unit_enum_variants(
            RUST_CORE / "tool" / "access.rs", "pub enum HostResource"
        )
        self.assertEqual(_class_strings(HostResource), rust)

    def test_model_stream_events_match(self) -> None:
        rust = _rust_model_stream_events(RUST_SDK / "wire" / "protocol.rs")
        self.assertEqual(protocol_module._STREAM_EVENT_FIELDS, rust)

    def test_protocol_features_match(self) -> None:
        rust = _rust_protocol_features(RUST_S5R_RUNTIME / "wire" / "protocol.rs")
        self.assertTrue(
            _PYTHON_UNIMPLEMENTED_FEATURES.items() <= rust.items(),
            "unimplemented feature exclusion drifted from Rust",
        )
        expected = {
            name: value
            for name, value in rust.items()
            if name not in _PYTHON_UNIMPLEMENTED_FEATURES
        }
        python_features = {
            name: value
            for name, value in vars(protocol_module).items()
            if name.startswith("FEATURE_")
        }
        self.assertEqual(python_features, expected)
        self.assertEqual(set(_SUPPORTED_FEATURES), set(expected.values()))
        self.assertTrue(set(expected).issubset(set(s5r.__all__)))

    def test_host_operation_wire_names_match(self) -> None:
        body = _block(
            (RUST_SDK / "wire" / "operation.rs").read_text(encoding="utf-8"),
            "host_operations! {",
        )
        rust = set(re.findall(r'name: "([^"]+)"', body))
        self.assertEqual(_class_strings(HostOperation), rust)

    def test_hook_mode_tables_match(self) -> None:
        text = (RUST_SDK / "extension" / "registration_validation.rs").read_text(
            encoding="utf-8"
        )
        self.assertEqual(FIXED_HOOK_MODES, _rust_fixed_hook_modes(text))
        self.assertEqual(set(_BLOCKING_ALLOWED), _rust_blocking_allowed(text))

    def test_package_all_matches_reexports(self) -> None:
        public_names = {
            name
            for name, value in vars(s5r).items()
            if not name.startswith("_") and not inspect.ismodule(value)
        }
        self.assertEqual(len(s5r.__all__), len(set(s5r.__all__)))
        self.assertEqual(set(s5r.__all__), public_names)


if __name__ == "__main__":
    unittest.main()
