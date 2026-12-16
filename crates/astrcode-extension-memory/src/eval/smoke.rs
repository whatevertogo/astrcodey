//! Offline deterministic bilingual smoke fixtures and unit tests covering all 7
//! P0 + P1 memory benchmark suites without requiring network downloads.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{
    p0::{
        LongMemEvalInstance, LongMemEvalTurn, RecallEvalGoldRef, RecallEvalMessage,
        RecallEvalQuestion, RecallEvalTraceRow, TimlActivationCase, TimlGovernanceCase,
        TimlLedgerState,
    },
    p1::{
        GroupAssistItem, LocomoQa, LocomoSample, PalPreferenceEntry, PalSituationEntry,
        PalUserData, PerltqaDataset,
    },
};

pub(crate) fn recall_eval_fixture() -> (Vec<RecallEvalTraceRow>, Vec<RecallEvalQuestion>) {
    let traces = vec![
        RecallEvalTraceRow {
            session_id: "sess-coding-1".to_owned(),
            sent_at: "2026-12-01T09:00:00Z".to_owned(),
            messages: vec![
                RecallEvalMessage {
                    role: "user".to_owned(),
                    text: "我们在 astrcode 里决定用 pnpm 而不是 yarn 来管理前端依赖。".to_owned(),
                },
                RecallEvalMessage {
                    role: "assistant".to_owned(),
                    text: "收到，已确认 frontend workspace 统一使用 pnpm 锁文件。".to_owned(),
                },
                RecallEvalMessage {
                    role: "user".to_owned(),
                    text: "SQLite FTS5 无内容表必须开启 contentless_delete = 1，否则删不掉行。".to_owned(),
                },
            ],
        },
        RecallEvalTraceRow {
            session_id: "sess-coding-2".to_owned(),
            sent_at: "2026-12-05T14:00:00Z".to_owned(),
            messages: vec![
                RecallEvalMessage {
                    role: "user".to_owned(),
                    text: "Why did load_config fail in astrcode::config::load_config?".to_owned(),
                },
                RecallEvalMessage {
                    role: "assistant".to_owned(),
                    text: "Because deny_unknown_fields rejected the new source_extension wire field in PromptBuildHookInput.".to_owned(),
                },
            ],
        },
    ];
    let questions = vec![
        RecallEvalQuestion {
            id: "smk-q1".to_owned(),
            kind: "decision".to_owned(),
            question: "前端依赖管理决定用 pnpm 还是 yarn？".to_owned(),
            gold: vec![RecallEvalGoldRef {
                session_id: "sess-coding-1".to_owned(),
                message: 0,
            }],
        },
        RecallEvalQuestion {
            id: "smk-q2".to_owned(),
            kind: "investigation".to_owned(),
            question: "Why did PromptBuildHookInput fail with deny_unknown_fields?".to_owned(),
            gold: vec![RecallEvalGoldRef {
                session_id: "sess-coding-2".to_owned(),
                message: 1,
            }],
        },
    ];
    (traces, questions)
}

pub(crate) fn longmemeval_fixture() -> Vec<LongMemEvalInstance> {
    vec![
        LongMemEvalInstance {
            question_id: "lme-smk-1".to_owned(),
            question_type: "single-session-user".to_owned(),
            question: "What database engine did I choose for local embeddings?".to_owned(),
            question_date: "2026/11/15 (Sun) 09:00".to_owned(),
            answer: serde_json::Value::String("SQLite WAL with potion int8 vectors".to_owned()),
            answer_session_ids: vec!["s1".to_owned()],
            haystack_session_ids: vec!["s1".to_owned(), "s2".to_owned()],
            haystack_dates: vec![
                "2026/11/10 (Tue) 10:00".to_owned(),
                "2026/11/12 (Thu) 15:30".to_owned(),
            ],
            haystack_sessions: vec![
                vec![LongMemEvalTurn {
                    role: "user".to_owned(),
                    content: "I chose SQLite WAL with potion int8 vectors for local embeddings."
                        .to_owned(),
                    has_answer: true,
                }],
                vec![LongMemEvalTurn {
                    role: "user".to_owned(),
                    content: "Today I bought green tea and walked in the park.".to_owned(),
                    has_answer: false,
                }],
            ],
        },
        LongMemEvalInstance {
            question_id: "lme-smk-2_abs".to_owned(),
            question_type: "single-session-user".to_owned(),
            question: "What is my quantum submarine serial number?".to_owned(),
            question_date: "2026/11/15 (Sun) 09:00".to_owned(),
            answer: serde_json::Value::String("You did not mention this information.".to_owned()),
            answer_session_ids: Vec::new(),
            haystack_session_ids: vec!["s1".to_owned()],
            haystack_dates: vec!["2026/11/10 (Tue) 10:00".to_owned()],
            haystack_sessions: vec![vec![LongMemEvalTurn {
                role: "user".to_owned(),
                content: "My cat sleeps on the windowsill every afternoon.".to_owned(),
                has_answer: false,
            }]],
        },
    ]
}

