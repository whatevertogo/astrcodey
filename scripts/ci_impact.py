#!/usr/bin/env python3
"""Syntax-aware & dependency-graph CI impact analyzer for AstrCode.

Combines three layers without false negatives:
1. Cross-stack path routing (`frontend`, `sdks/python`, workspace-wide configs, docs-only).
2. Rust token & syntax-block denoising:
   - Pure non-doc comment / whitespace edits -> `COMMENTS_ONLY` (`cargo fmt` only).
   - Doc-comment edits, inline `#[cfg(test)]` item edits, external `#[cfg(test)] mod <name>;`
     module edits, and `<crate>/{tests,benches,examples}/**` -> `CRATE_LOCAL` (clippy/test on
     that crate alone, without propagating across downstream reverse dependencies; note that
     `#[cfg(any(test, feature = "testing"))]` is intentionally treated as `PRODUCTION` because
     CI compiles with `--all-features`).
3. Reverse transitive dependency closure over all workspace crates (reusing `check-deps.py`).
"""

from __future__ import annotations

import argparse
from collections import defaultdict, deque
from dataclasses import dataclass
from enum import IntEnum
import importlib.util
import json
from pathlib import Path
import re
import subprocess
import sys
from typing import Iterable


def _load_check_deps_module(script_dir: Path):
    check_deps_path = script_dir / "check-deps.py"
    spec = importlib.util.spec_from_file_location("check_deps", check_deps_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {check_deps_path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_CHECK_DEPS = _load_check_deps_module(Path(__file__).resolve().parent)

WORKSPACE_THRESHOLD_FOR_ALL = 16
DESKTOP_CRATE = "astrcode-desktop"
EVAL_CRATE = "astrcode-eval"

GLOBAL_RUST_TRIGGERS: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "rustfmt.toml",
        ".clippy.toml",
        "deny.toml",
        "scripts/check-deps.py",
        "scripts/ci_impact.py",
        "scripts/restore-git-mtime.py",
        ".github/workflows/ci.yml",
        ".github/actions/setup-rust/action.yml",
        ".github/actions/restore-git-mtime/action.yml",
        "frontend/scripts/prepare-sidecar.mjs",
    }
)

AUDIT_TRIGGERS: frozenset[str] = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        "deny.toml",
        ".github/workflows/ci.yml",
    }
)

S5R_CONFORMANCE_CRATES: frozenset[str] = frozenset(
    {
        "astrcode-core",
        "astrcode-infra",
        "astrcode-extension-sdk",
        "astrcode-s5r-runtime",
        "astrcode-extension-worker",
        "astrcode-extensions",
    }
)

PYTHON_CONFORMANCE_CRATES: frozenset[str] = frozenset(
    {
        "astrcode-core",
        "astrcode-infra",
        "astrcode-extension-sdk",
        "astrcode-s5r-runtime",
    }
)


class RustChangeLevel(IntEnum):
    NONE = 0
    COMMENTS_ONLY = 1
    CRATE_LOCAL = 2
    PRODUCTION = 3


@dataclass(frozen=True)
class Token:
    kind: str  # "ident", "punct", "literal", "lifetime", "doc_comment"
    text: str


# ── Rust Lexical & #[cfg(test)] Syntax Block Analyzer ──────────────


def _is_ident_start(ch: str) -> bool:
    return ch == "_" or ch.isalpha()


def _is_ident_continue(ch: str) -> bool:
    return ch == "_" or ch.isalnum()


def _consume_raw_string(src: str, start: int, prefix_len: int) -> int:
    n = len(src)
    i = start + prefix_len
    hashes = 0
    while i < n and src[i] == "#":
        hashes += 1
        i += 1
    if i >= n or src[i] != '"':
        return -1
    i += 1
    closing = '"' + ("#" * hashes)
    end = src.find(closing, i)
    return n if end == -1 else end + len(closing)


def _consume_quoted_string(src: str, quote_idx: int) -> int:
    n = len(src)
    i = quote_idx + 1
    while i < n:
        ch = src[i]
        if ch == "\\":
            i += 2
            continue
        if ch == '"':
            return i + 1
        i += 1
    return n


