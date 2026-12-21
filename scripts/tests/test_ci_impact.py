import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import ci_impact  # noqa: E402
from ci_impact import (  # noqa: E402
    RustChangeLevel,
    classify_rust_source_change,
    compute_impact,
    crate_has_runnable_doctests,
    has_cfg_test_external_mod,
    rust_source_has_runnable_doctests,
)


class RustSyntaxClassifierTests(unittest.TestCase):
    def test_non_doc_comments_and_whitespace_are_comments_only(self) -> None:
        old_src = """
        // old comment
        pub fn add<'a>(input: &'a str) -> usize {
            input.len() /* inline block /* nested */ comment */
        }
        """
        new_src = """
        // updated explanation comment
        pub fn add<'a>(
            input: &'a str,
        ) -> usize {
            input.len()
        }
        """
        # Note: trailing comma in fn args adds a punct token; test pure comment/whitespace first
        new_src_same_tokens = """
        // updated explanation comment
        pub fn add<'a>(
            input: &'a str
        ) -> usize {
            input.len()
        }
        """
        self.assertEqual(
            classify_rust_source_change(old_src, new_src_same_tokens),
            RustChangeLevel.COMMENTS_ONLY,
        )
        self.assertEqual(
            classify_rust_source_change(old_src, new_src),
            RustChangeLevel.PRODUCTION,
        )

    def test_doc_comment_change_is_crate_local(self) -> None:
        old_src = "/// Old docs\npub fn run() -> bool { true }\n"
        new_src = "/// Updated docs with example\npub fn run() -> bool { true }\n"
        self.assertEqual(
            classify_rust_source_change(old_src, new_src),
            RustChangeLevel.CRATE_LOCAL,
        )

    def test_inline_cfg_test_module_edit_is_crate_local(self) -> None:
        old_src = """
        pub fn compute(x: i32) -> i32 {
            let msg = "string with } and #[cfg(test)] inside";
            x + msg.len() as i32
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn works() {
                assert_eq!(compute(1), 39);
            }
        }
        """
        new_src = """
        pub fn compute(x: i32) -> i32 {
            let msg = "string with } and #[cfg(test)] inside";
            x + msg.len() as i32
        }

        #[allow(clippy::bool_assert_comparison)]
        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn works_with_more_cases() {
                assert_eq!(compute(1), 39);
                assert_eq!(compute(2), 40);
            }
        }
        """
        self.assertEqual(
            classify_rust_source_change(old_src, new_src),
            RustChangeLevel.CRATE_LOCAL,
        )

    def test_cfg_any_test_or_testing_feature_remains_production(self) -> None:
        old_src = """
        #[cfg(any(test, feature = "testing"))]
        pub fn helper() -> usize { 1 }
        """
        new_src = """
        #[cfg(any(test, feature = "testing"))]
        pub fn helper() -> usize { 2 }
        """
        self.assertEqual(
            classify_rust_source_change(old_src, new_src),
            RustChangeLevel.PRODUCTION,
        )

    def test_raw_strings_and_lifetimes_do_not_confuse_braces(self) -> None:
        old_src = r'''
        pub fn label<'a>(s: &'a str) -> &'static str {
            let _raw = r#"unbalanced { brace inside raw string"#;
            let _ch = '{';
            if s.is_empty() { "empty" } else { "non-empty" }
        }
        #[cfg(test)]
        fn helper_assert() { assert_eq!(label(""), "empty"); }
        '''
        new_src = r'''
        pub fn label<'a>(s: &'a str) -> &'static str {
            let _raw = r#"unbalanced { brace inside raw string"#;
            let _ch = '{';
            if s.is_empty() { "empty" } else { "non-empty" }
        }
        #[cfg(test)]
        fn helper_assert() { assert_eq!(label("x"), "non-empty"); }
        '''
        self.assertEqual(
            classify_rust_source_change(old_src, new_src),
            RustChangeLevel.CRATE_LOCAL,
        )

    def test_external_mod_tests_detection(self) -> None:
        gated = "pub mod sub;\n#[cfg(test)]\nmod tests;\n"
        ungated = "pub mod sub;\nmod tests;\n"
        feature_gated = '#[cfg(any(test, feature = "testing"))]\npub mod tests;\n'
        self.assertTrue(has_cfg_test_external_mod(gated, "tests"))
        self.assertFalse(has_cfg_test_external_mod(ungated, "tests"))
        self.assertFalse(has_cfg_test_external_mod(feature_gated, "tests"))

    def test_doctest_detection_distinguishes_runnable_vs_non_rust_blocks(self) -> None:
        self.assertFalse(
            rust_source_has_runnable_doctests(
                '/// ```toml\n/// key = "value"\n/// ```\npub struct Cfg;\n'
            )
        )
        self.assertFalse(
            rust_source_has_runnable_doctests(
                '/// ```ignore\n/// foo();\n/// ```\npub fn f() {}\n'
            )
        )
        self.assertFalse(
            rust_source_has_runnable_doctests(
                "/// Strip inline ```xml ``` fences.\n#[doc(hidden)]\npub fn f() {}\n"
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                "/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn f() {}\n"
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                "//! ```no_run\n//! demo();\n//! ```\n"
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                "/// ```compile_fail,E0308\n/// let x: usize = \"bad\";\n/// ```\npub fn f() {}\n"
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                "/// Example:\n///\n///     let x = 1;\n///     assert_eq!(x, 1);\npub fn f() {}\n"
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                '#[doc = include_str!("../README.md")]\npub fn f() {}\n'
            )
        )
        self.assertTrue(
            rust_source_has_runnable_doctests(
                "/**\n * ```rust\n * let x = 1;\n * ```\n */\npub fn f() {}\n"
            )
        )


class WorkspaceImpactGraphTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.root = ci_impact._CHECK_DEPS.find_workspace_root()

    def test_docs_only_skips_all_heavy_jobs(self) -> None:
        plan = compute_impact(
            self.root,
            [
                "README.md",
                "CHANGELOG.md",
                "cliff.toml",
                "docs/architecture.md",
                ".gitattributes",
                ".github/workflows/weekly-release.yml",
            ],
        )
        self.assertFalse(plan.run_rust)
        self.assertFalse(plan.run_rust_fmt)
        self.assertFalse(plan.run_frontend)
        self.assertFalse(plan.run_python_sdk)
        self.assertFalse(plan.run_audit)

    def test_agents_skills_and_pr_template_skip_heavy_jobs(self) -> None:
        plan = compute_impact(
            self.root,
            [
                ".agents/skills/pr-generator/SKILL.md",
                ".agents/skills/pr-generator/evals/evals.json",
                ".github/PULL_REQUEST_TEMPLATE.md",
                ".gitignore",
            ],
        )
        self.assertFalse(plan.run_rust)
        self.assertFalse(plan.run_rust_fmt)
        self.assertFalse(plan.run_frontend)
        self.assertFalse(plan.run_python_sdk)
        self.assertFalse(plan.run_audit)

    def test_astrcode_skills_skip_heavy_jobs(self) -> None:
        plan = compute_impact(
            self.root,
            [
                ".astrcode/Skills/publish-version/Skill.md",
            ],
        )
        self.assertFalse(plan.full_workspace)
        self.assertFalse(plan.run_rust)
        self.assertFalse(plan.run_rust_fmt)
        self.assertFalse(plan.run_frontend)
        self.assertFalse(plan.run_python_sdk)
        self.assertFalse(plan.run_audit)
        self.assertEqual(plan.affected_crates, [])

    def test_frontend_only_skips_rust_and_python(self) -> None:
        plan = compute_impact(self.root, ["frontend/src/store/index.ts"])
        self.assertTrue(plan.run_frontend)
        self.assertFalse(plan.run_rust)
        self.assertFalse(plan.run_python_sdk)
        self.assertFalse(plan.needs_desktop)

    def test_leaf_extension_selects_reverse_closure_without_desktop(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-builtin-extensions/src/todo_tool.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertFalse(plan.full_workspace)
        self.assertFalse(plan.needs_desktop)
        self.assertIn("astrcode-builtin-extensions", plan.affected_crates)
        self.assertIn("astrcode-bundled-extensions", plan.affected_crates)
        self.assertIn("astrcode-runtime", plan.affected_crates)
        self.assertNotIn("astrcode-desktop", plan.affected_crates)
        self.assertNotIn("astrcode-extension-memory", plan.affected_crates)

    def test_external_cfg_test_file_in_core_stays_crate_local(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-core/src/event/tests.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertFalse(plan.full_workspace)
        self.assertFalse(plan.needs_desktop)
        self.assertFalse(plan.needs_doctests)
        self.assertFalse(plan.needs_eval)
        self.assertEqual(plan.affected_crates, ["astrcode-core"])
        self.assertEqual(plan.rust_pkg_args, "-p astrcode-core")
        self.assertEqual(plan.rust_nextest_filter, "package(astrcode-core)")

    def test_core_production_change_escalates_to_core_workspace_without_desktop(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-core/src/llm.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertTrue(plan.full_workspace)
        self.assertFalse(plan.needs_desktop)
        self.assertTrue(plan.needs_doctests)
        self.assertTrue(plan.needs_eval)
        self.assertEqual(plan.rust_pkg_args, "--workspace --exclude astrcode-desktop")
        self.assertEqual(plan.rust_nextest_filter, "")

    def test_sdk_change_skips_desktop_and_ts_protocol_check(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-extension-sdk/src/lib.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertTrue(plan.full_workspace)
        self.assertFalse(plan.needs_desktop)
        self.assertFalse(plan.needs_ts_protocol_check)
        self.assertTrue(plan.needs_s5r_conformance)
        self.assertTrue(plan.needs_doctests)

    def test_infra_change_enables_desktop_and_core_workspace(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-infra/src/log.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertTrue(plan.full_workspace)
        self.assertTrue(plan.needs_desktop)
        self.assertTrue(plan.needs_doctests)
        self.assertTrue(plan.needs_ts_protocol_check)

    def test_server_change_skips_doctests_eval_and_desktop(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-server/src/http/server.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertFalse(plan.full_workspace)
        self.assertFalse(plan.needs_desktop)
        self.assertFalse(plan.needs_doctests)
        self.assertFalse(plan.needs_eval)
        self.assertEqual(
            plan.rust_nextest_filter,
            "package(astrcode-cli) | package(astrcode-server)",
        )

    def test_eval_change_enables_pyarrow_without_doctests_or_desktop(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-eval/src/adapter.rs"],
        )
        self.assertTrue(plan.run_rust)
        self.assertFalse(plan.full_workspace)
        self.assertTrue(plan.needs_eval)
        self.assertFalse(plan.needs_doctests)
        self.assertFalse(plan.needs_desktop)
        self.assertEqual(plan.rust_nextest_filter, "package(astrcode-eval)")

    def test_desktop_only_change_isolates_to_desktop_jobs(self) -> None:
        plan = compute_impact(
            self.root,
            ["src-tauri/src/paths.rs"],
        )
        self.assertFalse(plan.run_rust)
        self.assertTrue(plan.run_rust_fmt)
        self.assertTrue(plan.needs_desktop)
        self.assertFalse(plan.needs_doctests)
        self.assertFalse(plan.needs_eval)
        self.assertEqual(plan.affected_crates, ["astrcode-desktop"])
        self.assertEqual(plan.rust_pkg_args, "")
        self.assertEqual(plan.rust_doc_pkg_args, "")

    def test_workspace_doctest_scan_matches_only_crates_with_doctests(self) -> None:
        members = ci_impact._CHECK_DEPS.discover_members(self.root)
        crates_with_doctests = sorted(
            name for name, manifest in members.items() if crate_has_runnable_doctests(manifest)
        )
        self.assertEqual(
            crates_with_doctests,
            [
                "astrcode-extension-sdk",
                "astrcode-extension-worker",
                "astrcode-infra",
                "astrcode-s5r-runtime",
            ],
        )

    def test_push_to_main_runs_everything_including_release_build(self) -> None:
        plan = compute_impact(self.root, [], event_name="push")
        self.assertTrue(plan.full_workspace)
        self.assertTrue(plan.run_rust)
        self.assertTrue(plan.needs_desktop)
        self.assertTrue(plan.needs_doctests)
        self.assertTrue(plan.needs_eval)
        self.assertTrue(plan.run_frontend)
        self.assertTrue(plan.run_python_sdk)
        self.assertTrue(plan.run_audit)
        self.assertTrue(plan.run_release_build)

    def test_push_code_to_main_still_runs_everything(self) -> None:
        plan = compute_impact(
            self.root,
            ["crates/astrcode-server/src/http/server.rs"],
            event_name="push",
        )
        self.assertTrue(plan.full_workspace)
        self.assertTrue(plan.run_rust)
        self.assertTrue(plan.needs_desktop)
        self.assertTrue(plan.run_release_build)

    def test_push_docs_only_to_main_skips_heavy_jobs(self) -> None:
        plan = compute_impact(
            self.root,
            ["README.md", "docs/architecture.md", ".agents/skills/pr-generator/SKILL.md"],
            event_name="push",
        )
        self.assertFalse(plan.full_workspace)
        self.assertFalse(plan.run_rust)
        self.assertFalse(plan.run_rust_fmt)
        self.assertFalse(plan.needs_desktop)
        self.assertFalse(plan.run_frontend)
        self.assertFalse(plan.run_python_sdk)
        self.assertFalse(plan.run_audit)
        self.assertFalse(plan.run_release_build)


if __name__ == "__main__":
    unittest.main()