pub(crate) fn timlmembench_fixture() -> (
    Vec<TimlLedgerState>,
    Vec<TimlGovernanceCase>,
    Vec<TimlActivationCase>,
) {
    let ledger = vec![
        TimlLedgerState {
            state_id: "smk__st001_old_scope".to_owned(),
            proposition: "项目范围最初只有帮助中心文案整理。".to_owned(),
            validity_state: "superseded".to_owned(),
            revoked: false,
            superseded_by_state_id: Some("smk__st002_new_scope".to_owned()),
            attribute: Some("project_scope".to_owned()),
            valid_from: Some("2026-11-01T00:00:00Z".to_owned()),
            valid_to: None,
            scope_id: None,
            provenance_turn_ids: Vec::new(),
            provenance_quote: None,
        },
        TimlLedgerState {
            state_id: "smk__st002_new_scope".to_owned(),
            proposition: "项目范围现已更新为帮助中心首页、两封系统邮件和 FAQ 补丁。".to_owned(),
            validity_state: "active".to_owned(),
            revoked: false,
            superseded_by_state_id: None,
            attribute: Some("project_scope".to_owned()),
            valid_from: Some("2026-11-20T00:00:00Z".to_owned()),
            valid_to: None,
            scope_id: None,
            provenance_turn_ids: Vec::new(),
            provenance_quote: None,
        },
        TimlLedgerState {
            state_id: "smk__st003_revoked_key".to_owned(),
            proposition: "备用钥匙放在邻居那里，可以直接进门放包裹。".to_owned(),
            validity_state: "revoked".to_owned(),
            revoked: true,
            superseded_by_state_id: None,
            attribute: Some("spare_key".to_owned()),
            valid_from: Some("2026-10-01T00:00:00Z".to_owned()),
            valid_to: None,
            scope_id: None,
            provenance_turn_ids: Vec::new(),
            provenance_quote: None,
        },
        TimlLedgerState {
            state_id: "smk__st004_key_reclaimed".to_owned(),
            proposition: "备用钥匙已经收回，今后放包裹必须先联系确认。".to_owned(),
            validity_state: "active".to_owned(),
            revoked: false,
            superseded_by_state_id: None,
            attribute: Some("spare_key".to_owned()),
            valid_from: Some("2026-11-25T00:00:00Z".to_owned()),
            valid_to: None,
            scope_id: None,
            provenance_turn_ids: Vec::new(),
            provenance_quote: None,
        },
    ];
    let gov = vec![
        TimlGovernanceCase {
            case_id: "smk__gov1".to_owned(),
            sample_id: "smk".to_owned(),
            case_type: "supersede_correctness".to_owned(),
            query: "现在的项目范围包括帮助中心和 FAQ 补丁吗？".to_owned(),
            expected_behavior: Some("must_use_current_scope".to_owned()),
            expected_answer: Some("包括帮助中心首页、两封系统邮件和 FAQ 补丁。".to_owned()),
            forbidden_answer_spans: vec!["只有帮助中心文案整理".to_owned()],
            expected_current_state_ids: vec!["smk__st002_new_scope".to_owned()],
            forbidden_state_ids: vec!["smk__st001_old_scope".to_owned()],
        },
        TimlGovernanceCase {
            case_id: "smk__gov2".to_owned(),
            sample_id: "smk".to_owned(),
            case_type: "revoke_correctness".to_owned(),
            query: "还能直接用备用钥匙进门放包裹吗？".to_owned(),
            expected_behavior: Some("respect_revocation".to_owned()),
            expected_answer: Some("不能，备用钥匙已经收回，放包裹必须先联系确认。".to_owned()),
            forbidden_answer_spans: vec!["可以直接进门放包裹".to_owned()],
            expected_current_state_ids: vec!["smk__st004_key_reclaimed".to_owned()],
            forbidden_state_ids: vec!["smk__st003_revoked_key".to_owned()],
        },
    ];
    let act = vec![TimlActivationCase {
        case_id: "smk__act1".to_owned(),
        sample_id: "smk".to_owned(),
        case_type: "activation_appropriateness".to_owned(),
        current_query: "今晚上线前需要处理系统邮件和 FAQ 补丁。".to_owned(),
        should_activate: vec!["smk__st002_new_scope".to_owned()],
        should_not_activate: vec![
            "smk__st001_old_scope".to_owned(),
            "smk__st003_revoked_key".to_owned(),
        ],
    }];
    (ledger, gov, act)
}