def tokenize_rust(src: str) -> list[Token]:
    """Tokenize Rust source while stripping non-doc comments & whitespace.

    Doc comments (`///`, `//!`, `/**`, `/*!`) are emitted as `doc_comment` tokens so
    doctest or rustdoc changes trigger crate-local checks without cascading downstream.
    """
    tokens: list[Token] = []
    n = len(src)
    i = 0

    while i < n:
        ch = src[i]

        if ch.isspace():
            i += 1
            continue

        # Line comments
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            end = src.find("\n", i + 2)
            if end == -1:
                end = n
            comment = src[i:end]
            is_doc = (
                comment.startswith("///") and not comment.startswith("////")
            ) or comment.startswith("//!")
            if is_doc:
                tokens.append(Token("doc_comment", comment.rstrip("\r")))
            i = end
            continue

        # Nested block comments
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            start = i
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            comment = src[start:i]
            is_doc = (
                comment.startswith("/**")
                and not comment.startswith("/***")
                and comment != "/**/"
            ) or comment.startswith("/*!")
            if is_doc:
                tokens.append(Token("doc_comment", comment.replace("\r\n", "\n")))
            continue

        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if src.startswith(("br", "cr"), i) and i + 2 < n and src[i + 2] in ('"', "#"):
            raw_end = _consume_raw_string(src, i, 2)
            if raw_end != -1:
                tokens.append(Token("literal", src[i:raw_end].replace("\r\n", "\n")))
                i = raw_end
                continue
        if ch == "r" and i + 1 < n and src[i + 1] in ('"', "#"):
            raw_end = _consume_raw_string(src, i, 1)
            if raw_end != -1:
                tokens.append(Token("literal", src[i:raw_end].replace("\r\n", "\n")))
                i = raw_end
                continue

        # Byte / C strings: b"...", c"..."
        if ch in ("b", "c") and i + 1 < n and src[i + 1] == '"':
            end = _consume_quoted_string(src, i + 1)
            tokens.append(Token("literal", src[i:end].replace("\r\n", "\n")))
            i = end
            continue

        # Byte char literal: b'x'
        if ch == "b" and i + 1 < n and src[i + 1] == "'":
            j = i + 2
            if j < n and src[j] == "\\":
                end = src.find("'", j + 2)
                end = n if end == -1 else end + 1
            else:
                end = min(n, j + 2)
            tokens.append(Token("literal", src[i:end]))
            i = end
            continue

        # Standard string literal
        if ch == '"':
            end = _consume_quoted_string(src, i)
            tokens.append(Token("literal", src[i:end].replace("\r\n", "\n")))
            i = end
            continue

        # Char literal vs lifetime
        if ch == "'":
            if i + 1 < n and src[i + 1] == "\\":
                end = src.find("'", i + 3)
                end = n if end == -1 else end + 1
                tokens.append(Token("literal", src[i:end]))
                i = end
                continue
            if i + 2 < n and src[i + 2] == "'" and src[i + 1] != "'":
                tokens.append(Token("literal", src[i : i + 3]))
                i += 3
                continue
            if i + 1 < n and _is_ident_start(src[i + 1]):
                j = i + 2
                while j < n and _is_ident_continue(src[j]):
                    j += 1
                tokens.append(Token("lifetime", src[i:j]))
                i = j
                continue
            tokens.append(Token("punct", "'"))
            i += 1
            continue

        # Identifiers / keywords (including r#ident raw identifiers)
        if ch == "r" and i + 2 < n and src[i + 1] == "#" and _is_ident_start(src[i + 2]):
            j = i + 3
            while j < n and _is_ident_continue(src[j]):
                j += 1
            tokens.append(Token("ident", src[i:j]))
            i = j
            continue

        if _is_ident_start(ch):
            j = i + 1
            while j < n and _is_ident_continue(src[j]):
                j += 1
            tokens.append(Token("ident", src[i:j]))
            i = j
            continue

        # Numeric literals
        if ch.isdigit():
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] in ("_", ".")):
                if src[j] == "." and j + 1 < n and (src[j + 1] == "." or _is_ident_start(src[j + 1])):
                    break
                j += 1
            tokens.append(Token("literal", src[i:j]))
            i = j
            continue

        tokens.append(Token("punct", ch))
        i += 1

    return tokens


def _match_bracket_group(tokens: list[Token], open_idx: int, open_ch: str, close_ch: str) -> int:
    """Given `tokens[open_idx].text == open_ch`, return index right after matching `close_ch`."""
    depth = 1
    i = open_idx + 1
    n = len(tokens)
    while i < n and depth > 0:
        if tokens[i].kind == "punct":
            if tokens[i].text == open_ch:
                depth += 1
            elif tokens[i].text == close_ch:
                depth -= 1
        i += 1
    return i


def _parse_outer_attr(tokens: list[Token], idx: int) -> tuple[int, list[Token]] | None:
    """Parse `#[ ... ]` starting at `idx`, skipping doc comments if interleaved."""
    n = len(tokens)
    if idx + 1 >= n:
        return None
    if tokens[idx] != Token("punct", "#") or tokens[idx + 1] != Token("punct", "["):
        return None
    end = _match_bracket_group(tokens, idx + 1, "[", "]")
    inner = [t for t in tokens[idx + 2 : end - 1] if t.kind != "doc_comment"]
    return end, inner


def _parse_inner_attr(tokens: list[Token], idx: int) -> tuple[int, list[Token]] | None:
    """Parse `#![ ... ]` starting at `idx`."""
    n = len(tokens)
    if idx + 2 >= n:
        return None
    if (
        tokens[idx] != Token("punct", "#")
        or tokens[idx + 1] != Token("punct", "!")
        or tokens[idx + 2] != Token("punct", "[")
    ):
        return None
    end = _match_bracket_group(tokens, idx + 2, "[", "]")
    inner = [t for t in tokens[idx + 3 : end - 1] if t.kind != "doc_comment"]
    return end, inner


_EXACT_CFG_TEST_INNER = [
    Token("ident", "cfg"),
    Token("punct", "("),
    Token("ident", "test"),
    Token("punct", ")"),
]


