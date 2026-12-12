//! Core domain model for Memory v2.
//!
//! Internal domain types live here without wire-facing `camelCase` serde attributes;
//! HTTP and `memory.*@2` wire DTOs live in `surface/`.

use astrcode_extension_sdk::time::format_rfc3339;
use jiff::Timestamp;
use uuid::Uuid;

/// Ordered so canonical multi-scope locking is always `Owner < Project < Person < Group`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ScopeKind {
    Owner,
    Project,
    Person,
    Group,
}

impl ScopeKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Project => "project",
            Self::Person => "person",
            Self::Group => "group",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "owner" => Some(Self::Owner),
            "project" => Some(Self::Project),
            "person" => Some(Self::Person),
            "group" => Some(Self::Group),
            _ => None,
        }
    }

    pub(crate) const fn is_trusted(self) -> bool {
        matches!(self, Self::Owner | Self::Project)
    }

    pub(crate) const fn lives_in_project_db(self) -> bool {
        matches!(self, Self::Project)
    }
}

/// Structured scope identity `(scope_kind, scope_id)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Scope {
    pub kind: ScopeKind,
    pub id: String,
}

impl Scope {
    pub(crate) fn owner() -> Self {
        Self {
            kind: ScopeKind::Owner,
            id: String::new(),
        }
    }

