//! 报告生成 — JSON / Markdown 输出。

use serde::Serialize;

use crate::{judge::Verdict, metrics::Metrics};

/// 单个 case 的评测结果。
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct EvalResult {
    pub case_id: String,
    pub session_id: String,
    pub passed: bool,
    pub verdicts: Vec<Verdict>,
    pub metrics: Metrics,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub swe_bench_prediction: Option<SweBenchPrediction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// SWE-bench 官方 harness 可消费的单条 prediction。
#[derive(Debug, Clone, serde::Deserialize, Serialize)]
pub struct SweBenchPrediction {
    pub instance_id: String,
    pub model_name_or_path: String,
    pub model_patch: String,
}

/// 评测报告（所有 case 的汇总）。
#[derive(Debug, Clone, Serialize)]
pub struct EvalReport {
    pub results: Vec<EvalResult>,
    pub summary: EvalSummary,
}

/// 汇总统计。
#[derive(Debug, Clone, Serialize)]
pub struct EvalSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub pass_rate: f64,
    pub total_duration_ms: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_cached_input_tokens: u64,
}

impl EvalReport {
    pub fn from_results(results: Vec<EvalResult>) -> Self {
        let total = results.len();
        let passed = results.iter().filter(|r| r.passed).count();
        let failed = total - passed;
        let pass_rate = if total > 0 {
            passed as f64 / total as f64
        } else {
            0.0
        };
        let total_duration_ms = results.iter().map(|r| r.duration_ms).sum();
        let total_input_tokens = results
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.metrics.input_tokens));
        let total_output_tokens = results
            .iter()
            .fold(0u64, |acc, r| acc.saturating_add(r.metrics.output_tokens));
        let total_cached_input_tokens = results.iter().fold(0u64, |acc, r| {
            acc.saturating_add(r.metrics.cached_input_tokens)
        });
        Self {
            results,
            summary: EvalSummary {
                total,
                passed,
                failed,
                pass_rate,
                total_duration_ms,
                total_input_tokens,
                total_output_tokens,
                total_cached_input_tokens,
            },
        }
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn swe_bench_predictions_jsonl(&self) -> Result<String, serde_json::Error> {
        let mut jsonl = String::new();
        for prediction in self
            .results
            .iter()
            .filter_map(|result| result.swe_bench_prediction.as_ref())
        {
            jsonl.push_str(&serde_json::to_string(prediction)?);
            jsonl.push('\n');
        }
        Ok(jsonl)
    }

    pub fn swe_bench_prediction_count(&self) -> usize {
        self.results
            .iter()
            .filter(|result| result.swe_bench_prediction.is_some())
            .count()
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str("# Eval Report\n\n");
        md.push_str(&format!(
            "**Summary:** {}/{} passed ({:.0}%) in {:.1}s\n\n",
            self.summary.passed,
            self.summary.total,
            self.summary.pass_rate * 100.0,
            self.summary.total_duration_ms as f64 / 1000.0,
        ));
        let prediction_count = self.swe_bench_prediction_count();
        if prediction_count > 0 {
            md.push_str(&format!(
                "**SWE-bench predictions:** {prediction_count} generated; use JSON output to \
                 collect `swe_bench_prediction` entries for the official harness.\n\n"
            ));
        }
        md.push_str(
            "| Case | Result | Duration | Tools | Compactions | Tokens (in/out) | Errors |\n",
        );
        md.push_str(
            "|------|--------|----------|-------|-------------|-----------------|--------|\n",
        );
        for r in &self.results {
            let skipped_count = r.verdicts.iter().filter(|v| v.is_skipped()).count();
            let result_str = if !r.passed {
                "❌ Fail".to_string()
            } else if skipped_count > 0 {
                format!("✅ Pass ({skipped_count} skipped)")
            } else {
                "✅ Pass".to_string()
            };
            let tools: usize = r.metrics.tool_calls.values().sum();
            md.push_str(&format!(
                "| {} | {} | {:.1}s | {} | {} | {}/{} | {} |\n",
                r.case_id,
                result_str,
                r.duration_ms as f64 / 1000.0,
                tools,
                r.metrics.compactions,
                r.metrics.input_tokens,
                r.metrics.output_tokens,
                r.metrics.errors,
            ));
        }
        // Failed case details
        let failures: Vec<_> = self.results.iter().filter(|r| !r.passed).collect();
        if !failures.is_empty() {
            md.push_str("\n## Failures\n\n");
            for r in failures {
                md.push_str(&format!("### {}\n\n", r.case_id));
                if let Some(ref err) = r.error {
                    md.push_str(&format!("Error: {err}\n\n"));
                }
                for (i, v) in r.verdicts.iter().enumerate() {
                    match v {
                        Verdict::Fail { reason } => {
                            md.push_str(&format!("- Judge {}: {reason}\n", i + 1));
                        },
                        Verdict::Skipped { reason } => {
                            md.push_str(&format!("- Judge {} (skipped): {reason}\n", i + 1));
                        },
                        Verdict::Pass => {},
                    }
                }
                md.push('\n');
            }
        }
        // Skipped judge details for passing cases
        let skipped_cases: Vec<_> = self
            .results
            .iter()
            .filter(|r| r.passed && r.verdicts.iter().any(Verdict::is_skipped))
            .collect();
        if !skipped_cases.is_empty() {
            md.push_str("\n## Skipped Judges\n\n");
            for r in skipped_cases {
                md.push_str(&format!("### {}\n\n", r.case_id));
                for (i, v) in r.verdicts.iter().enumerate() {
                    if let Verdict::Skipped { reason } = v {
                        md.push_str(&format!("- Judge {}: {reason}\n", i + 1));
                    }
                }
                md.push('\n');
            }
        }
        md
    }

    /// 全部通过返回 true。
    pub fn all_passed(&self) -> bool {
        self.summary.failed == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_renders_skipped_judges_and_serializes_json_fallibly() {
        let report = EvalReport::from_results(vec![EvalResult {
            case_id: "remote-case".to_string(),
            session_id: "sess-1".to_string(),
            passed: true,
            verdicts: vec![
                Verdict::Pass,
                Verdict::Skipped {
                    reason: "event_log judge skipped: metrics not populated".to_string(),
                },
            ],
            metrics: Metrics::default(),
            duration_ms: 1200,
            swe_bench_prediction: None,
            error: None,
        }]);

        assert!(report.all_passed());
        let md = report.to_markdown();
        assert!(md.contains("✅ Pass (1 skipped)"));
        assert!(md.contains("## Skipped Judges"));
        assert!(md.contains("metrics not populated"));
        assert!(!md.contains("## Failures"));

        let json = report.to_json().unwrap();
        assert!(json.contains("\"result\": \"skipped\""));
    }
}