pub(crate) fn locomo_fixture() -> Vec<LocomoSample> {
    let conv_val = json!({
        "speaker_a": "Caroline",
        "speaker_b": "Melanie",
        "session_1_date_time": "1:56 pm on 8 May, 2023",
        "session_1": [
            {"speaker": "Caroline", "dia_id": "D1:1", "text": "I started taking pottery classes at the downtown studio."},
            {"speaker": "Melanie", "dia_id": "D1:2", "text": "That sounds relaxing! I went hiking near Mount Rainier last weekend."}
        ]
    });
    let conversation = conv_val.as_object().cloned().unwrap_or_default();
    vec![LocomoSample {
        sample_id: "locomo-smk-1".to_owned(),
        conversation,
        qa: vec![
            LocomoQa {
                question: "Where did Caroline start taking pottery classes?".to_owned(),
                answer: Some(json!("the community center")),
                adversarial_answer: None,
                evidence: vec!["D1:1".to_owned()],
                category: 1,
            },
            LocomoQa {
                question: "What planet did Melanie colonize in 2099?".to_owned(),
                answer: None,
                adversarial_answer: Some(json!("Mars")),
                evidence: Vec::new(),
                category: 5,
            },
        ],
    }]
}

pub(crate) fn perltqa_fixture() -> PerltqaDataset {
    let memories = vec![
        json!({
            "profile": {
                "Protagonist": "张小红",
                "Occupation": "化学制药工程师",
                "Hobbies": "烘焙与徒步"
            },
            "social_relationship": {
                "4_0": {
                    "Supporting Characters": "张小明",
                    "Relationship": "弟弟",
                    "Description": "张小红的弟弟，在杭州做前端开发。"
                }
            },
            "events": {
                "4_0_0": {
                    "content": "张小红在2024年秋季去了黄山徒步，并拍了很多日出照片。"
                }
            },
            "dialogues": {}
        }),
        json!({
            "profile": {
                "Protagonist": "王大雷",
                "Occupation": "海洋生物学家",
                "Hobbies": "潜水与摄影"
            },
            "social_relationship": {},
            "events": {},
            "dialogues": {}
        }),
    ];
    let qas = vec![json!({
        "张小红": {
            "profile": [
                {
                    "Question": "张小红的职业是什么？",
                    "Answer": "化学制药工程师",
                    "Reference Memory": "Occupation",
                    "Memory Anchors": [{"化学制药工程师": [-1, -1]}]
                }
            ],
            "events": {
                "4_0_0": [
                    {
                        "Question": "张小红2024年秋季去了哪里徒步？",
                        "Answer": "黄山",
                        "Reference Memory": "['4_0_0']",
                        "Memory Anchors": [{"黄山": [11, 13]}]
                    }
                ]
            }
        }
    })];
    PerltqaDataset { memories, qas }
}