    pub(crate) fn project(project_key: impl Into<String>) -> Self {
        Self {
            kind: ScopeKind::Project,
            id: project_key.into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn person(platform: &str, user_id: &str) -> Result<Self, String> {
        Ok(Self {
            kind: ScopeKind::Person,
            id: encode_entity_scope_id(platform, user_id)?,
        })
    }

    #[cfg(test)]
    pub(crate) fn group(platform: &str, group_id: &str) -> Result<Self, String> {
        Ok(Self {
            kind: ScopeKind::Group,
            id: encode_entity_scope_id(platform, group_id)?,
        })
    }

    pub(crate) fn from_parts(kind: ScopeKind, id: impl Into<String>) -> Result<Self, String> {
        let id = id.into();
        match kind {
            ScopeKind::Owner => {
                if !id.is_empty() {
                    return Err("owner scope_id must be empty".into());
                }
                Ok(Self::owner())
            },
            ScopeKind::Project => {
                let trimmed = id.trim();
                if trimmed.is_empty()
                    || trimmed.contains('/')
                    || trimmed.contains('\\')
                    || trimmed == "."
                    || trimmed == ".."
                {
                    return Err(format!("invalid project scope_id `{id}`"));
                }
                Ok(Self::project(trimmed))
            },
            ScopeKind::Person | ScopeKind::Group => {
                if id.trim().is_empty() {
                    return Err(format!("{} scope_id must not be empty", kind.as_str()));
                }
                Ok(Self { kind, id })
            },
        }
    }

    pub(crate) fn display_label(&self) -> String {
        match self.kind {
            ScopeKind::Owner => "owner".to_owned(),
            _ => format!("{}:{}", self.kind.as_str(), self.id),
        }
    }

    /// Parses a wire boundary string such as `"owner"`, `"project:<key>"`, `"person:<id>"`, `"group:<id>"`.
    pub(crate) fn parse_wire(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed == "owner" {
            return Ok(Self::owner());
        }
        let Some((kind_str, id)) = trimmed.split_once(':') else {
            return Err(format!("invalid scope `{raw}`"));
        };
        let kind =
            ScopeKind::parse(kind_str).ok_or_else(|| format!("unknown scope kind `{kind_str}`"))?;
        Self::from_parts(kind, id)
    }
}

/// Canonical `{platform, id}` encoding where `platform` is validated colon-free so `id` may
/// safely contain arbitrary colons without ambiguity.
#[cfg(test)]
pub(crate) fn encode_entity_scope_id(platform: &str, entity_id: &str) -> Result<String, String> {
    let platform = platform.trim();
    let entity_id = entity_id.trim();
    if platform.is_empty()
        || !platform
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("invalid platform identifier `{platform}`"));
    }
    if entity_id.is_empty() {
        return Err("entity id must not be empty".into());
    }
    Ok(format!("{platform}:{entity_id}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordKind {
    Fact,
    Preference,
    Feedback,
    Decision,
    Reference,
    Event,
}

impl RecordKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Feedback => "feedback",
            Self::Decision => "decision",
            Self::Reference => "reference",
            Self::Event => "event",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "fact" => Some(Self::Fact),
            "preference" => Some(Self::Preference),
            "feedback" => Some(Self::Feedback),
            "decision" => Some(Self::Decision),
            "reference" => Some(Self::Reference),
            "event" => Some(Self::Event),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordOrigin {
    Explicit,
    Inferred,
    Manual,
}

impl RecordOrigin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Inferred => "inferred",
            Self::Manual => "manual",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "explicit" => Some(Self::Explicit),
            "inferred" => Some(Self::Inferred),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum RecordStatus {
    Active,
    Pending,
    Stale,
    Superseded,
    Archived,
}

impl RecordStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Pending => "pending",
            Self::Stale => "stale",
            Self::Superseded => "superseded",
            Self::Archived => "archived",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "active" => Some(Self::Active),
            "pending" => Some(Self::Pending),
            "stale" => Some(Self::Stale),
            "superseded" => Some(Self::Superseded),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum EvidenceRole {
    User,
    Assistant,
}

impl EvidenceRole {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EvidenceRef {
    pub session_id: String,
    pub message_id: String,
    pub role: EvidenceRole,
    pub event_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CodeRef {
    pub path: String,
    pub symbol: Option<String>,
    pub snippet_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemoryRecord {
    pub id: String,
    pub scope: Scope,
    pub kind: RecordKind,
    pub topic: Option<String>,
    pub content: String,
    pub origin: RecordOrigin,
    pub status: RecordStatus,
    pub sensitive: bool,
    pub superseded_by: Option<String>,
    pub occurred_at: Option<String>,
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub evidence: Vec<EvidenceRef>,
    pub code_refs: Vec<CodeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProfileDoc {
    pub scope: Scope,
    pub generated: String,
    pub manual: String,
    pub revision: i64,
    pub renderer: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnerKind {
    User,
    Extension(String),
}

impl OwnerKind {
    pub(crate) fn to_stored(&self) -> String {
        match self {
            Self::User => "user".to_owned(),
            Self::Extension(ext) => format!("extension:{ext}"),
        }
    }

    pub(crate) fn from_stored(raw: &str) -> Option<Self> {
        if raw == "user" {
            Some(Self::User)
        } else {
            raw.strip_prefix("extension:")
                .filter(|s| !s.is_empty())
                .map(|s| Self::Extension(s.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SurfaceKind {
    Direct,
    Group,
}

impl SurfaceKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Group => "group",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "direct" => Some(Self::Direct),
            "group" => Some(Self::Group),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionBinding {
    pub session_id: String,
    pub root_session_id: String,
    pub owner_kind: OwnerKind,
    pub surface: Option<SurfaceKind>,
    pub counterpart: Option<String>,
    pub project_key: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuditOp {
    Add,
    Update,
    Supersede,
    Archive,
    Restore,
    Forget,
    ProfileRebuild,
    MarkStale,
    Confirm,
}

impl AuditOp {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update => "update",
            Self::Supersede => "supersede",
            Self::Archive => "archive",
            Self::Restore => "restore",
            Self::Forget => "forget",
            Self::ProfileRebuild => "profile_rebuild",
            Self::MarkStale => "mark_stale",
            Self::Confirm => "confirm",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "add" => Some(Self::Add),
            "update" => Some(Self::Update),
            "supersede" => Some(Self::Supersede),
            "archive" => Some(Self::Archive),
            "restore" => Some(Self::Restore),
            "forget" => Some(Self::Forget),
            "profile_rebuild" => Some(Self::ProfileRebuild),
            "mark_stale" => Some(Self::MarkStale),
            "confirm" => Some(Self::Confirm),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuditEntry {
    pub seq: i64,
    pub at: String,
    pub actor: String,
    pub op: AuditOp,
    pub record_id: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub extractor_version: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExtractionRun {
    pub id: i64,
    pub at: String,
    pub trigger: String,
    pub session_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub cached_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub ops_applied: i64,
    pub ops_dropped: i64,
    pub extractor_version: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordUsage {
    pub record_id: String,
    pub last_used_at: String,
    pub use_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionDigest {
    pub session_id: String,
    pub scope: Scope,
    pub title: String,
    pub summary: String,
    pub ended_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Episode {
    pub id: String,
    pub scope: Scope,
    pub session_id: String,
    pub trigger: String,
    pub seq_from: u64,
    pub seq_to: u64,
    pub started_at: String,
    pub ended_at: String,
    pub title: String,
    pub summary: String,
    pub created_at: String,
    pub record_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromotionTarget {
    Owner,
    AgentsMd,
}

impl PromotionTarget {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::AgentsMd => "agents_md",
        }
    }

    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "owner" => Some(Self::Owner),
            "agents_md" => Some(Self::AgentsMd),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingPromotion {
    pub id: String,
    pub target: PromotionTarget,
    pub source_scope: Scope,
    pub topic: Option<String>,
    pub suggested_text: String,
    pub source_record_ids: Vec<String>,
    pub status: String, // pending | accepted | dismissed
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TimeRange {
    pub from: Option<String>,
    pub to: Option<String>,
}

impl TimeRange {
    pub(crate) fn is_empty(&self) -> bool {
        self.from.is_none() && self.to.is_none()
    }

    /// Checks whether a record matches the requested time window.
    /// - Events check point-in-time `occurred_at` (falling back to `valid_from`).
    /// - Facts/preferences/decisions check interval overlap `[valid_from, valid_until]` with `[from, to]`.
    pub(crate) fn matches_record(&self, record: &MemoryRecord) -> bool {
        if self.is_empty() {
            return true;
        }
        if record.kind == RecordKind::Event {
            let point = record.occurred_at.as_deref().unwrap_or(&record.valid_from);
            if let Some(from) = &self.from
                && point < from.as_str()
            {
                return false;
            }
            if let Some(to) = &self.to
                && point > to.as_str()
            {
                return false;
            }
            return true;
        }
        if let Some(to) = &self.to
            && record.valid_from.as_str() > to.as_str()
        {
            return false;
        }
        if let Some(from) = &self.from
            && let Some(until) = &record.valid_until
            && until.as_str() < from.as_str()
        {
            return false;
        }
        true
    }
}

pub(crate) fn new_record_id() -> String {
    Uuid::now_v7().to_string()
}

pub(crate) fn now_rfc3339() -> String {
    format_rfc3339(Timestamp::now())
}

pub(crate) fn is_expired(valid_until: Option<&str>, now_rfc3339: &str) -> bool {
    valid_until.is_some_and(|until| !until.is_empty() && until < now_rfc3339)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_encoding_allows_colons_inside_platform_user_ids() {
        let s = Scope::person("qq_official", "guild:123:user:456").unwrap();
        assert_eq!(s.kind, ScopeKind::Person);
        assert_eq!(s.id, "qq_official:guild:123:user:456");
        let wire = s.display_label();
        let parsed = Scope::parse_wire(&wire).unwrap();
        assert_eq!(parsed, s);
    }

    #[test]
    fn canonical_scope_ordering_places_owner_before_project() {
        assert!(Scope::owner() < Scope::project("repo-a"));
        assert!(Scope::project("repo-a") < Scope::person("tg", "1").unwrap());
        assert!(Scope::person("tg", "1").unwrap() < Scope::group("tg", "2").unwrap());
    }

    #[test]
    fn time_range_handles_point_events_and_validity_intervals() {
        let fact = MemoryRecord {
            id: new_record_id(),
            scope: Scope::owner(),
            kind: RecordKind::Preference,
            topic: Some("pkg".into()),
            content: "use yarn".into(),
            origin: RecordOrigin::Explicit,
            status: RecordStatus::Superseded,
            sensitive: false,
            superseded_by: None,
            occurred_at: None,
            valid_from: "2025-01-01T00:00:00Z".into(),
            valid_until: Some("2026-06-01T00:00:00Z".into()),
            revision: 1,
            created_at: "2025-01-01T00:00:00Z".into(),
            updated_at: "2026-06-01T00:00:00Z".into(),
            evidence: Vec::new(),
            code_refs: Vec::new(),
        };
        let last_year = TimeRange {
            from: Some("2025-06-01T00:00:00Z".into()),
            to: Some("2025-12-31T23:59:59Z".into()),
        };
        assert!(last_year.matches_record(&fact));

        let late_2026 = TimeRange {
            from: Some("2026-07-01T00:00:00Z".into()),
            to: None,
        };
        assert!(!late_2026.matches_record(&fact));
    }
}
