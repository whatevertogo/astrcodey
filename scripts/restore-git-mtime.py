#!/usr/bin/env python3
"""Restore deterministic git commit mtimes for unmodified tracked files.

Cargo determines workspace crate freshness using `(mtime, size)` fingerprints.
On CI runners, `actions/checkout` stamps every file with the current wall-clock
time, forcing Cargo to recompile all cached workspace crates on every run.

This script restores each unmodified tracked file's mtime to the timestamp of
the most recent first-parent commit on the base revision that touched it, while
leaving files changed in the current PR/diff at checkout time so Cargo always
recompiles modified sources.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys

_COMMIT_MARKER = "\x1fCOMMIT:"


def _run_git(root: Path, args: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", *args],
        cwd=root,
        capture_output=True,
        check=False,
    )


def _list_tracked_files(root: Path) -> set[str]:
    proc = _run_git(root, ["ls-files", "-z"])
    if proc.returncode != 0:
        raise RuntimeError(f"git ls-files failed: {proc.stderr.decode('utf-8', errors='replace')}")
    return {
        raw.decode("utf-8", errors="surrogateescape")
        for raw in proc.stdout.split(b"\0")
        if raw
    }


def resolve_base_and_changed(
    root: Path,
    *,
    event_name: str = "",
    base_ref: str = "",
) -> tuple[str, set[str]]:
    """Return `(base_rev, changed_files)` for mtime restoration.

    On `pull_request`, `base_rev` is the merge-base (or `HEAD^1` on GitHub's
    synthetic merge commit) and `changed_files` are all paths differing in
    `base_rev..HEAD`. Those changed files are intentionally NOT restored so
    their checkout timestamp stays strictly newer than any cached fingerprint.
    """
    if event_name != "pull_request":
        return "HEAD", set()

    candidates: list[str] = []
    parents_proc = _run_git(root, ["rev-list", "--parents", "-n", "1", "HEAD"])
    if parents_proc.returncode == 0:
        parts = parents_proc.stdout.decode("utf-8", errors="replace").strip().split()
        if len(parts) >= 3:
            candidates.append(parts[1])

    if base_ref:
        for ref in (f"origin/{base_ref}", base_ref):
            mb = _run_git(root, ["merge-base", ref, "HEAD"])
            if mb.returncode == 0:
                sha = mb.stdout.decode("utf-8", errors="replace").strip()
                if sha:
                    candidates.append(sha)

    for base_rev in candidates:
        diff = _run_git(root, ["diff", "--name-only", "-z", f"{base_rev}..HEAD"])
        if diff.returncode == 0:
            changed = {
                raw.decode("utf-8", errors="surrogateescape")
                for raw in diff.stdout.split(b"\0")
                if raw
            }
            return base_rev, changed

    return "HEAD", set()


def restore_mtimes(
    root: Path,
    *,
    event_name: str = "",
    base_ref: str = "",
) -> tuple[int, int]:
    """Restore historical commit mtimes for unmodified tracked files.

    Returns `(restored_count, skipped_changed_count)`.
    """
    tracked = _list_tracked_files(root)
    if not tracked:
        return 0, 0

    base_rev, changed = resolve_base_and_changed(
        root,
        event_name=event_name,
        base_ref=base_ref,
    )
    remaining = tracked - changed
    if not remaining:
        return 0, len(changed)

    proc = subprocess.Popen(
        [
            "git",
            "log",
            "--first-parent",
            "-m",
            f"--format=%x1fCOMMIT:%at",
            "--name-only",
            "-z",
            base_rev,
        ],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None
    assert proc.stderr is not None

    stdout_bytes, stderr_bytes = proc.communicate()
    if proc.returncode != 0:
        raise RuntimeError(
            f"git log failed: {stderr_bytes.decode('utf-8', errors='replace')}"
        )

    current_ts: int | None = None
    restored = 0

    for raw in stdout_bytes.split(b"\0"):
        if not raw:
            continue
        text = raw.decode("utf-8", errors="surrogateescape").lstrip("\n")
        if not text:
            continue
        if _COMMIT_MARKER in text:
            marker_idx = text.rfind(_COMMIT_MARKER)
            ts_str = text[marker_idx + len(_COMMIT_MARKER) :].strip()
            current_ts = int(ts_str)
            continue
        if current_ts is None or text not in remaining:
            continue

        remaining.remove(text)
        target = root / text
        if target.is_file() and not target.is_symlink():
            os.utime(target, (current_ts, current_ts))
            restored += 1
        if not remaining:
            break

    return restored, len(changed)


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Restore git commit mtimes for unmodified tracked files."
    )
    parser.add_argument("--event-name", default="")
    parser.add_argument("--base-ref", default="")
    parser.add_argument("--root", default=".")
    args = parser.parse_args()

    root = Path(args.root).resolve()
    restored, skipped = restore_mtimes(
        root,
        event_name=args.event_name,
        base_ref=args.base_ref,
    )
    print(
        f"Restored git mtimes for {restored} unmodified file(s) "
        f"(kept {skipped} changed file(s) at checkout mtime)."
    )


if __name__ == "__main__":
    main()
