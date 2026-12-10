#!/usr/bin/env python3
"""Check workspace crate dependency direction rules.

Layer hierarchy:
  L1 Foundation:   astrcode-infra, astrcode-core
  L2 Primitives:   astrcode-session-projection
  L3 Services:     astrcode-ai, astrcode-context, astrcode-storage,
                   astrcode-extension-sdk, astrcode-s5r-runtime
  L4 Engines/Exts: astrcode-protocol, astrcode-session, astrcode-extensions,
                   astrcode-extension-worker, astrcode-builtin-extensions,
                   astrcode-extension-*
  L5 Bundled:      astrcode-bundled-extensions
  L6 Runtime:      astrcode-runtime
  L7 Server:       astrcode-server
  L8 Entrypoints:  astrcode-cli, astrcode-desktop, astrcode-eval

Rule: a crate may only depend on crates at a strictly lower layer.
Concrete first-party extensions may only depend on astrcode-extension-sdk inside
the workspace, and may have production dependents only at the
astrcode-bundled-extensions composition root.
"""

from __future__ import annotations

import tomllib
import sys
from collections import defaultdict
from pathlib import Path

# ── Layer definitions ──────────────────────────────────────────────

LAYERS: dict[str, int] = {
    # L1 – Foundation
    "astrcode-infra": 1,
    "astrcode-core": 1,
    # L2 – Primitive contracts
    "astrcode-session-projection": 2,
    # L3 – Services
    "astrcode-ai": 3,
    "astrcode-context": 3,
    "astrcode-storage": 3,
    "astrcode-extension-sdk": 3,
    "astrcode-s5r-runtime": 3,
    # L4 – Domain engines, wire contracts, and concrete extensions
    "astrcode-protocol": 4,
    "astrcode-session": 4,
    "astrcode-extensions": 4,
    "astrcode-extension-worker": 4,
    "astrcode-builtin-extensions": 4,
    "astrcode-extension-ask-user": 4,
    "astrcode-extension-future-tasks": 4,
    "astrcode-extension-coding": 4,
    "astrcode-extension-lsp": 4,
    "astrcode-extension-mcp": 4,
    "astrcode-extension-memory": 4,
    "astrcode-extension-mode": 4,
    "astrcode-extension-channels": 4,
    "astrcode-extension-web-tools": 4,
    # L5 – First-party extension composition
    "astrcode-bundled-extensions": 5,
    # L6 – Transport-agnostic application kernel
    "astrcode-runtime": 6,
    # L7 – Protocol gateway (HTTP/SSE, ACP)
    "astrcode-server": 7,
    # L8 – Binary entrypoints & standalone evaluation harness
    "astrcode-cli": 8,
    "astrcode-desktop": 8,
    "astrcode-eval": 8,
}

LAYER_NAMES: dict[int, str] = {
    1: "Foundation",
    2: "Primitives",
    3: "Services",
    4: "Engines & Extensions",
    5: "Bundled Extensions",
    6: "Runtime Kernel",
    7: "Server Gateway",
    8: "Entrypoints",
}

# Same-layer exceptions: (dependent, dependency). Each entry states the
# invariant that the strict layer numbering cannot express.
ALLOWED_SAME_LAYER: set[tuple[str, str]] = {
    # astrcode-infra is the zero-domain directory/logging leaf re-exported by astrcode-core.
    ("astrcode-core", "astrcode-infra"),
    # astrcode-s5r-runtime is the s5r subprocess wire & peer runtime shared by host and
    # worker; it sits beside the SDK layer it bridges.
    ("astrcode-s5r-runtime", "astrcode-extension-sdk"),
}

FORBIDDEN_DEPS: dict[str, set[str]] = {
    # astrcode-ai is a leaf provider service depending solely on astrcode-core across all sections.
    "astrcode-ai": {
        "astrcode-extension-sdk",
        "astrcode-extensions",
        "astrcode-bundled-extensions",
        "astrcode-runtime",
        "astrcode-server",
    },
    # Session executes against astrcode-core runtime_ports without touching SDK or host crates.
    "astrcode-session": {
        "astrcode-extension-sdk",
        "astrcode-extensions",
        "astrcode-bundled-extensions",
        "astrcode-runtime",
        "astrcode-server",
    },
    # Application kernel must stay free of wire/gateway/CLI crates.
    "astrcode-runtime": {
        "astrcode-protocol",
        "astrcode-server",
        "astrcode-cli",
    },
    # CLI uses core transport/command primitives directly without depending on extension-sdk.
    "astrcode-cli": {
        "astrcode-extension-sdk",
        "astrcode-eval",
    },
}