def _skip_rust_item(tokens: list[Token], start: int) -> int:
    """Skip a single Rust item starting at `start` by balancing delimiters to `;` or `{ ... }`."""
    i = start
    n = len(tokens)
    paren_depth = 0
    bracket_depth = 0
    while i < n:
        tok = tokens[i]
        if tok.kind == "punct":
            if tok.text == "(":
                paren_depth += 1
            elif tok.text == ")":
                paren_depth = max(0, paren_depth - 1)
            elif tok.text == "[":
                bracket_depth += 1
            elif tok.text == "]":
                bracket_depth = max(0, bracket_depth - 1)
            elif paren_depth == 0 and bracket_depth == 0:
                if tok.text == ";":
                    return i + 1
                if tok.text == "{":
                    return _match_bracket_group(tokens, i, "{", "}")
        i += 1
    return n


def strip_cfg_test_and_docs(tokens: list[Token]) -> list[Token]:
    """Return production token stream with doc comments and exact `#[cfg(test)]` items removed."""
    n = len(tokens)
    i = 0

    # Crate/module-wide `#![cfg(test)]` makes the entire file test-only.
    scan = 0
    while scan < n:
        if tokens[scan].kind == "doc_comment":
            scan += 1
            continue
        inner_attr = _parse_inner_attr(tokens, scan)
        if inner_attr is None:
            break
        end_idx, inner_tokens = inner_attr
        if inner_tokens == _EXACT_CFG_TEST_INNER:
            return []
        scan = end_idx

    out: list[Token] = []
    while i < n:
        tok = tokens[i]
        if tok.kind == "doc_comment":
            i += 1
            continue

        # Collect contiguous group of outer attributes `#[...]` (plus interleaved doc comments)
        if tok == Token("punct", "#") and i + 1 < n and tokens[i + 1] == Token("punct", "["):
            attr_group_tokens: list[Token] = []
            has_exact_cfg_test = False
            cursor = i
            while cursor < n:
                if tokens[cursor].kind == "doc_comment":
                    cursor += 1
                    continue
                parsed = _parse_outer_attr(tokens, cursor)
                if parsed is None:
                    break
                attr_end, inner_tokens = parsed
                if inner_tokens == _EXACT_CFG_TEST_INNER:
                    has_exact_cfg_test = True
                attr_group_tokens.extend(
                    t for t in tokens[cursor:attr_end] if t.kind != "doc_comment"
                )
                cursor = attr_end

            if has_exact_cfg_test:
                i = _skip_rust_item(tokens, cursor)
                continue

            out.extend(attr_group_tokens)
            i = cursor
            continue

        # Recursively strip `#[cfg(test)]` inside nested `mod foo { ... }` blocks as well
        if tok == Token("punct", "{"):
            block_end = _match_bracket_group(tokens, i, "{", "}")
            out.append(tok)
            out.extend(strip_cfg_test_and_docs(tokens[i + 1 : block_end - 1]))
            if block_end - 1 > i:
                out.append(tokens[block_end - 1])
            i = block_end
            continue

        out.append(tok)
        i += 1

    return out


def has_cfg_test_external_mod(parent_src: str, mod_name: str) -> bool:
    """Return True if `parent_src` declares `mod <mod_name>;` exclusively under `#[cfg(test)]`."""
    tokens = tokenize_rust(parent_src)
    n = len(tokens)
    i = 0
    found_cfg_test = False

    while i < n:
        if tokens[i].kind == "doc_comment":
            i += 1
            continue

        if tokens[i] == Token("punct", "#") and i + 1 < n and tokens[i + 1] == Token("punct", "["):
            has_exact_cfg_test = False
            cursor = i
            while cursor < n:
                if tokens[cursor].kind == "doc_comment":
                    cursor += 1
                    continue
                parsed = _parse_outer_attr(tokens, cursor)
                if parsed is None:
                    break
                attr_end, inner = parsed
                if inner == _EXACT_CFG_TEST_INNER:
                    has_exact_cfg_test = True
                cursor = attr_end

            # Optional visibility (`pub`, `pub(crate)`, etc.)
            vis_cursor = cursor
            if vis_cursor < n and tokens[vis_cursor] == Token("ident", "pub"):
                vis_cursor += 1
                if vis_cursor < n and tokens[vis_cursor] == Token("punct", "("):
                    vis_cursor = _match_bracket_group(tokens, vis_cursor, "(", ")")

            if (
                vis_cursor + 2 < n
                and tokens[vis_cursor] == Token("ident", "mod")
                and tokens[vis_cursor + 1] == Token("ident", mod_name)
                and tokens[vis_cursor + 2] == Token("punct", ";")
            ):
                if not has_exact_cfg_test:
                    return False
                found_cfg_test = True
            i = vis_cursor + 1
            continue

        # Ungated `mod <mod_name>;`
        if (
            i + 2 < n
            and tokens[i] == Token("ident", "mod")
            and tokens[i + 1] == Token("ident", mod_name)
            and tokens[i + 2] == Token("punct", ";")
        ):
            return False

        i += 1

    return found_cfg_test


def classify_rust_source_change(old_src: str | None, new_src: str | None) -> RustChangeLevel:
    """Compare two versions of a `.rs` file at token and `#[cfg(test)]` block granularity."""
    if old_src is None and new_src is None:
        return RustChangeLevel.NONE

    old_tokens = tokenize_rust(old_src) if old_src is not None else []
    new_tokens = tokenize_rust(new_src) if new_src is not None else []

    if old_tokens == new_tokens:
        return RustChangeLevel.COMMENTS_ONLY

    old_prod = strip_cfg_test_and_docs(old_tokens)
    new_prod = strip_cfg_test_and_docs(new_tokens)

    if old_prod == new_prod:
        return RustChangeLevel.CRATE_LOCAL

    return RustChangeLevel.PRODUCTION


