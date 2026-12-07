import importlib.util
from pathlib import Path
import sys
import unittest


def _load_module():
    path = Path(__file__).resolve().parents[1] / "next-release-version.py"
    spec = importlib.util.spec_from_file_location("next_release_version", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


MOD = _load_module()


class NextReleaseVersionTests(unittest.TestCase):
    def test_select_latest_semver_tag_uses_semver_not_lexicographic_or_order(self) -> None:
        tags = [
            "archive/feat-agent-inbox-20260517",
            "v0.3.9",
            "v0.3.21",
            "v0.3.4",
            "v0.3.3",
            "v0.2.17",
            "v0.3.20-rc.1",
            "not-a-tag",
        ]
        self.assertEqual(MOD.select_latest_semver_tag(tags), "v0.3.21")

    def test_select_latest_semver_tag_empty_when_no_release_tags(self) -> None:
        self.assertIsNone(MOD.select_latest_semver_tag(["archive/old", "nightly"]))

    def test_classify_bump_on_0x_treats_breaking_as_minor_and_feat_as_patch(self) -> None:
        self.assertEqual(
            MOD.classify_commit_bump(
                [("feat(cli): add option", ""), ("fix(storage): flush", "")],
                (0, 3, 21),
            ),
            "patch",
        )
        self.assertEqual(
            MOD.classify_commit_bump(
                [("feat(storage)!: upgrade event format to v3", "")],
                (0, 3, 21),
            ),
            "minor",
        )
        self.assertEqual(
            MOD.classify_commit_bump(
                [("refactor(memory): move data dir", "BREAKING CHANGE: new data path")],
                (0, 3, 21),
            ),
            "minor",
        )

    def test_classify_bump_on_1x_follows_full_semver(self) -> None:
        self.assertEqual(
            MOD.classify_commit_bump([("fix: typo", "")], (1, 2, 3)),
            "patch",
        )
        self.assertEqual(
            MOD.classify_commit_bump([("feat: new tool", "")], (1, 2, 3)),
            "minor",
        )
        self.assertEqual(
            MOD.classify_commit_bump([("feat!: drop legacy api", "")], (1, 2, 3)),
            "major",
        )

    def test_apply_bump(self) -> None:
        self.assertEqual(MOD.apply_bump((0, 3, 21), "patch"), (0, 3, 22))
        self.assertEqual(MOD.apply_bump((0, 3, 21), "minor"), (0, 4, 0))
        self.assertEqual(MOD.apply_bump((0, 3, 21), "major"), (1, 0, 0))


if __name__ == "__main__":
    unittest.main()