CONCRETE_EXTENSION_CRATES: frozenset[str] = frozenset(
    {
        "astrcode-builtin-extensions",
        "astrcode-extension-ask-user",
        "astrcode-extension-future-tasks",
        "astrcode-extension-channels",
        "astrcode-extension-coding",
        "astrcode-extension-lsp",
        "astrcode-extension-mcp",
        "astrcode-extension-memory",
        "astrcode-extension-mode",
        "astrcode-extension-web-tools",
    }
)
EXTENSION_INFRASTRUCTURE_CRATES: frozenset[str] = frozenset(
    {"astrcode-extension-sdk", "astrcode-extension-worker"}
)
EXTENSION_COMPOSITION_ROOT = "astrcode-bundled-extensions"
ALLOWED_CONCRETE_EXTENSION_DEPS: frozenset[str] = frozenset(
    {"astrcode-extension-sdk"}
)
S5R_RUNTIME_CRATE = "astrcode-s5r-runtime"
ALLOWED_S5R_RUNTIME_DEPENDENTS: frozenset[str] = frozenset(
    {"astrcode-extensions", "astrcode-extension-worker"}
)
ALL_DEP_SECTIONS: tuple[str, ...] = (
    "dependencies",
    "dev-dependencies",
    "build-dependencies",
)


# ── Workspace discovery ────────────────────────────────────────────

def find_workspace_root() -> Path:
    """Walk upward from this script to find the workspace root."""
    d = Path(__file__).resolve().parent
    for _ in range(10):
        manifest = d / "Cargo.toml"
        if manifest.is_file():
            with open(manifest, "rb") as f:
                data = tomllib.load(f)
            if "workspace" in data:
                return d
        d = d.parent
    sys.exit("error: cannot find workspace root (no Cargo.toml with [workspace])")


def discover_members(root: Path) -> dict[str, Path]:
    """Return {crate_name: manifest_path} for every workspace member."""
    with open(root / "Cargo.toml", "rb") as f:
        data = tomllib.load(f)

    members: dict[str, Path] = {}
    for pat in data["workspace"]["members"]:
        for crate_dir in sorted(root.glob(pat)):
            manifest = crate_dir / "Cargo.toml"
            if not manifest.is_file():
                continue
            with open(manifest, "rb") as f:
                pkg = tomllib.load(f)
            name = pkg["package"]["name"]
            members[name] = manifest
    return members


# ── Dependency extraction ──────────────────────────────────────────

def _resolve_dep_name(dep_name: str, spec: object) -> str:
    if isinstance(spec, dict):
        package_name = spec.get("package")
        if isinstance(package_name, str):
            return package_name
    return dep_name


def extract_deps_from_sections(
    manifest: Path,
    all_names: set[str],
    sections: tuple[str, ...],
) -> set[str]:
    """Extract workspace-internal dependencies from selected manifest sections, including target.*."""
    with open(manifest, "rb") as f:
        data = tomllib.load(f)

    deps: set[str] = set()
    tables = [data, *data.get("target", {}).values()]
    for table in tables:
        if not isinstance(table, dict):
            continue
        for section in sections:
            section_deps = table.get(section, {})
            if not isinstance(section_deps, dict):
                continue
            for dep_name, spec in section_deps.items():
                resolved = _resolve_dep_name(dep_name, spec)
                if resolved in all_names:
                    deps.add(resolved)
    return deps


def extract_deps(manifest: Path, all_names: set[str]) -> set[str]:
    """Extract workspace-internal production dependencies, including target.*.dependencies."""
    return extract_deps_from_sections(manifest, all_names, ("dependencies",))


# ── Cycle detection ────────────────────────────────────────────────

def detect_cycles(graph: dict[str, set[str]]) -> list[list[str]]:
    """Return all cycles found via DFS."""
    WHITE, GRAY, BLACK = 0, 1, 2
    color: dict[str, int] = {n: WHITE for n in graph}
    path: list[str] = []
    cycles: list[list[str]] = []

    def dfs(node: str) -> None:
        color[node] = GRAY
        path.append(node)
        for dep in sorted(graph.get(node, [])):
            if color[dep] == GRAY:
                idx = path.index(dep)
                cycles.append(path[idx:] + [dep])
            elif color[dep] == WHITE:
                dfs(dep)
        path.pop()
        color[node] = BLACK

    for node in sorted(graph):
        if color[node] == WHITE:
            dfs(node)
    return cycles


# ── Main ───────────────────────────────────────────────────────────

