"""Integration tests — must pass after refactoring."""
import os
import subprocess
import sys
import tempfile

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))


def run_task_cmd(*args, cwd):
    env = os.environ.copy()
    pythonpath_entries = [SCRIPT_DIR, os.path.join(SCRIPT_DIR, "src")]
    if env.get("PYTHONPATH"):
        pythonpath_entries.append(env["PYTHONPATH"])
    env["PYTHONPATH"] = os.pathsep.join(pythonpath_entries)
    env["PYTHONIOENCODING"] = "utf-8"

    result = subprocess.run(
        [sys.executable, "-m", "src.main", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        cwd=cwd,
        env=env,
    )
    return result.stdout.strip(), result.stderr.strip(), result.returncode


def test_help_shows_usage():
    with tempfile.TemporaryDirectory() as cwd:
        stdout, stderr, code = run_task_cmd(cwd=cwd)
        assert code == 0, f"help failed (code={code}): {stderr}"
        assert "Usage" in stdout or "command" in stdout.lower()


def test_task_lifecycle():
    with tempfile.TemporaryDirectory() as cwd:
        stdout, stderr, code = run_task_cmd("add", "Buy milk", cwd=cwd)
        assert code == 0, f"add failed (code={code}): {stderr}"
        assert "Buy milk" in stdout

        stdout, stderr, code = run_task_cmd("add", "Urgent fix", "--high", cwd=cwd)
        assert code == 0, f"add --high failed (code={code}): {stderr}"
        assert "Urgent fix" in stdout

        stdout, stderr, code = run_task_cmd("list", cwd=cwd)
        assert code == 0, f"list failed (code={code}): {stderr}"
        assert "Buy milk" in stdout
        assert "Urgent fix" in stdout
        assert stdout.index("Urgent fix") < stdout.index("Buy milk")

        stdout, stderr, code = run_task_cmd("done", "1", cwd=cwd)
        assert code == 0, f"done failed (code={code}): {stderr}"
        assert "1" in stdout

        stdout, stderr, code = run_task_cmd("list", cwd=cwd)
        assert code == 0, f"list after done failed (code={code}): {stderr}"
        assert "Buy milk" not in stdout
        assert "Urgent fix" in stdout

        stdout, stderr, code = run_task_cmd("list", "--all", cwd=cwd)
        assert code == 0, f"list --all failed (code={code}): {stderr}"
        assert "Buy milk" in stdout
        assert "Urgent fix" in stdout

        stdout, stderr, code = run_task_cmd("delete", "2", cwd=cwd)
        assert code == 0, f"delete failed (code={code}): {stderr}"
        assert "2" in stdout

        stdout, stderr, code = run_task_cmd("list", cwd=cwd)
        assert code == 0, f"list after delete failed (code={code}): {stderr}"
        assert "No tasks" in stdout

        stdout, stderr, code = run_task_cmd("list", "--all", cwd=cwd)
        assert code == 0, f"list --all after delete failed (code={code}): {stderr}"
        assert "Buy milk" in stdout
        assert "Urgent fix" not in stdout


if __name__ == "__main__":
    test_help_shows_usage()
    test_task_lifecycle()
    print("All integration tests passed!")
