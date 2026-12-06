#!/usr/bin/env python3
"""Compute the next semantic release version from Cargo.toml, SemVer tags, and commits.

Uses strict SemVer ordering (never tag creatordate) and treats Cargo.toml's
`[workspace.package].version` as the authoritative current version.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib
from typing import Iterable

SEMVER_RE = re.compile(r"^v?(\d+)\.(\d+)\.(\d+)$")
RELEASE_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
BREAKING_HEADER_RE = re.compile(r"^[a-zA-Z]+(?:\([^)]+\))?!:")
BREAKING_FOOTER_RE = re.compile(r"(?m)^BREAKING[ -]CHANGE:\s*")
FEAT_HEADER_RE = re.compile(r"^feat(?:\([^)]+\))?:")


@dataclass(frozen=True)
class VersionPlan:
    current: str
    last_tag: str | None
    commit_count: int
    has_changes: bool
    bump_used: str
    next_version: str
    next_tag: str


def parse_semver(raw: str) -> tuple[int, int, int]:
    match = SEMVER_RE.match(raw.strip())
    if not match:
        raise ValueError(f"invalid semantic version: {raw!r}")
    return (int(match.group(1)), int(match.group(2)), int(match.group(3)))


def format_semver(version: tuple[int, int, int]) -> str:
    return f"{version[0]}.{version[1]}.{version[2]}"


def select_latest_semver_tag(tags: Iterable[str]) -> str | None:
    parsed: list[tuple[tuple[int, int, int], str]] = []
    for raw in tags:
        tag = raw.strip()
        match = RELEASE_TAG_RE.match(tag)
        if not match:
            continue
        semver = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
        parsed.append((semver, tag))
    if not parsed:
        return None
    parsed.sort(key=lambda item: item[0])
    return parsed[-1][1]


def classify_commit_bump(
    commits: Iterable[tuple[str, str]],
    current: tuple[int, int, int],
) -> str:
    """Infer bump level from conventional commits.

    On `0.x.y` (Rust/Cargo SemVer): breaking changes bump `minor`, all other
    releasable changes bump `patch`. On `>=1.0.0`: breaking -> `major`,
    `feat` -> `minor`, otherwise `patch`.
    """
    has_breaking = False
    has_feat = False
    for subject, body in commits:
        if BREAKING_HEADER_RE.match(subject.strip()) or BREAKING_FOOTER_RE.search(body):
            has_breaking = True
            break
        if FEAT_HEADER_RE.match(subject.strip()):
            has_feat = True

    if current[0] == 0:
        return "minor" if has_breaking else "patch"
    if has_breaking:
        return "major"
    if has_feat:
        return "minor"
    return "patch"


def apply_bump(current: tuple[int, int, int], bump: str) -> tuple[int, int, int]:
    major, minor, patch = current
    if bump == "major":
        return (major + 1, 0, 0)
    if bump == "minor":
        return (major, minor + 1, 0)
    if bump == "patch":
        return (major, minor, patch + 1)
    raise ValueError(f"unsupported bump type: {bump!r}")


def read_workspace_version(root: Path) -> str:
    manifest = root / "Cargo.toml"
    with open(manifest, "rb") as f:
        data = tomllib.load(f)
    version = data.get("workspace", {}).get("package", {}).get("version")
    if not isinstance(version, str):
        raise RuntimeError(f"[workspace.package].version not found in {manifest}")
    parse_semver(version)
    return version


def _git_output(root: Path, args: list[str]) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=root,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=True,
    )
    return proc.stdout


def read_git_tags(root: Path) -> list[str]:
    out = _git_output(root, ["tag", "--list"])
    return [line.strip() for line in out.splitlines() if line.strip()]


def read_commits_since(root: Path, last_tag: str | None) -> list[tuple[str, str]]:
    rev_range = f"{last_tag}..HEAD" if last_tag else "HEAD"
    # Use ASCII record/unit separators to avoid ambiguity in multi-line commit bodies.
    out = _git_output(
        root,
        ["log", rev_range, "--no-merges", "--format=%s%x1f%b%x1e"],
    )
    commits: list[tuple[str, str]] = []
    for record in out.split("\x1e"):
        record = record.strip()
        if not record:
            continue
        if "\x1f" in record:
            subject, body = record.split("\x1f", 1)
        else:
            subject, body = record, ""
        commits.append((subject.strip(), body.strip()))
    return commits


def compute_version_plan(
    root: Path,
    *,
    bump: str = "auto",
    allow_version_mismatch: bool = False,
) -> VersionPlan:
    current_str = read_workspace_version(root)
    current = parse_semver(current_str)
    last_tag = select_latest_semver_tag(read_git_tags(root))

    if last_tag is not None:
        tag_version = parse_semver(last_tag)
        if tag_version != current and not allow_version_mismatch:
            raise RuntimeError(
                f"Cargo.toml version ({current_str}) does not match latest SemVer tag ({last_tag}); "
                "reconcile them or pass --allow-version-mismatch"
            )

    commits = read_commits_since(root, last_tag)
    commit_count = len(commits)
    has_changes = commit_count > 0

    if bump == "auto":
        bump_used = classify_commit_bump(commits, current)
    elif bump in ("patch", "minor", "major"):
        bump_used = bump
    else:
        raise ValueError(f"unsupported --bump value: {bump!r}")

    next_ver = format_semver(apply_bump(current, bump_used)) if has_changes else current_str
    return VersionPlan(
        current=current_str,
        last_tag=last_tag,
        commit_count=commit_count,
        has_changes=has_changes,
        bump_used=bump_used,
        next_version=next_ver,
        next_tag=f"v{next_ver}",
    )


def main() -> None:
    parser = argparse.ArgumentParser(description="Compute next release version.")
    parser.add_argument(
        "--bump",
        choices=("auto", "patch", "minor", "major"),
        default="auto",
        help="Version bump mode (default: auto from conventional commits).",
    )
    parser.add_argument(
        "--format",
        choices=("env", "json", "version"),
        default="env",
        help="Output format.",
    )
    parser.add_argument(
        "--allow-version-mismatch",
        action="store_true",
        help="Allow Cargo.toml version to differ from latest SemVer git tag.",
    )
    parser.add_argument(
        "--github-output",
        default=None,
        help="Optional path to append GitHub Actions step outputs.",
    )
    args = parser.parse_args()

    root = Path(__file__).resolve().parents[1]
    plan = compute_version_plan(
        root,
        bump=args.bump,
        allow_version_mismatch=args.allow_version_mismatch,
    )

    kv = {
        "current_version": plan.current,
        "last_tag": plan.last_tag or "",
        "commit_count": str(plan.commit_count),
        "has_changes": "true" if plan.has_changes else "false",
        "bump_used": plan.bump_used,
        "next_version": plan.next_version,
        "next_tag": plan.next_tag,
    }

    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as f:
            for k, v in kv.items():
                f.write(f"{k}={v}\n")

    if args.format == "json":
        print(json.dumps(kv, indent=2))
    elif args.format == "version":
        print(plan.next_version)
    else:
        for k, v in kv.items():
            print(f"{k}={v}")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        sys.exit(1)