def main() -> None:
    root = find_workspace_root()
    members = discover_members(root)
    all_names = set(members.keys())

    # Check for crates in LAYERS that no longer exist
    unknown = set(LAYERS.keys()) - all_names
    if unknown:
        print("WARNING: LAYERS contains unknown crates:", ", ".join(sorted(unknown)))

    # Check for crates not in LAYERS
    missing = all_names - set(LAYERS.keys())
    if missing:
        for name in sorted(missing):
            print(f"ERROR: crate '{name}' not defined in LAYERS")
        sys.exit(1)

    # Build dependency graph (production deps only) and full-section graph
    graph: dict[str, set[str]] = {}
    all_sections_graph: dict[str, set[str]] = {}
    for name, manifest in members.items():
        graph[name] = extract_deps(manifest, all_names)
        all_sections_graph[name] = extract_deps_from_sections(
            manifest, all_names, ALL_DEP_SECTIONS
        )

    violations: list[str] = []

    # Keep the explicit concrete-extension set complete so a new first-party
    # extension cannot silently bypass the composition-root boundary.
    discovered_concrete_extensions = {
        name
        for name in all_names
        if (name.startswith("astrcode-extension-") or name == "astrcode-builtin-extensions")
        and name not in EXTENSION_INFRASTRUCTURE_CRATES
    }
    undeclared_extensions = discovered_concrete_extensions - CONCRETE_EXTENSION_CRATES
    removed_extensions = CONCRETE_EXTENSION_CRATES - discovered_concrete_extensions
    for crate in sorted(undeclared_extensions):
        violations.append(
            f"  concrete extension {crate} is missing from CONCRETE_EXTENSION_CRATES"
        )
    for crate in sorted(removed_extensions):
        violations.append(
            f"  CONCRETE_EXTENSION_CRATES contains missing workspace crate {crate}"
        )

    # Built-in extensions may only depend on astrcode-extension-sdk inside the
    # workspace across all dependency sections (AGENTS.md invariant).
    for crate in sorted(CONCRETE_EXTENSION_CRATES & all_names):
        disallowed = all_sections_graph[crate] - ALLOWED_CONCRETE_EXTENSION_DEPS
        for dep in sorted(disallowed):
            violations.append(
                f"  concrete extension {crate} may only depend on "
                f"astrcode-extension-sdk inside the workspace, found {dep}"
            )

    # astrcode-s5r-runtime is shared strictly between host (astrcode-extensions)
    # and worker (astrcode-extension-worker); no other crate may depend on it.
    for crate, deps in sorted(all_sections_graph.items()):
        if crate == S5R_RUNTIME_CRATE or crate in ALLOWED_S5R_RUNTIME_DEPENDENTS:
            continue
        if S5R_RUNTIME_CRATE in deps:
            violations.append(
                f"  {crate} must not depend on {S5R_RUNTIME_CRATE}; only "
                f"{', '.join(sorted(ALLOWED_S5R_RUNTIME_DEPENDENTS))} may depend on it"
            )

    # The production graph has one owner for concrete first-party extension
    # selection. Test-only dependencies remain available for focused fixtures.
    for crate, deps in sorted(graph.items()):
        if crate == EXTENSION_COMPOSITION_ROOT:
            continue
        for dep in sorted(deps & CONCRETE_EXTENSION_CRATES):
            violations.append(
                f"  {crate} must not depend directly on concrete extension {dep}; "
                f"depend on {EXTENSION_COMPOSITION_ROOT} at the composition boundary"
            )

    # Check layer direction
    for crate, deps in sorted(graph.items()):
        crate_layer = LAYERS[crate]
        for dep in sorted(deps):
            dep_layer = LAYERS[dep]
            if dep_layer >= crate_layer:
                if (crate, dep) in ALLOWED_SAME_LAYER:
                    continue
                direction = "same layer" if dep_layer == crate_layer else "higher layer"
                violations.append(
                    f"  {crate} (L{crate_layer}) -> {dep} (L{dep_layer}) [{direction}]"
                )

    # Check explicit crate boundary rules. These include test-only dependencies
    # when the boundary is part of the embeddable public shape.
    for crate, forbidden in sorted(FORBIDDEN_DEPS.items()):
        deps = all_sections_graph.get(crate, set())
        for dep in sorted(deps & forbidden):
            violations.append(
                f"  {crate} must not depend on first-party default crate {dep}"
            )

    # Check cycles
    cycles = detect_cycles(graph)
    for cycle in cycles:
        violations.append(f"  cycle: {' -> '.join(cycle)}")

    # Print layer map
    by_layer: dict[int, list[str]] = defaultdict(list)
    for name, layer in sorted(LAYERS.items()):
        by_layer[layer].append(name)

    print("Layer hierarchy:")
    for layer in sorted(by_layer):
        label = LAYER_NAMES.get(layer, "?")
        print(f"  L{layer} {label}: {', '.join(by_layer[layer])}")
    print()

    if violations:
        print(f"Found {len(violations)} violation(s):\n")
        for v in violations:
            print(v)
        print(f"\nDependency direction check FAILED.")
        sys.exit(1)
    else:
        print(f"All {len(members)} crates passed dependency direction checks.")


if __name__ == "__main__":
    main()
