//! Core domain types for multi-user, reusable Personal & Coding Agent memory.

use std::path::Path;

use astrcode_extension_sdk::types::project_key_from_path;
use serde::{Deserialize, Serialize};

use crate::config::{EXTENSION_ID, ServiceNamespaceRule};

pub(crate) const OWNER_NAMESPACE: &str = "owner";

pub(crate) fn project_namespace(working_dir: &str) -> String {
    let key = project_key_from_path(Path::new(working_dir));
    format!("project:{key}")
}

pub(crate) fn validate_namespace(ns: &str) -> Result<NamespaceKind, String> {
    let trimmed = ns.trim();
    if trimmed.is_empty() || trimmed.len() > 200 {
        return Err("namespace must be 1..=200 characters".to_owned());
    }
    if trimmed
        .chars()
        .any(|c| c == '\0' || c.is_control() || c.is_whitespace() || c == '/' || c == '\\')
        || trimmed.contains("..")
    {
        return Err(format!("invalid characters in namespace '{trimmed}'"));
    }
    if trimmed == OWNER_NAMESPACE {
        return Ok(NamespaceKind::Owner);
    }
    if let Some(rest) = trimmed.strip_prefix("person:")
        && !rest.is_empty()
        && rest != "."
    {
        return Ok(NamespaceKind::Person);
    }
    if let Some(rest) = trimmed.strip_prefix("group:")
        && !rest.is_empty()
        && rest != "."
    {
        return Ok(NamespaceKind::Group);
    }
    if let Some(rest) = trimmed.strip_prefix("project:")
        && !rest.is_empty()
        && rest != "."
        && !rest.contains(':')
    {
        return Ok(NamespaceKind::Project);
    }
    if let Some(rest) = trimmed.strip_prefix("custom:")
        && let Some((ext, name)) = rest.split_once(':')
        && !ext.is_empty()
        && !name.is_empty()
        && ext != "."
        && name != "."
        && !name.ends_with(':')
    {
        return Ok(NamespaceKind::Custom);
    }
    Err(format!(
        "namespace '{trimmed}' must be 'owner' or start with 'person:', 'group:', 'project:', or \
         'custom:<ext>:<name>'"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NamespaceKind {
    Owner,
    Person,
    Group,
    Project,
    Custom,
}

impl NamespaceKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Person => "person",
            Self::Group => "group",
            Self::Project => "project",
            Self::Custom => "custom",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "person" => Some(Self::Person),
            "group" => Some(Self::Group),
            "project" => Some(Self::Project),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    pub(crate) const fn default_trust(self) -> TrustLevel {
        match self {
            Self::Group => TrustLevel::Untrusted,
            Self::Owner | Self::Person | Self::Project | Self::Custom => TrustLevel::Trusted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrustLevel {
    Trusted,
    Untrusted,
}

impl TrustLevel {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::Untrusted => "untrusted",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "trusted" => Some(Self::Trusted),
            "untrusted" => Some(Self::Untrusted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NamespaceInfo {
    pub namespace: String,
    pub kind: NamespaceKind,
    pub owner_extension: String,
    pub display_name: String,
    pub trust_level: TrustLevel,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessOp {
    Read,
    Write,
}

/// Evaluates whether `caller_extension` is permitted to read or write `namespace`.
pub(crate) fn check_namespace_access(
    caller_extension: &str,
    namespace: &str,
    op: AccessOp,
    policy: &[ServiceNamespaceRule],
) -> bool {
    if caller_extension == EXTENSION_ID {
        return true;
    }
    let own_custom_prefix = format!("custom:{caller_extension}:");
    if namespace.starts_with(&own_custom_prefix) {
        return true;
    }
    policy.iter().any(|rule| {
        rule.matches(caller_extension, namespace)
            && match op {
                AccessOp::Read => rule.allow_read,
                AccessOp::Write => rule.allow_write,
            }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryKind {
    Semantic,
    Episodic,
    Reflective,
}

impl MemoryKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Semantic => "semantic",
            Self::Episodic => "episodic",
            Self::Reflective => "reflective",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "semantic" => Some(Self::Semantic),
            "episodic" => Some(Self::Episodic),
            "reflective" => Some(Self::Reflective),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryDomain {
    Health,
    Constraint,
    Identity,
    Preference,
    Relationship,
    ProjectCtx,
    Decision,
    General,
}

impl MemoryDomain {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Constraint => "constraint",
            Self::Identity => "identity",
            Self::Preference => "preference",
            Self::Relationship => "relationship",
            Self::ProjectCtx => "project_ctx",
            Self::Decision => "decision",
            Self::General => "general",
        }
    }

    pub(crate) fn parse_or_legacy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "health" | "allergy" | "medical" => Self::Health,
            "constraint" | "rule" | "taboo" | "boundary" => Self::Constraint,
            "identity" | "bio" => Self::Identity,
            "preference" | "user_pref" | "pref" => Self::Preference,
            "relationship" | "person" | "social" => Self::Relationship,
            "project_ctx" | "project" => Self::ProjectCtx,
            "decision" | "arch" => Self::Decision,
            _ => Self::General,
        }
    }

    pub(crate) fn parse_stored(s: &str) -> Option<Self> {
        match s {
            "health" => Some(Self::Health),
            "constraint" => Some(Self::Constraint),
            "identity" => Some(Self::Identity),
            "preference" => Some(Self::Preference),
            "relationship" => Some(Self::Relationship),
            "project_ctx" => Some(Self::ProjectCtx),
            "decision" => Some(Self::Decision),
            "general" => Some(Self::General),
            _ => None,
        }
    }

    /// Safety domains are never clustered with ordinary preferences and never decay.
    pub(crate) const fn is_safety_domain(self) -> bool {
        matches!(self, Self::Health | Self::Constraint)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemorySource {
    Manual,
    ExplicitChat,
    Consolidated,
    Service,
}

impl MemorySource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::ExplicitChat => "explicit_chat",
            Self::Consolidated => "consolidated",
            Self::Service => "service",
        }
    }

    pub(crate) fn parse_stored(s: &str) -> Option<Self> {
        match s {
            "manual" => Some(Self::Manual),
            "explicit_chat" => Some(Self::ExplicitChat),
            "consolidated" => Some(Self::Consolidated),
            "service" => Some(Self::Service),
            _ => None,
        }
    }

    pub(crate) const fn weight(self) -> f32 {
        match self {
            Self::Manual => 1.35,
            Self::ExplicitChat => 1.2,
            Self::Service => 1.1,
            Self::Consolidated => 0.9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoryStatus {
    Pending,
    Usable,
    Paused,
    Rejected,
    Archived,
    Deleted,
}

impl MemoryStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Usable => "usable",
            Self::Paused => "paused",
            Self::Rejected => "rejected",
            Self::Archived => "archived",
            Self::Deleted => "deleted",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "usable" => Some(Self::Usable),
            "paused" => Some(Self::Paused),
            "rejected" => Some(Self::Rejected),
            "archived" => Some(Self::Archived),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EvidenceRef {
    pub session_id: String,
    pub seq_from: u64,
    pub seq_to: u64,
    pub date: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RawRef {
    pub session_id: String,
    pub seq_from: u64,
    pub seq_to: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoryRecord {
    pub id: String,
    pub namespace: String,
    pub kind: MemoryKind,
    pub domain: MemoryDomain,
    pub subject_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_key: Option<String>,
    pub content: String,
    pub importance: u8,
    pub confidence: f32,
    pub source: MemorySource,
    pub status: MemoryStatus,
    pub evidence_count: u32,
    #[serde(default)]
    pub evidence_refs: Vec<EvidenceRef>,
    #[serde(default)]
    pub rejected_fingerprints: Vec<String>,
    pub valid_from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    pub recorded_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accessed_at: Option<String>,
    pub access_count: u32,
    pub half_life_days: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_ref: Option<RawRef>,
    #[serde(default)]
    pub entities: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeType {
    Person,
    Pet,
    Place,
    Preference,
    Project,
    CodeSymbol,
    Entity,
}

impl NodeType {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Pet => "pet",
            Self::Place => "place",
            Self::Preference => "preference",
            Self::Project => "project",
            Self::CodeSymbol => "code_symbol",
            Self::Entity => "entity",
        }
    }

    pub(crate) fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "person" | "user" => Self::Person,
            "pet" => Self::Pet,
            "place" | "location" => Self::Place,
            "preference" => Self::Preference,
            "project" => Self::Project,
            "code_symbol" | "code" | "file" => Self::CodeSymbol,
            _ => Self::Entity,
        }
    }

    /// Specificity rank so generic `Entity` upgrades smoothly when a more specific type arrives.
    pub(crate) const fn specificity(self) -> u8 {
        match self {
            Self::Entity => 0,
            Self::Preference => 1,
            Self::Place | Self::Project | Self::CodeSymbol => 2,
            Self::Pet | Self::Person => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EdgeKind {
    Explicit,
    Anchor,
    CoOccurs,
}

impl EdgeKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Anchor => "anchor",
            Self::CoOccurs => "co_occurs",
        }
    }

    pub(crate) const fn weight_coeff(self) -> f32 {
        match self {
            Self::Explicit => 1.0,
            Self::Anchor => 0.85,
            Self::CoOccurs => 0.35,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TripleInput {
    pub source: String,
    pub relation: String,
    pub target: String,
    #[serde(default)]
    pub source_type: Option<String>,
    #[serde(default)]
    pub target_type: Option<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
}

const fn default_confidence() -> f32 {
    1.0
}

#[derive(Debug, Clone)]
pub(crate) struct GraphNode {
    pub id: String,
    pub norm_name: String,
    pub subject_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct GraphEdge {
    pub source_node_id: String,
    pub target_node_id: String,
    pub weight: f32,
    pub confidence: f32,
    pub source_memory_id: String,
    pub invalid_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SoulDoc {
    pub namespace: String,
    pub revision: u64,
    pub content: String,
    pub updated_by: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProfileSnapshot {
    pub id: String,
    pub namespace: String,
    pub version: u64,
    pub fingerprint: String,
    pub structured_json: String,
    pub rendered_prompt: String,
    pub reason: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemoStatus {
    Open,
    Done,
    Snoozed,
    Archived,
}

impl MemoStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Snoozed => "snoozed",
            Self::Archived => "archived",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "done" => Some(Self::Done),
            "snoozed" => Some(Self::Snoozed),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoItem {
    pub id: String,
    pub namespace: String,
    pub title: String,
    pub detail: String,
    pub status: MemoStatus,
    pub priority: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_ref: Option<RawRef>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionBinding {
    pub session_id: String,
    pub namespace: String,
    pub overlay_scopes: Vec<String>,
    pub chat_kind: String,
    pub primary_subject: String,
    pub bound_by: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeletionBatch {
    pub batch_id: String,
    pub namespace: String,
    pub memory_ids: Vec<String>,
    pub summary: String,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub(crate) struct UpsertMemoryInput {
    pub namespace: String,
    pub kind: MemoryKind,
    pub domain: MemoryDomain,
    pub subject_id: String,
    pub actor_id: Option<String>,
    pub memory_key: Option<String>,
    pub content: String,
    pub importance: u8,
    pub confidence: f32,
    pub source: MemorySource,
    /// When true, inferred soft preferences enter `pending` and promote at `evidence_count >= 2`.
    pub soft_inferred: bool,
    pub occurred_at: Option<String>,
    pub raw_ref: Option<RawRef>,
    pub replaces: Option<String>,
    pub entities: Vec<String>,
    pub triples: Vec<TripleInput>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpsertMemoryOutcome {
    pub id: String,
    pub action: String,
    pub status: MemoryStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecallMode {
    Auto,
    Explicit,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecallSignalBreakdown {
    pub bm25: f32,
    pub cjk2: f32,
    pub vector: f32,
    pub graph: f32,
    pub temporal_boost: f32,
    pub idf_coverage: f32,
    pub vector_margin: f32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecallCandidateDebug {
    pub id: String,
    pub namespace: String,
    pub kind: MemoryKind,
    pub domain: MemoryDomain,
    pub content_preview: String,
    pub final_score: f32,
    pub signals: RecallSignalBreakdown,
    pub admitted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejected_gate: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecallItem {
    pub id: String,
    pub namespace: String,
    pub trust_level: TrustLevel,
    pub kind: MemoryKind,
    pub domain: MemoryDomain,
    pub subject_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_key: Option<String>,
    pub content: String,
    pub score: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_ref: Option<RawRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signals: Option<RecallSignalBreakdown>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecallOutput {
    pub mode: RecallMode,
    pub items: Vec<RecallItem>,
    pub background_similarity: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<RecallCandidateDebug>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_service_access_policy;

    #[test]
    fn namespace_validation_and_access_control_enforces_isolation() {
        assert_eq!(validate_namespace("owner").unwrap(), NamespaceKind::Owner);
        assert_eq!(
            validate_namespace("group:qq_12345").unwrap(),
            NamespaceKind::Group
        );
        assert_eq!(
            validate_namespace("custom:my.plugin:room1").unwrap(),
            NamespaceKind::Custom
        );
        assert!(validate_namespace("bad/path").is_err());
        assert!(validate_namespace("custom:onlyone").is_err());

        let policy = default_service_access_policy();
        assert!(check_namespace_access(
            "my.plugin",
            "custom:my.plugin:notes",
            AccessOp::Write,
            &policy
        ));
        assert!(!check_namespace_access(
            "my.plugin",
            "owner",
            AccessOp::Read,
            &policy
        ));
        assert!(!check_namespace_access(
            "my.plugin",
            "custom:other.plugin:notes",
            AccessOp::Read,
            &policy
        ));
        assert!(check_namespace_access(
            "astrcode-channels",
            "group:qq:direct:1",
            AccessOp::Write,
            &policy
        ));
        assert!(!check_namespace_access(
            "astrcode-channels",
            "owner",
            AccessOp::Read,
            &policy
        ));
    }

    #[test]
    fn validate_namespace_rejects_traversal_separators_and_nul() {
        for bad in [
            "group:..",
            "group:.",
            "group:a:..:b",
            "group:foo/bar",
            "group:foo\\bar",
            "group:foo\0bar",
            "group:has space",
            "project:..",
            "project:.",
            "project:C:repo",
            "custom:..:room",
            "custom:ext:..",
            "custom:ext:.",
            "custom:ext:a/b",
        ] {
            assert!(
                validate_namespace(bad).is_err(),
                "expected validate_namespace to reject '{bad}'"
            );
        }
        assert_eq!(
            validate_namespace("group:qq_12345").unwrap(),
            NamespaceKind::Group
        );
        assert_eq!(
            validate_namespace("project:abcdef0123456789").unwrap(),
            NamespaceKind::Project
        );
    }
}