# ── Workspace Graph & Impact Computation ───────────────────────────


@dataclass
class ImpactPlan:
    full_workspace: bool
    run_rust: bool
    run_rust_fmt: bool
    rust_pkg_args: str
    rust_nextest_filter: str
    rust_doc_pkg_args: str
    needs_doctests: bool
    needs_eval: bool
    affected_crates: list[str]
    needs_desktop: bool
    needs_s5r_conformance: bool
    needs_ts_protocol_check: bool
    run_frontend: bool
    run_python_sdk: bool
    run_python_conformance: bool
    run_audit: bool
    run_release_build: bool
    reason: str


_RUSTDOC_RUST_TOKENS: frozenset[str] = frozenset(
    {
        "rust",
        "rs",
        "no_run",
        "should_panic",
        "compile_fail",
        "edition2015",
        "edition2018",
        "edition2021",
        "edition2024",
        "standalone_crate",
        "test_harness",
        "allow_fail",
        "custom",
    }
)
_RUSTDOC_ERROR_CODE_RE = re.compile(r"^e\d{4}$")
_DOC_ATTR_CANDIDATE_RE = re.compile(r"\bdoc\s*=")
_INDENTED_DOC_CANDIDATE_RE = re.compile(r"(?m)^[ \t]*(?:///|//!)(?:[ \t]{4,}\S|[^\n]*\t)")


def _src_may_have_doctests(src: str) -> bool:
    return (
        "```" in src
        or "~~~" in src
        or "/**" in src
        or "/*!" in src
        or bool(_DOC_ATTR_CANDIDATE_RE.search(src))
        or bool(_INDENTED_DOC_CANDIDATE_RE.search(src))
    )


def _crate_has_lib_target(manifest: Path) -> bool:
    if (manifest.parent / "src" / "lib.rs").is_file():
        return True
    try:
        data = _CHECK_DEPS.tomllib.loads(manifest.read_text(encoding="utf-8"))
    except OSError:
        return False
    return "lib" in data


def _doc_token_to_lines(text: str) -> list[str]:
    if text.startswith("///") or text.startswith("//!"):
        return [text[3:]]
    if text.startswith("/**") or text.startswith("/*!"):
        body = text[3:-2] if text.endswith("*/") else text[3:]
        lines: list[str] = []
        for raw_line in body.splitlines():
            stripped = raw_line.lstrip()
            if stripped.startswith("*"):
                lines.append(stripped[1:])
            else:
                lines.append(raw_line)
        return lines
    return []


def _is_rustdoc_runnable_fence(info: str) -> bool:
    parts = [p.strip().lower() for p in re.split(r"[\s,]+", info) if p.strip()]
    if not parts:
        return True
    if any(p == "ignore" or p.startswith("ignore-") for p in parts):
        return False
    return all(p in _RUSTDOC_RUST_TOKENS or bool(_RUSTDOC_ERROR_CODE_RE.match(p)) for p in parts)


def _doc_lines_have_runnable_doctest(lines: list[str]) -> bool:
    # Match rustdoc's common-indent stripping so `///     code` after a blank line
    # preserves its 4-space indented code block marker.
    non_empty_indents = [
        len(line) - len(line.lstrip(" "))
        for line in lines
        if line.strip() and not line.startswith("\t")
    ]
    common_indent = min(non_empty_indents) if non_empty_indents else 0
    normalized = [
        line[common_indent:] if len(line) >= common_indent and not line.startswith("\t") else line
        for line in lines
    ]

    in_fence: tuple[str, int] | None = None
    prev_blank = True

    for line in normalized:
        if in_fence is not None:
            fence_ch, fence_len = in_fence
            stripped = line.lstrip(" ")
            if (
                len(line) - len(stripped) < 4
                and stripped
                and set(stripped.rstrip(" ")) == {fence_ch}
                and len(stripped.rstrip(" ")) >= fence_len
            ):
                in_fence = None
                prev_blank = False
            continue

        stripped = line.lstrip(" ")
        indent = len(line) - len(stripped)
        if indent < 4 and (stripped.startswith("```") or stripped.startswith("~~~")):
            fence_ch = stripped[0]
            fence_len = len(stripped) - len(stripped.lstrip(fence_ch))
            info = stripped[fence_len:].strip()
            # Backtick fences cannot contain backticks in the info string (CommonMark).
            if not (fence_ch == "`" and "`" in info):
                in_fence = (fence_ch, fence_len)
                if _is_rustdoc_runnable_fence(info):
                    return True
                prev_blank = False
                continue

        if prev_blank and (line.startswith("    ") or line.startswith("\t")) and line.strip():
            return True

        prev_blank = not line.strip()

    return False


