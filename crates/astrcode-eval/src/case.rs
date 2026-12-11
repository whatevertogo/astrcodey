//! Eval case 定义与加载。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use walkdir::WalkDir;

use crate::EvalError;

/// 单个评测用例。
#[derive(Debug, Clone, Deserialize)]
pub struct EvalCase {
    /// 用例唯一标识。
    pub id: String,
    /// 用例描述。
    #[serde(default)]
    pub description: String,
    /// 工作目录准备策略。
    #[serde(default)]
    pub setup: Setup,
    /// 用户 prompt 列表（按顺序提交）。
    pub prompts: Vec<String>,
    /// 判定条件列表。
    pub judges: Vec<JudgeConfig>,
    /// 超时秒数。`0` 表示不限制完成时间。
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// 标签（用于过滤）。
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

/// 默认 case 超时时间（秒）。
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// 不限制 case 完成时间。
pub const NO_TIMEOUT_SECS: u64 = 0;

/// 工作目录准备策略。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Setup {
    /// 从模板目录复制。
    Template { path: String },
    /// Git clone + checkout。
    Git { repo: String, commit: String },
    /// 空临时目录。
    #[default]
    Empty,
}

/// Judge 配置（从 TOML 声明式定义）。
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JudgeConfig {
    /// 执行命令检查 exit code。
    Command {
        command: String,
        #[serde(default)]
        expect_exit_code: Option<i32>,
    },
    /// 检查文件内容。
    FileContains {
        path: String,
        #[serde(default)]
        contains: Option<String>,
        #[serde(default)]
        not_contains: Option<String>,
    },
    /// 检查文件是否存在。
    FileExists {
        path: String,
        #[serde(default = "default_true")]
        exists: bool,
    },
    /// 检查 event log 条件。
    EventLog { condition: String },
    /// 生成 SWE-bench 官方 harness 可消费的 prediction。
    SweBenchPatch { instance_id: String },
}

fn default_true() -> bool {
    true
}

fn is_skipped_fixture_dir(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0 && entry.file_type().is_dir() && entry.file_name() == "fixtures"
}

/// 从目录递归加载所有 .toml case 文件（跳过 `fixtures/` 子目录与 `Cargo.toml`），
/// 按 `case.id` 稳定排序并拒绝重复的 case ID。
pub fn load_case_set(dir: &Path) -> Result<Vec<EvalCase>, EvalError> {
    if !dir.exists() {
        return Err(EvalError::CaseLoad(format!(
            "cases directory not found: {}",
            dir.display()
        )));
    }

    let mut cases = Vec::new();
    let mut seen_ids: HashMap<String, PathBuf> = HashMap::new();
    let walker = WalkDir::new(dir)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !is_skipped_fixture_dir(entry));
    for entry in walker {
        let entry = entry.map_err(|e| EvalError::CaseLoad(e.to_string()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.file_name().is_some_and(|name| name == "Cargo.toml") {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "toml") {
            let case = load_single_case(path)?;
            if let Some(first_path) = seen_ids.insert(case.id.clone(), path.to_path_buf()) {
                return Err(EvalError::CaseLoad(format!(
                    "duplicate eval case id `{}` in {} and {}",
                    case.id,
                    first_path.display(),
                    path.display()
                )));
            }
            cases.push(case);
        }
    }
    cases.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cases)
}

fn load_single_case(path: &Path) -> Result<EvalCase, EvalError> {
    let content = std::fs::read_to_string(path).map_err(|e| EvalError::CaseLoad(e.to_string()))?;
    toml::from_str(&content).map_err(|e| EvalError::CaseLoad(format!("{path:?}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_case_toml(id: &str) -> String {
        format!(
            r#"
id = "{id}"
prompts = ["hello"]
[[judges]]
type = "file_exists"
path = "out.txt"
"#
        )
    }

    #[test]
    fn load_case_set_skips_fixtures_cargo_toml_and_sorts_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let cases_dir = dir.path().join("cases");
        let fixture_pkg = dir.path().join("fixtures").join("buggy-rust");
        std::fs::create_dir_all(&cases_dir).unwrap();
        std::fs::create_dir_all(&fixture_pkg).unwrap();

        std::fs::write(cases_dir.join("zeta.toml"), sample_case_toml("case-z")).unwrap();
        std::fs::write(cases_dir.join("alpha.toml"), sample_case_toml("case-a")).unwrap();
        std::fs::write(
            fixture_pkg.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(fixture_pkg.join("ignored.toml"), "not valid eval case").unwrap();

        let loaded = load_case_set(dir.path()).unwrap();
        let ids: Vec<&str> = loaded.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["case-a", "case-z"]);
    }

    #[test]
    fn load_case_set_rejects_duplicate_case_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("first.toml"), sample_case_toml("dup-id")).unwrap();
        std::fs::write(dir.path().join("second.toml"), sample_case_toml("dup-id")).unwrap();

        let err = load_case_set(dir.path()).unwrap_err();
        assert!(err.to_string().contains("duplicate eval case id `dup-id`"));
    }
}