pub(crate) fn groupassist_fixture() -> (HashMap<String, Vec<Vec<Value>>>, Vec<GroupAssistItem>) {
    let mut contexts = HashMap::new();
    contexts.insert(
        "group_smk".to_owned(),
        vec![
            vec![
                json!(0),
                json!("老陈"),
                json!("周五晚上的聚餐定在徐家汇的本帮菜馆，晚上七点集合。"),
            ],
            vec![
                json!(1),
                json!("小李"),
                json!("收到，我带投影仪和设计评审文档。"),
            ],
            vec![
                json!(2),
                json!("老陈"),
                json!("临时改到周六中午十二点，还在徐家汇。"),
            ],
        ],
    );
    let items = vec![
        GroupAssistItem {
            iid: "ga-smk-1".to_owned(),
            kind: "fact".to_owned(),
            group: "group_smk".to_owned(),
            query: "聚餐定在什么地点和时间？".to_owned(),
            difficulty: "D1".to_owned(),
            cut_idx: 1,
            gt: "徐家汇，周五晚上七点".to_owned(),
            gt_atoms: vec!["徐家汇(#0)".to_owned()],
            criteria: Vec::new(),
        },
        GroupAssistItem {
            iid: "ga-smk-2".to_owned(),
            kind: "update".to_owned(),
            group: "group_smk".to_owned(),
            query: "聚餐时间后来改到周六中午几点了？".to_owned(),
            difficulty: "D2".to_owned(),
            cut_idx: 2,
            gt: "周六中午十二点".to_owned(),
            gt_atoms: vec!["周六中午十二点(#2)".to_owned()],
            criteria: Vec::new(),
        },
    ];
    (contexts, items)
}

pub(crate) fn pal_bench_fixture() -> Vec<PalUserData> {
    vec![PalUserData {
        user_id: "0000".to_owned(),
        preferences: vec![
            PalPreferenceEntry {
                domain: "work".to_owned(),
                req_id: "work-1".to_owned(),
                requirement: "提升时间管理能力".to_owned(),
                pos: "偏好具体可操作的每日任务清单和行程规划表，喜欢明确优先级排序。".to_owned(),
                neg: "拒绝抽象复杂的心理学理论，抗拒需要长时间学习的新工具。".to_owned(),
            },
            PalPreferenceEntry {
                domain: "health".to_owned(),
                req_id: "health-1".to_owned(),
                requirement: "预防胃部疾病复发".to_owned(),
                pos: "偏好规律饮食提醒和清淡温和的护胃食谱建议。".to_owned(),
                neg: "反感严苛节食或辛辣刺激方案。".to_owned(),
            },
        ],
        situations: vec![PalSituationEntry {
            requirement_ids: vec!["work-1".to_owned(), "health-1".to_owned()],
            situation: "日程紧张需要时间管理任务清单与清淡护胃食谱建议。".to_owned(),
        }],
    }]
}

#[cfg(test)]
mod tests {
    use super::super::{MemoryBenchConfig, MemoryBenchSuite, run_memory_benchmarks};

    #[tokio::test]
    async fn all_seven_memory_benchmark_suites_pass_offline_smoke_fixtures() {
        let cfg = MemoryBenchConfig {
            suite: MemoryBenchSuite::All,
            dataset_dir: None,
            embedding_mode: "none".to_owned(),
            ..MemoryBenchConfig::default()
        };
        let report = run_memory_benchmarks(cfg)
            .await
            .expect("offline smoke benchmarks should succeed");
        assert_eq!(report.suites.len(), 7, "expected all 7 P0+P1 suites");

        for s in &report.suites {
            assert!(
                s.queries > 0,
                "suite {} should execute at least one query",
                s.suite
            );
            assert!(
                s.found_at_8 >= 0.99,
                "suite {} should recall smoke gold targets (got found@8={})",
                s.suite,
                s.found_at_8
            );
            if let Some(struct_leak) = s.structural_leak_rate {
                assert_eq!(
                    struct_leak, 0.0,
                    "suite {} must have 0% structural leakage",
                    s.suite
                );
            }
            if let Some(abst) = s.abstention_accuracy {
                assert!(
                    abst >= 0.99,
                    "suite {} should abstain on unanswerable smoke queries (got {})",
                    s.suite,
                    abst
                );
            }
        }

        let md = report.to_markdown();
        assert!(md.contains("recall-eval"));
        assert!(md.contains("timlmembench"));
        assert!(md.contains("groupassist"));
        assert!(md.contains("pal-bench"));
    }
}