def rust_source_has_runnable_doctests(src: str) -> bool:
    """Return True if a Rust source file may contain runnable rustdoc tests."""
    if not _src_may_have_doctests(src):
        return False
    tokens = tokenize_rust(src)
    n = len(tokens)
    i = 0
    while i < n:
        tok = tokens[i]
        if tok.kind == "doc_comment":
            lines: list[str] = []
            while i < n and tokens[i].kind == "doc_comment":
                lines.extend(_doc_token_to_lines(tokens[i].text))
                i += 1
            if _doc_lines_have_runnable_doctest(lines):
                return True
            continue

        parsed = _parse_outer_attr(tokens, i) or _parse_inner_attr(tokens, i)
        if parsed is not None:
            attr_end, inner = parsed
            # Conservatively treat `#[doc = ...]` / `#[cfg_attr(..., doc = ...)]` as having doctests
            # (covers `#[doc = include_str!(...)]`) without triggering on `#[doc(hidden)]`.
            for idx in range(len(inner) - 1):
                if inner[idx] == Token("ident", "doc") and inner[idx + 1] == Token("punct", "="):
                    return True
            i = attr_end
            continue

        i += 1
    return False


def crate_has_runnable_doctests(manifest: Path) -> bool:
    if not _crate_has_lib_target(manifest):
        return False
    src_dir = manifest.parent / "src"
    if not src_dir.is_dir():
        return False
    for rs_file in sorted(src_dir.rglob("*.rs")):
        try:
            src = rs_file.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return True
        if rust_source_has_runnable_doctests(src):
            return True
    return False


def _is_pure_docs_path(path_str: str) -> bool:
    if path_str in GLOBAL_RUST_TRIGGERS or path_str in AUDIT_TRIGGERS:
        return False
    return (
        path_str.startswith(("docs/", "npm/", "eval-tasks/", "docker/", ".agents/", ".astrcode/"))
        or path_str
        in (
            ".gitattributes",
            ".gitignore",
            "LICENSE",
            "cliff.toml",
            ".github/PULL_REQUEST_TEMPLATE.md",
        )
        or ("/" not in path_str and path_str.endswith(".md"))
    )


def _is_under_cfg_test_module_tree(crate_dir: Path, rel_in_crate: Path) -> bool:
    """Check whether `src/.../foo.rs` sits inside a submodule mounted via `#[cfg(test)] mod ...;`."""
    parts = rel_in_crate.parts
    if not parts or parts[0] != "src":
        return False

    # Walk from `src/<seg1>/...` down to the file, checking if any ancestor module is `#[cfg(test)] mod <seg>;`
    src_root = crate_dir / "src"
    subparts = list(parts[1:])
    if not subparts:
        return False

    for idx, part in enumerate(subparts):
        is_last = idx == len(subparts) - 1
        mod_stem = Path(part).stem if is_last else part
        if is_last and mod_stem in ("lib", "main", "mod"):
            continue

        parent_dir = src_root.joinpath(*subparts[:idx])
        candidates: list[Path] = []
        if idx == 0:
            candidates.extend([src_root / "lib.rs", src_root / "main.rs"])
        else:
            prev = subparts[idx - 1]
            grand_dir = src_root.joinpath(*subparts[: idx - 1])
            candidates.extend([parent_dir / "mod.rs", grand_dir / f"{prev}.rs"])

        for candidate in candidates:
            if candidate.is_file():
                try:
                    parent_src = candidate.read_text(encoding="utf-8")
                except OSError:
                    continue
                if has_cfg_test_external_mod(parent_src, mod_stem):
                    return True
    return False


def build_reverse_dep_graph(
    members: dict[str, Path],
) -> dict[str, set[str]]:
    """Build reverse dependency graph `{dep_crate: {dependent_crates...}}` across all Cargo sections."""
    all_names = set(members.keys())
    reverse_graph: dict[str, set[str]] = defaultdict(set)
    for crate_name, manifest in members.items():
        deps = _CHECK_DEPS.extract_deps_from_sections(
            manifest,
            all_names,
            _CHECK_DEPS.ALL_DEP_SECTIONS,
        )
        for dep in deps:
            reverse_graph[dep].add(crate_name)
    return reverse_graph


def reverse_closure(seeds: Iterable[str], reverse_graph: dict[str, set[str]]) -> set[str]:
    visited: set[str] = set()
    queue: deque[str] = deque(seeds)
    while queue:
        current = queue.popleft()
        if current in visited:
            continue
        visited.add(current)
        for dependent in reverse_graph.get(current, ()):
            if dependent not in visited:
                queue.append(dependent)
    return visited


