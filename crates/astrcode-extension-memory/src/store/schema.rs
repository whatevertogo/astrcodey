//! SQLite schema, version checks, and forward-only migrations for Memory v2 (§5.1, §5.2).

use astrcode_extension_sdk::tokenizer::TOKENIZER_VERSION;
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const CURRENT_SCHEMA_VERSION: i32 = 4;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SchemaError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "memory database schema version {found} is newer than supported version {max_supported}; \
         refusing to open to prevent data corruption"
    )]
    UnsupportedNewerVersion { found: i32, max_supported: i32 },
}

pub(crate) fn configure_connection(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000_i64)?;
    Ok(())
}

/// Applies forward-only migrations and reports whether FTS needs a background rebuild due to a
/// tokenizer version mismatch.
pub(crate) fn initialize_and_migrate(
    conn: &mut Connection,
    is_global: bool,
) -> Result<bool, SchemaError> {
    configure_connection(conn)?;

    let mut version: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(SchemaError::UnsupportedNewerVersion {
            found: version,
            max_supported: CURRENT_SCHEMA_VERSION,
        });
    }

    if version < 1 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V1_COMMON)?;
        if is_global {
            tx.execute_batch(SCHEMA_V1_GLOBAL)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('tokenizer_version', ?1)",
            params![TOKENIZER_VERSION],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('created_by_version', ?1)",
            params![env!("CARGO_PKG_VERSION")],
        )?;
        tx.pragma_update(None, "user_version", 1_i32)?;
        tx.commit()?;
        version = 1;
    }

    if version < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V2_MIGRATION)?;
        tx.pragma_update(None, "user_version", 2_i32)?;
        tx.commit()?;
        version = 2;
    }

    if version < 3 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V3_MIGRATION)?;
        tx.pragma_update(None, "user_version", 3_i32)?;
        tx.commit()?;
        version = 3;
    }

    if version < 4 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V4_MIGRATION)?;
        tx.pragma_update(None, "user_version", 4_i32)?;
        tx.commit()?;
    }

    let stored_tok: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'tokenizer_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let needs_fts_rebuild = stored_tok.as_deref() != Some(TOKENIZER_VERSION);
    Ok(needs_fts_rebuild)
}

