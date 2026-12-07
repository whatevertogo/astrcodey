#!/usr/bin/env bash
# Synchronize or strictly verify release-facing version metadata across
# Cargo workspace, lockfiles, npm packages, frontend, and Tauri config.
#
# Usage:
#   scripts/bump-release-version.sh <version>
#   scripts/bump-release-version.sh --check <version>

set -euo pipefail

MODE="bump"
if [[ "${1:-}" == "--check" ]]; then
  MODE="check"
  shift
fi

VERSION="${1:?Usage: scripts/bump-release-version.sh [--check] <version>}"
if [[ ! "${VERSION}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "error: invalid semantic version '${VERSION}' (expected X.Y.Z)" >&2
  exit 1
fi

PYTHON_BIN="$(command -v python3 || command -v python)"
if [[ -z "${PYTHON_BIN}" ]]; then
  echo "error: python3/python is required" >&2
  exit 1
fi

if [[ "${MODE}" == "check" ]]; then
  "${PYTHON_BIN}" - "${VERSION}" <<'PY'
import json
from pathlib import Path
import sys
import tomllib

expected = sys.argv[1]
errors: list[str] = []

with open("Cargo.toml", "rb") as f:
    cargo_data = tomllib.load(f)
ws_version = cargo_data.get("workspace", {}).get("package", {}).get("version")
if ws_version != expected:
    errors.append(f"Cargo.toml [workspace.package].version is {ws_version!r}, expected {expected!r}")

with open("Cargo.lock", "rb") as f:
    root_lock = tomllib.load(f)
for pkg in root_lock.get("package", []):
    if "source" not in pkg and pkg.get("version") != expected:
        errors.append(f"Cargo.lock local package {pkg.get('name')!r} is {pkg.get('version')!r}, expected {expected!r}")

guest_lock_path = Path("crates/astrcode-extensions/tests/s5r-guest/Cargo.lock")
if guest_lock_path.is_file():
    with open(guest_lock_path, "rb") as f:
        guest_lock = tomllib.load(f)
    for pkg in guest_lock.get("package", []):
        name = pkg.get("name", "")
        if "source" not in pkg and name.startswith("astrcode") and pkg.get("version") != expected:
            errors.append(
                f"{guest_lock_path} local package {name!r} is {pkg.get('version')!r}, expected {expected!r}"
            )

tauri_conf = json.loads(Path("src-tauri/tauri.conf.json").read_text(encoding="utf-8"))
if "version" in tauri_conf and tauri_conf["version"] != expected:
    errors.append(
        f"src-tauri/tauri.conf.json version is {tauri_conf['version']!r}, expected omission (inherit Cargo.toml) or {expected!r}"
    )

npm_pkg = json.loads(Path("npm/astrcode/package.json").read_text(encoding="utf-8"))
if npm_pkg.get("version") != expected:
    errors.append(f"npm/astrcode/package.json version is {npm_pkg.get('version')!r}, expected {expected!r}")
for dep_name, dep_ver in npm_pkg.get("optionalDependencies", {}).items():
    if dep_ver != expected:
        errors.append(
            f"npm/astrcode/package.json optionalDependencies[{dep_name!r}] is {dep_ver!r}, expected {expected!r}"
        )

fe_pkg = json.loads(Path("frontend/package.json").read_text(encoding="utf-8"))
if fe_pkg.get("version") != expected:
    errors.append(f"frontend/package.json version is {fe_pkg.get('version')!r}, expected {expected!r}")

fe_lock = json.loads(Path("frontend/package-lock.json").read_text(encoding="utf-8"))
if fe_lock.get("version") != expected:
    errors.append(f"frontend/package-lock.json version is {fe_lock.get('version')!r}, expected {expected!r}")
root_fe_pkg = fe_lock.get("packages", {}).get("", {})
if root_fe_pkg.get("version") != expected:
    errors.append(
        f"frontend/package-lock.json packages[''].version is {root_fe_pkg.get('version')!r}, expected {expected!r}"
    )

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)

print(f"All release metadata files match version {expected}")
PY

  cargo tree --locked --depth 0 >/dev/null
  cargo tree \
    --manifest-path crates/astrcode-extensions/tests/s5r-guest/Cargo.toml \
    --locked --depth 0 >/dev/null
  echo "Verified Cargo.lock consistency for ${VERSION}"
  exit 0
fi

OLD=$("${PYTHON_BIN}" - <<'PY'
import tomllib

with open("Cargo.toml", "rb") as f:
    data = tomllib.load(f)
version = data.get("workspace", {}).get("package", {}).get("version")
if not isinstance(version, str):
    raise SystemExit("workspace.package version not found")
print(version)
PY
)

"${PYTHON_BIN}" - "${VERSION}" "${OLD}" <<'PY'
import json
from pathlib import Path
import re
import sys

version = sys.argv[1]
old = sys.argv[2]

def replace_workspace_version(path: Path) -> None:
    text = path.read_text(encoding="utf-8")
    updated = re.sub(
        rf'(?ms)(^\[workspace\.package\].*?^version = "){re.escape(old)}(")',
        rf"\g<1>{version}\2",
        text,
        count=1,
    )
    if updated == text and old != version:
        raise SystemExit(f"failed to update workspace version in {path}")
    path.write_text(updated, encoding="utf-8")

def update_npm_package(path: Path) -> None:
    data = json.loads(path.read_text(encoding="utf-8"))
    data["version"] = version
    if "optionalDependencies" in data:
        data["optionalDependencies"] = {
            name: version for name in data["optionalDependencies"]
        }
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")

replace_workspace_version(Path("Cargo.toml"))
update_npm_package(Path("npm/astrcode/package.json"))

# Ensure tauri.conf.json continues to inherit version from src-tauri/Cargo.toml.
tauri_path = Path("src-tauri/tauri.conf.json")
tauri_data = json.loads(tauri_path.read_text(encoding="utf-8"))
if "version" in tauri_data:
    del tauri_data["version"]
    tauri_path.write_text(json.dumps(tauri_data, indent=2) + "\n", encoding="utf-8")
PY

# Update only workspace package entries in Cargo.lock without touching third-party deps.
cargo update --workspace
cargo update \
  --manifest-path crates/astrcode-extensions/tests/s5r-guest/Cargo.toml \
  --workspace

# Keep frontend package metadata and its lockfile in sync through npm.
npm version "${VERSION}" --no-git-tag-version --allow-same-version --prefix frontend

echo "Synchronized release metadata from ${OLD} to ${VERSION}"
