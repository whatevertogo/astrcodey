import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
_SPEC = importlib.util.spec_from_file_location(
    "restore_git_mtime", SCRIPTS_DIR / "restore-git-mtime.py"
)
assert _SPEC is not None and _SPEC.loader is not None
restore_git_mtime = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(restore_git_mtime)


def _git(repo: Path, args: list[str], *, commit_ts: int | None = None) -> None:
    env = os.environ.copy()
    env.setdefault("GIT_AUTHOR_NAME", "Test")
    env.setdefault("GIT_AUTHOR_EMAIL", "test@example.com")
    env.setdefault("GIT_COMMITTER_NAME", "Test")
    env.setdefault("GIT_COMMITTER_EMAIL", "test@example.com")
    if commit_ts is not None:
        stamp = f"{commit_ts} +0000"
        env["GIT_AUTHOR_DATE"] = stamp
        env["GIT_COMMITTER_DATE"] = stamp
    subprocess.run(["git", *args], cwd=repo, env=env, check=True, capture_output=True)


class RestoreGitMtimeTests(unittest.TestCase):
    def test_push_restores_per_file_first_parent_timestamps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _git(repo, ["init", "-b", "main"])

            (repo / "a.rs").write_text("pub fn a() {}\n", encoding="utf-8")
            (repo / "b.rs").write_text("pub fn b() {}\n", encoding="utf-8")
            _git(repo, ["add", "."])
            _git(repo, ["commit", "-m", "initial"], commit_ts=1_700_000_100)

            (repo / "b.rs").write_text("pub fn b() -> i32 { 1 }\n", encoding="utf-8")
            _git(repo, ["add", "b.rs"])
            _git(repo, ["commit", "-m", "update b"], commit_ts=1_700_000_500)

            # Simulate fresh CI checkout stamping all files to now
            now_ts = 1_800_000_000
            os.utime(repo / "a.rs", (now_ts, now_ts))
            os.utime(repo / "b.rs", (now_ts, now_ts))

            restored, skipped = restore_git_mtime.restore_mtimes(repo, event_name="push")
            self.assertEqual((restored, skipped), (2, 0))
            self.assertEqual(int((repo / "a.rs").stat().st_mtime), 1_700_000_100)
            self.assertEqual(int((repo / "b.rs").stat().st_mtime), 1_700_000_500)

    def test_pr_restores_unmodified_files_and_keeps_changed_files_fresh(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _git(repo, ["init", "-b", "main"])

            (repo / "untouched.rs").write_text("pub fn u() {}\n", encoding="utf-8")
            (repo / "edited.rs").write_text("pub fn e() {}\n", encoding="utf-8")
            _git(repo, ["add", "."])
            _git(repo, ["commit", "-m", "base"], commit_ts=1_700_000_200)

            _git(repo, ["checkout", "-b", "feat"])
            # Backdated PR commit older than base to prove changed files are never rewound
            (repo / "edited.rs").write_text("pub fn e() -> u8 { 7 }\n", encoding="utf-8")
            _git(repo, ["add", "edited.rs"])
            _git(repo, ["commit", "-m", "pr edit"], commit_ts=1_700_000_100)

            # Simulate GitHub PR merge commit onto main
            _git(repo, ["checkout", "main"])
            _git(
                repo,
                ["merge", "--no-ff", "feat", "-m", "Merge PR"],
                commit_ts=1_700_000_900,
            )

            checkout_ts = 1_800_000_123
            os.utime(repo / "untouched.rs", (checkout_ts, checkout_ts))
            os.utime(repo / "edited.rs", (checkout_ts, checkout_ts))

            restored, skipped = restore_git_mtime.restore_mtimes(
                repo,
                event_name="pull_request",
                base_ref="main",
            )
            self.assertEqual((restored, skipped), (1, 1))
            self.assertEqual(int((repo / "untouched.rs").stat().st_mtime), 1_700_000_200)
            self.assertEqual(int((repo / "edited.rs").stat().st_mtime), checkout_ts)


if __name__ == "__main__":
    unittest.main()