def _git_read_blob(root: Path, rev: str, rel_path: str) -> str | None:
    proc = subprocess.run(
        ["git", "show", f"{rev}:{rel_path}"],
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout


def compute_impact(
    root: Path,
    changed_files: list[str],
    *,
    event_name: str = "pull_request",
    base_rev: str | None = None,
    pr_labels: set[str] | None = None,
) -> ImpactPlan:
    labels = pr_labels or set()
    members = _CHECK_DEPS.discover_members(root)
    all_crates = sorted(members.keys())
    all_core_crates = [name for name in all_crates if name != DESKTOP_CRATE]
    crate_dirs: list[tuple[Path, str]] = sorted(
        ((manifest.parent.relative_to(root), name) for name, manifest in members.items()),
        key=lambda item: len(item[0].parts),
        reverse=True,
    )

    normalized = [
        p.strip().replace("\\", "/").removeprefix("./").lstrip("/")
        for p in changed_files
        if p.strip()
    ]

    run_release_build = (
        event_name in ("push", "workflow_dispatch") or "ci:release-build" in labels
    )

    if (
        event_name == "push"
        and "ci:full" not in labels
        and normalized
        and all(_is_pure_docs_path(p) for p in normalized)
    ):
        return ImpactPlan(
            full_workspace=False,
            run_rust=False,
            run_rust_fmt=False,
            rust_pkg_args="",
            rust_nextest_filter="",
            rust_doc_pkg_args="",
            needs_doctests=False,
            needs_eval=False,
            affected_crates=[],
            needs_desktop=False,
            needs_s5r_conformance=False,
            needs_ts_protocol_check=False,
            run_frontend=False,
            run_python_sdk=False,
            run_python_conformance=False,
            run_audit=False,
            run_release_build=False,
            reason="docs-only push; skipped heavy jobs",
        )

    if event_name in ("push", "workflow_dispatch") or "ci:full" in labels:
        doc_crates = [name for name in all_core_crates if crate_has_runnable_doctests(members[name])]
        return ImpactPlan(
            full_workspace=True,
            run_rust=True,
            run_rust_fmt=True,
            rust_pkg_args=f"--workspace --exclude {DESKTOP_CRATE}",
            rust_nextest_filter="",
            rust_doc_pkg_args=f"--workspace --exclude {DESKTOP_CRATE}" if doc_crates else "",
            needs_doctests=bool(doc_crates),
            needs_eval=EVAL_CRATE in members,
            affected_crates=all_crates,
            needs_desktop=DESKTOP_CRATE in members,
            needs_s5r_conformance=True,
            needs_ts_protocol_check=True,
            run_frontend=True,
            run_python_sdk=True,
            run_python_conformance=True,
            run_audit=True,
            run_release_build=run_release_build,
            reason=f"full verification on {event_name}"
            if "ci:full" not in labels
            else "ci:full label present",
        )

    if not normalized:
        return ImpactPlan(
            full_workspace=False,
            run_rust=False,
            run_rust_fmt=False,
            rust_pkg_args="",
            rust_nextest_filter="",
            rust_doc_pkg_args="",
            needs_doctests=False,
            needs_eval=False,
            affected_crates=[],
            needs_desktop=False,
            needs_s5r_conformance=False,
            needs_ts_protocol_check=False,
            run_frontend=False,
            run_python_sdk=False,
            run_python_conformance=False,
            run_audit=False,
            run_release_build=run_release_build,
            reason="no changed files detected",
        )

    force_full_rust = False
    run_rust_fmt = False
    run_frontend = False
    run_python_sdk = False
    run_audit = False
    needs_s5r_guest = False

    production_seeds: set[str] = set()
    local_only_crates: set[str] = set()
    reasons: list[str] = []

    for path_str in normalized:
        if path_str in AUDIT_TRIGGERS or path_str.endswith("Cargo.toml"):
            run_audit = True

        if path_str in GLOBAL_RUST_TRIGGERS or path_str.startswith(".cargo/"):
            force_full_rust = True
            run_rust_fmt = True
            reasons.append(f"global trigger `{path_str}`")
            continue

        # Documentation / markdown / license / git metadata outside crates & frontend
        if _is_pure_docs_path(path_str):
            continue

        if path_str.startswith("frontend/"):
            run_frontend = True
            continue

        if path_str.startswith("sdks/python/"):
            run_python_sdk = True
            continue

        if path_str.startswith("crates/astrcode-extensions/tests/s5r-guest/"):
            needs_s5r_guest = True
            local_only_crates.add("astrcode-extensions")
            run_rust_fmt = True
            continue

        rel_path = Path(path_str)
        matched_crate: tuple[Path, str] | None = None
        for crate_rel_dir, crate_name in crate_dirs:
            try:
                rel_in_crate = rel_path.relative_to(crate_rel_dir)
                matched_crate = (rel_in_crate, crate_name)
                break
            except ValueError:
                continue

        if matched_crate is None:
            # Unknown top-level script/workflow/config: be conservative only when relevant
            if path_str.startswith(("scripts/", ".github/")):
                if path_str.endswith(".rs"):
                    force_full_rust = True
                    run_rust_fmt = True
                continue
            force_full_rust = True
            run_rust_fmt = True
            reasons.append(f"unmapped path `{path_str}`")
            continue

        rel_in_crate, crate_name = matched_crate
        crate_abs_dir = members[crate_name].parent
        top_part = rel_in_crate.parts[0] if rel_in_crate.parts else ""

        if path_str.endswith(".rs"):
            run_rust_fmt = True

        # Integration tests / benches / examples never alter downstream `.rlib`
        if top_part in ("tests", "benches", "examples"):
            local_only_crates.add(crate_name)
            continue

        # Non-Rust files inside a crate (`Cargo.toml`, `build.rs` already `.rs` at root, `.md` templates, `tauri.conf.json`)
        if not path_str.endswith(".rs") or rel_in_crate.name == "build.rs":
            production_seeds.add(crate_name)
            continue

        # External `#[cfg(test)] mod ...;` subtree inside `src/`
        if _is_under_cfg_test_module_tree(crate_abs_dir, rel_in_crate):
            local_only_crates.add(crate_name)
            continue

        # Syntax & token comparison against `base_rev` when available
        if base_rev is not None:
            old_src = _git_read_blob(root, base_rev, path_str)
            current_file = root / rel_path
            new_src = (
                current_file.read_text(encoding="utf-8", errors="replace")
                if current_file.is_file()
                else None
            )
            level = classify_rust_source_change(old_src, new_src)
            if level == RustChangeLevel.COMMENTS_ONLY:
                continue
            if level == RustChangeLevel.CRATE_LOCAL:
                local_only_crates.add(crate_name)
                continue

        production_seeds.add(crate_name)

    reverse_graph = build_reverse_dep_graph(members)

    if force_full_rust:
        affected_set = set(all_crates)
    else:
        affected_set = reverse_closure(production_seeds, reverse_graph) | local_only_crates

    affected_crates = sorted(affected_set)
    core_affected_crates = [name for name in affected_crates if name != DESKTOP_CRATE]
    core_affected_set = set(core_affected_crates)
    run_rust = bool(core_affected_crates)
    needs_desktop = DESKTOP_CRATE in affected_set
    full_workspace = force_full_rust or (
        run_rust
        and (
            len(core_affected_crates) >= WORKSPACE_THRESHOLD_FOR_ALL
            or len(core_affected_crates) == len(all_core_crates)
        )
    )

    doc_crates = [
        name for name in core_affected_crates if crate_has_runnable_doctests(members[name])
    ]
    needs_doctests = bool(doc_crates)
    needs_eval = full_workspace or (EVAL_CRATE in core_affected_set)

    if not run_rust:
        rust_pkg_args = ""
        rust_nextest_filter = ""
        rust_doc_pkg_args = ""
    elif full_workspace:
        rust_pkg_args = f"--workspace --exclude {DESKTOP_CRATE}"
        rust_nextest_filter = ""
        rust_doc_pkg_args = f"--workspace --exclude {DESKTOP_CRATE}" if needs_doctests else ""
    else:
        rust_pkg_args = " ".join(f"-p {name}" for name in core_affected_crates)
        rust_nextest_filter = " | ".join(f"package({name})" for name in core_affected_crates)
        rust_doc_pkg_args = " ".join(f"-p {name}" for name in doc_crates)

    # Protocol crate changes also validate frontend TS contract
    needs_ts_protocol_check = (
        force_full_rust
        or ("astrcode-protocol" in core_affected_set)
        or ("astrcode-protocol" in production_seeds)
    )
    if "astrcode-protocol" in production_seeds:
        run_frontend = True

    needs_s5r_conformance = (
        force_full_rust
        or needs_s5r_guest
        or bool(production_seeds & S5R_CONFORMANCE_CRATES)
        or ("astrcode-s5r-runtime" in core_affected_set)
    )
    run_python_conformance = run_python_sdk or bool(
        (
            set(all_crates) if force_full_rust else production_seeds
        )
        & PYTHON_CONFORMANCE_CRATES
    )

    if not reasons:
        if full_workspace and run_rust:
            reasons.append(
                f"{len(core_affected_crates)}/{len(all_core_crates)} core crates affected -> core workspace"
            )
        elif run_rust:
            reasons.append(
                f"selective core crates ({len(core_affected_crates)}/{len(all_core_crates)}): "
                + ", ".join(core_affected_crates)
            )
        elif needs_desktop:
            reasons.append("desktop-only change (astrcode-desktop)")
        elif run_rust_fmt:
            reasons.append("Rust comments/whitespace only (fmt check only)")
        else:
            reasons.append("no Rust crates affected")

    return ImpactPlan(
        full_workspace=full_workspace,
        run_rust=run_rust,
        run_rust_fmt=run_rust_fmt,
        rust_pkg_args=rust_pkg_args,
        rust_nextest_filter=rust_nextest_filter,
        rust_doc_pkg_args=rust_doc_pkg_args,
        needs_doctests=needs_doctests,
        needs_eval=needs_eval,
        affected_crates=affected_crates,
        needs_desktop=needs_desktop,
        needs_s5r_conformance=needs_s5r_conformance,
        needs_ts_protocol_check=needs_ts_protocol_check,
        run_frontend=run_frontend,
        run_python_sdk=run_python_sdk,
        run_python_conformance=run_python_conformance,
        run_audit=run_audit,
        run_release_build=run_release_build,
        reason="; ".join(reasons),
    )


def _detect_git_diff(root: Path, base_ref: str | None) -> tuple[str | None, list[str]]:
    candidates: list[str] = []
    # On GitHub `pull_request` merge commit (`refs/remotes/pull/<N>/merge`), `HEAD^1` is base
    parents_proc = subprocess.run(
        ["git", "rev-list", "--parents", "-n", "1", "HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        check=False,
    )
    if parents_proc.returncode == 0:
        parts = parents_proc.stdout.strip().split()
        if len(parts) >= 3:
            candidates.append(parts[1])

    if base_ref:
        for ref in (f"origin/{base_ref}", base_ref):
            mb = subprocess.run(
                ["git", "merge-base", ref, "HEAD"],
                cwd=root,
                capture_output=True,
                text=True,
                check=False,
            )
            if mb.returncode == 0 and mb.stdout.strip():
                candidates.append(mb.stdout.strip())

    for base_rev in candidates:
        diff = subprocess.run(
            ["git", "diff", "--name-only", f"{base_rev}..HEAD"],
            cwd=root,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if diff.returncode == 0:
            files = [line.strip() for line in diff.stdout.splitlines() if line.strip()]
            return base_rev, files

    return None, []


def _detect_push_changed_files(root: Path, before_sha: str | None) -> list[str]:
    # When GitHub supplies `before_sha`, never fall back to `HEAD^1` on failure:
    # a multi-commit push whose last commit is docs-only must not hide earlier code commits.
    if before_sha and set(before_sha) != {"0"}:
        base_rev = before_sha
    elif before_sha:
        # All-zero before SHA (new branch / force-create): conservatively run full CI.
        return []
    else:
        base_rev = "HEAD^1"

    diff = subprocess.run(
        ["git", "diff", "--name-only", f"{base_rev}..HEAD"],
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if diff.returncode != 0:
        return []
    return [line.strip() for line in diff.stdout.splitlines() if line.strip()]


def _bool_str(value: bool) -> str:
    return "true" if value else "false"


def format_markdown_summary(plan: ImpactPlan) -> str:
    test_scope = (
        plan.rust_nextest_filter
        if plan.rust_nextest_filter
        else (plan.rust_pkg_args or "skipped")
    )
    lines = [
        "### CI Impact Plan",
        "",
        f"- **Reason**: {plan.reason}",
        f"- **Rust fmt**: `{_bool_str(plan.run_rust_fmt)}`",
        f"- **Rust core check/clippy/test**: `{_bool_str(plan.run_rust)}` (`{test_scope}`)",
        f"- **Rust doctests / eval (pyarrow)**: `{_bool_str(plan.needs_doctests)}` / `{_bool_str(plan.needs_eval)}`",
        f"- **Desktop (isolated job)**: `{_bool_str(plan.needs_desktop)}`",
        f"- **S5R conformance / TS protocol**: `{_bool_str(plan.needs_s5r_conformance)}` / `{_bool_str(plan.needs_ts_protocol_check)}`",
        f"- **Frontend**: `{_bool_str(plan.run_frontend)}`",
        f"- **Python SDK / Conformance**: `{_bool_str(plan.run_python_sdk)}` / `{_bool_str(plan.run_python_conformance)}`",
        f"- **Audit & cargo-deny**: `{_bool_str(plan.run_audit)}`",
        f"- **Release binaries**: `{_bool_str(plan.run_release_build)}`",
    ]
    return "\n".join(lines) + "\n"


def main() -> None:
    parser = argparse.ArgumentParser(description="Compute selective CI execution plan.")
    parser.add_argument("--event-name", default="pull_request")
    parser.add_argument("--base-ref", default="main")
    parser.add_argument("--before-sha", default="")
    parser.add_argument("--pr-labels", default="")
    parser.add_argument("--changed-files", nargs="*", default=None)
    parser.add_argument("--github-output", default=None)
    parser.add_argument("--step-summary", default=None)
    args = parser.parse_args()

    root = _CHECK_DEPS.find_workspace_root()
    raw_labels = args.pr_labels.strip()
    pr_labels: set[str] = set()
    if raw_labels:
        if raw_labels.startswith("["):
            pr_labels = {str(item) for item in json.loads(raw_labels)}
        else:
            pr_labels = {part.strip() for part in raw_labels.split(",") if part.strip()}

    if args.changed_files is not None:
        base_rev = None
        changed_files = args.changed_files
    elif args.event_name == "workflow_dispatch":
        base_rev = None
        changed_files = []
    elif args.event_name == "push":
        base_rev = None
        changed_files = _detect_push_changed_files(root, args.before_sha.strip())
    else:
        base_rev, changed_files = _detect_git_diff(root, args.base_ref)
        if base_rev is None and not changed_files:
            # Conservative fallback if shallow history prevented diff resolution
            pr_labels = set(pr_labels) | {"ci:full"}

    plan = compute_impact(
        root,
        changed_files,
        event_name=args.event_name,
        base_rev=base_rev,
        pr_labels=pr_labels,
    )

    outputs = {
        "full_workspace": _bool_str(plan.full_workspace),
        "run_rust": _bool_str(plan.run_rust),
        "run_rust_fmt": _bool_str(plan.run_rust_fmt),
        "rust_pkg_args": plan.rust_pkg_args,
        "rust_nextest_filter": plan.rust_nextest_filter,
        "rust_doc_pkg_args": plan.rust_doc_pkg_args,
        "needs_doctests": _bool_str(plan.needs_doctests),
        "needs_eval": _bool_str(plan.needs_eval),
        "needs_desktop": _bool_str(plan.needs_desktop),
        "needs_s5r_conformance": _bool_str(plan.needs_s5r_conformance),
        "needs_ts_protocol_check": _bool_str(plan.needs_ts_protocol_check),
        "run_frontend": _bool_str(plan.run_frontend),
        "run_python_sdk": _bool_str(plan.run_python_sdk),
        "run_python_conformance": _bool_str(plan.run_python_conformance),
        "run_audit": _bool_str(plan.run_audit),
        "run_release_build": _bool_str(plan.run_release_build),
    }

    summary = format_markdown_summary(plan)
    print(summary, end="")

    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as f:
            for key, value in outputs.items():
                f.write(f"{key}={value}\n")

    if args.step_summary:
        with open(args.step_summary, "a", encoding="utf-8") as f:
            f.write(summary)


if __name__ == "__main__":
    main()