const SCHEMA_V1_COMMON: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS records (
  id            TEXT PRIMARY KEY,
  scope_kind    TEXT NOT NULL,
  scope_id      TEXT NOT NULL,
  kind          TEXT NOT NULL,
  topic         TEXT,
  content       TEXT NOT NULL,
  origin        TEXT NOT NULL,
  status        TEXT NOT NULL,
  sensitive     INTEGER NOT NULL DEFAULT 0,
  superseded_by TEXT REFERENCES records(id) ON DELETE SET NULL,
  occurred_at   TEXT,
  valid_from    TEXT NOT NULL,
  valid_until   TEXT,
  revision      INTEGER NOT NULL DEFAULT 1,
  created_at    TEXT NOT NULL,
  updated_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS records_scope ON records(scope_kind, scope_id, status);
CREATE INDEX IF NOT EXISTS records_superseded_by ON records(superseded_by) WHERE superseded_by IS NOT NULL;

CREATE TABLE IF NOT EXISTS scope_state (
  scope_kind TEXT NOT NULL,
  scope_id   TEXT NOT NULL,
  write_seq  INTEGER NOT NULL,
  PRIMARY KEY (scope_kind, scope_id)
);

CREATE TABLE IF NOT EXISTS record_evidence (
  record_id  TEXT NOT NULL REFERENCES records(id) ON DELETE CASCADE,
  session_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  role       TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS record_evidence_record ON record_evidence(record_id);

CREATE TABLE IF NOT EXISTS record_usage (
  record_id    TEXT PRIMARY KEY REFERENCES records(id) ON DELETE CASCADE,
  last_used_at TEXT NOT NULL,
  use_count    INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS records_fts USING fts5(
  terms,
  content = '', contentless_delete = 1,
  tokenize = 'unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE IF NOT EXISTS records_fts_vocab USING fts5vocab(records_fts, 'row');
CREATE TABLE IF NOT EXISTS records_fts_map (
  fts_rowid INTEGER PRIMARY KEY,
  record_id TEXT UNIQUE NOT NULL REFERENCES records(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS record_vectors (
  record_id TEXT NOT NULL REFERENCES records(id) ON DELETE CASCADE,
  model_id  TEXT NOT NULL,
  dim       INTEGER NOT NULL,
  scale     REAL NOT NULL,
  vec       BLOB NOT NULL,
  PRIMARY KEY (record_id, model_id)
);

CREATE TABLE IF NOT EXISTS profiles (
  scope_kind TEXT NOT NULL,
  scope_id   TEXT NOT NULL,
  generated  TEXT NOT NULL,
  manual     TEXT NOT NULL DEFAULT '',
  revision   INTEGER NOT NULL,
  renderer   TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (scope_kind, scope_id)
);

CREATE TABLE IF NOT EXISTS extraction_cursors (
  session_id     TEXT PRIMARY KEY,
  last_event_seq INTEGER NOT NULL,
  updated_at     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_digests (
  session_id TEXT PRIMARY KEY,
  scope_kind TEXT NOT NULL,
  scope_id   TEXT NOT NULL,
  title      TEXT NOT NULL,
  summary    TEXT NOT NULL,
  ended_at   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS session_digests_scope ON session_digests(scope_kind, scope_id, ended_at DESC);

CREATE TABLE IF NOT EXISTS audit_log (
  seq               INTEGER PRIMARY KEY,
  at                TEXT NOT NULL,
  actor             TEXT NOT NULL,
  op                TEXT NOT NULL,
  record_id         TEXT,
  before            TEXT,
  after             TEXT,
  extractor_version TEXT,
  reason            TEXT
);
CREATE INDEX IF NOT EXISTS audit_log_record ON audit_log(record_id);
"#;

const SCHEMA_V1_GLOBAL: &str = r#"
CREATE TABLE IF NOT EXISTS session_bindings (
  session_id      TEXT PRIMARY KEY,
  root_session_id TEXT NOT NULL,
  owner_kind      TEXT NOT NULL,
  surface         TEXT,
  counterpart     TEXT,
  project_key     TEXT,
  updated_at      TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS suppressed_ranges (
  session_id TEXT NOT NULL,
  seq_from   INTEGER NOT NULL,
  seq_to     INTEGER NOT NULL,
  reason     TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS suppressed_ranges_session ON suppressed_ranges(session_id);

CREATE TABLE IF NOT EXISTS extraction_runs (
  id                INTEGER PRIMARY KEY,
  at                TEXT NOT NULL,
  trigger           TEXT NOT NULL,
  session_id        TEXT,
  input_tokens      INTEGER,
  cached_tokens     INTEGER,
  output_tokens     INTEGER,
  ops_applied       INTEGER NOT NULL DEFAULT 0,
  ops_dropped       INTEGER NOT NULL DEFAULT 0,
  extractor_version TEXT NOT NULL,
  error             TEXT
);
CREATE INDEX IF NOT EXISTS extraction_runs_at ON extraction_runs(at DESC);
"#;

const SCHEMA_V2_MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS record_code_refs (
  record_id    TEXT NOT NULL REFERENCES records(id) ON DELETE CASCADE,
  path         TEXT NOT NULL,
  symbol       TEXT,
  snippet_hash TEXT
);
CREATE INDEX IF NOT EXISTS record_code_refs_record ON record_code_refs(record_id);

CREATE TABLE IF NOT EXISTS pending_promotions (
  id                     TEXT PRIMARY KEY,
  target                 TEXT NOT NULL,
  scope_kind             TEXT NOT NULL,
  scope_id               TEXT NOT NULL,
  topic                  TEXT,
  suggested_text         TEXT NOT NULL,
  source_record_ids_json TEXT NOT NULL,
  status                 TEXT NOT NULL,
  created_at             TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS pending_promotions_status ON pending_promotions(status, created_at DESC);
"#;

const SCHEMA_V3_MIGRATION: &str = r#"
-- Add optional `event_seq` to `record_evidence` so `forget` can deterministically scrub
-- episodes overlapping a forgotten record's `(session_id, seq_from..=seq_to)` range.
ALTER TABLE record_evidence ADD COLUMN event_seq INTEGER;

-- Multi-segment narrative timeline (replaces single-row `session_digests` overwrite).
-- Uses `(scope_kind, scope_id, ended_at, id)` composite index for ±1 neighbor queries
-- rather than physical `prev_id/next_id` FKs that fracture on `forget`.
CREATE TABLE IF NOT EXISTS episodes (
  id         TEXT PRIMARY KEY,
  scope_kind TEXT NOT NULL,
  scope_id   TEXT NOT NULL,
  session_id TEXT NOT NULL,
  trigger    TEXT NOT NULL,
  seq_from   INTEGER NOT NULL DEFAULT 0,
  seq_to     INTEGER NOT NULL DEFAULT 0,
  started_at TEXT NOT NULL,
  ended_at   TEXT NOT NULL,
  title      TEXT NOT NULL,
  summary    TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS episodes_timeline ON episodes(scope_kind, scope_id, ended_at, id);
CREATE INDEX IF NOT EXISTS episodes_session  ON episodes(session_id, ended_at, id);

CREATE TABLE IF NOT EXISTS episode_records (
  episode_id TEXT NOT NULL REFERENCES episodes(id) ON DELETE CASCADE,
  record_id  TEXT NOT NULL REFERENCES records(id)  ON DELETE CASCADE,
  PRIMARY KEY (episode_id, record_id)
);
CREATE INDEX IF NOT EXISTS episode_records_record ON episode_records(record_id);

-- Migrate existing v1/v2 `session_digests` rows once into `episodes`.
INSERT OR IGNORE INTO episodes(
  id, scope_kind, scope_id, session_id, trigger, seq_from, seq_to,
  started_at, ended_at, title, summary, created_at
)
SELECT
  'legacy-digest-' || session_id,
  scope_kind, scope_id, session_id, 'legacy_digest', 0, 0,
  ended_at, ended_at, title, summary, ended_at
FROM session_digests;
"#;

const SCHEMA_V4_MIGRATION: &str = r#"
-- Replace legacy two-column `(bi, uni)` FTS5 index with single-column `terms` for `jieba-rs`.
-- Clearing `records_fts_map` + mismatched `meta.tokenizer_version` triggers automatic rebuild.
DROP TABLE IF EXISTS records_fts_vocab;
DROP TABLE IF EXISTS records_fts;
DELETE FROM records_fts_map;

CREATE VIRTUAL TABLE records_fts USING fts5(
  terms,
  content = '', contentless_delete = 1,
  tokenize = 'unicode61 remove_diacritics 2'
);
CREATE VIRTUAL TABLE records_fts_vocab USING fts5vocab(records_fts, 'row');
"#;
