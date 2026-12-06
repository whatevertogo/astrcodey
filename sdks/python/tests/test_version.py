"""Verify s5r.__version__ stays aligned with pyproject.toml."""

from pathlib import Path
import re
import unittest

import s5r


class VersionTests(unittest.TestCase):
    def test_dunder_version_matches_pyproject(self) -> None:
        pyproject = Path(__file__).resolve().parents[1] / "pyproject.toml"
        text = pyproject.read_text(encoding="utf-8")
        match = re.search(r'(?ms)^\[project\].*?^version\s*=\s*"([^"]+)"', text)
        self.assertIsNotNone(match, "version not found in pyproject.toml")
        assert match is not None
        self.assertEqual(s5r.__version__, match.group(1))


if __name__ == "__main__":
    unittest.main()
