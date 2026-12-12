//! Channel-owned SQLite WAL store binding AstrCode `(session_id, message_id)` anchors
//! to external platform message identities.
//!
//! Stores only foreign keys and channel-domain transport metadata — never duplicates
//! conversation transcript content.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use astrcode_extension_sdk::{
    config::non_empty_trimmed, extension::ExtensionError, time::format_rfc3339,
};
use jiff::Timestamp;
use parking_lot::Mutex as ParkingMutex;
use rusqlite::{Connection, Row, params, params_from_iter};

use crate::{EXTENSION_ID, origin::ChannelOrigin};

const CHANNEL_MESSAGES_DB_FILE: &str = "channel-messages.db";
pub(crate) const MAX_BATCH_GET_IDS: usize = 256;
pub(crate) const MAX_RESOLVE_RESULTS: usize = 64;
const INCREMENTAL_VACUUM_PAGES: usize = 64;

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS channel_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    direction TEXT NOT NULL CHECK (direction IN ('inbound', 'outbound')),
    umo TEXT NOT NULL,
    platform TEXT NOT NULL,
    instance_id TEXT NOT NULL,
    chat_kind TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    platform_message_id TEXT,
    sender_id TEXT,
    reply_to_platform_message_id TEXT,
    chunk_index INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_channel_messages_unique_chunk
    ON channel_messages(session_id, message_id, direction, chunk_index);
CREATE INDEX IF NOT EXISTS idx_channel_messages_session_msg
    ON channel_messages(session_id, message_id);
CREATE INDEX IF NOT EXISTS idx_channel_messages_umo_platform_msg
    ON channel_messages(umo, platform_message_id)
    WHERE platform_message_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_channel_messages_scope_platform_msg
    ON channel_messages(platform, instance_id, chat_kind, chat_id, platform_message_id)
    WHERE platform_message_id IS NOT NULL;
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageDirection {
    Inbound,
    Outbound,
}

impl MessageDirection {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Inbound => "inbound",
            Self::Outbound => "outbound",
        }
    }

    fn parse_stored(raw: &str) -> Result<Self, ExtensionError> {
        match raw {
            "inbound" => Ok(Self::Inbound),
            "outbound" => Ok(Self::Outbound),
            other => Err(ExtensionError::Internal(format!(
                "corrupt channel message direction `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewChannelMessageBinding {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) direction: MessageDirection,
    pub(crate) origin: ChannelOrigin,
    pub(crate) platform_message_id: Option<String>,
    pub(crate) sender_id: Option<String>,
    pub(crate) reply_to_platform_message_id: Option<String>,
    pub(crate) chunk_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChannelMessageBinding {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) direction: MessageDirection,
    pub(crate) umo: String,
    pub(crate) platform: String,
    pub(crate) instance_id: String,
    pub(crate) chat_kind: String,
    pub(crate) chat_id: String,
    pub(crate) platform_message_id: Option<String>,
    pub(crate) sender_id: Option<String>,
    pub(crate) reply_to_platform_message_id: Option<String>,
    pub(crate) chunk_index: u32,
    pub(crate) created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResolveScope {
    Umo(String),
    Parts {
        platform: String,
        instance_id: String,
        chat_kind: String,
        chat_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolveChannelMessageQuery {
    pub(crate) scope: ResolveScope,
    pub(crate) platform_message_id: String,
}

pub(crate) struct ChannelMessageStore {
    // Never hold this lock across `.await`; all async callers dispatch through `spawn_blocking`.
    conn: ParkingMutex<Connection>,
}

impl ChannelMessageStore {
    pub(crate) fn open(data_dir: Option<&Path>) -> Result<Self, ExtensionError> {
        let conn = match data_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir).map_err(|error| {
                    ExtensionError::Internal(format!(
                        "create channel message store dir {}: {error}",
                        dir.display()
                    ))
                })?;
                let db_path = dir.join(CHANNEL_MESSAGES_DB_FILE);
                Connection::open(&db_path).map_err(|error| {
                    ExtensionError::Internal(format!(
                        "open channel message store {}: {error}",
                        db_path.display()
                    ))
                })?
            },
            None => Connection::open_in_memory().map_err(|error| {
                ExtensionError::Internal(format!("open in-memory channel message store: {error}"))
            })?,
        };

        // `auto_vacuum = INCREMENTAL` must execute before any page-allocating pragma or DDL on a
        // fresh SQLite database so the page header locks in incremental vacuum mode.
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|error| {
            ExtensionError::Internal(format!("configure channel message store pragmas: {error}"))
        })?;
        conn.execute_batch(SCHEMA_SQL).map_err(|error| {
            ExtensionError::Internal(format!("initialize channel message store schema: {error}"))
        })?;

        Ok(Self {
            conn: ParkingMutex::new(conn),
        })
    }

    pub(crate) fn record_many(
        &self,
        bindings: &[NewChannelMessageBinding],
    ) -> Result<(), ExtensionError> {
        if bindings.is_empty() {
            return Ok(());
        }
        let created_at = format_rfc3339(Timestamp::now());
        let mut conn = self.conn.lock();
        let tx = conn.transaction().map_err(sqlite_err)?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO channel_messages (
                        session_id,
                        message_id,
                        direction,
                        umo,
                        platform,
                        instance_id,
                        chat_kind,
                        chat_id,
                        platform_message_id,
                        sender_id,
                        reply_to_platform_message_id,
                        chunk_index,
                        created_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                )
                .map_err(sqlite_err)?;
            for binding in bindings {
                let Some(session_id) = non_empty_trimmed(Some(binding.session_id.as_str())) else {
                    return Err(ExtensionError::invalid_input(
                        "session_id must not be empty",
                        None,
                    ));
                };
                let Some(message_id) = non_empty_trimmed(Some(binding.message_id.as_str())) else {
                    return Err(ExtensionError::invalid_input(
                        "message_id must not be empty",
                        None,
                    ));
                };
                let umo = binding.origin.umo();
                let platform_message_id = non_empty_trimmed(binding.platform_message_id.as_deref());
                let sender_id = non_empty_trimmed(binding.sender_id.as_deref());
                let reply_to = non_empty_trimmed(binding.reply_to_platform_message_id.as_deref());
                stmt.execute(params![
                    session_id,
                    message_id,
                    binding.direction.as_str(),
                    umo,
                    binding.origin.platform.as_str(),
                    binding.origin.instance_id.as_str(),
                    binding.origin.chat_kind.as_str(),
                    binding.origin.chat_id.as_str(),
                    platform_message_id,
                    sender_id,
                    reply_to,
                    i64::from(binding.chunk_index),
                    created_at.as_str(),
                ])
                .map_err(sqlite_err)?;
            }
        }
        tx.commit().map_err(sqlite_err)?;
        Ok(())
    }

    pub(crate) fn batch_get(
        &self,
        session_id: &str,
        message_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<ChannelMessageBinding>>, ExtensionError> {
        if message_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        if message_ids.len() > MAX_BATCH_GET_IDS {
            return Err(ExtensionError::invalid_input(
                format!("messageIds exceeds maximum batch size of {MAX_BATCH_GET_IDS}"),
                None,
            ));
        }
        let placeholders = (0..message_ids.len())
            .map(|idx| format!("?{}", idx + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT session_id, message_id, direction, umo, platform, instance_id, chat_kind,
                    chat_id, platform_message_id, sender_id, reply_to_platform_message_id,
                    chunk_index, created_at
             FROM channel_messages
             WHERE session_id = ?1 AND message_id IN ({placeholders})
             ORDER BY message_id ASC, direction ASC, chunk_index ASC, id ASC"
        );

        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&sql).map_err(sqlite_err)?;
        let rows = stmt
            .query_map(
                params_from_iter(
                    std::iter::once(session_id).chain(message_ids.iter().map(String::as_str)),
                ),
                extract_raw_row,
            )
            .map_err(sqlite_err)?;

        let mut grouped: BTreeMap<String, Vec<ChannelMessageBinding>> = BTreeMap::new();
        for row in rows {
            let binding = decode_binding(row.map_err(sqlite_err)?)?;
            grouped
                .entry(binding.message_id.clone())
                .or_default()
                .push(binding);
        }
        Ok(grouped)
    }

    pub(crate) fn resolve(
        &self,
        query: &ResolveChannelMessageQuery,
    ) -> Result<Vec<ChannelMessageBinding>, ExtensionError> {
        let conn = self.conn.lock();
        let mut out = Vec::new();
        match &query.scope {
            ResolveScope::Umo(umo) => {
                let mut stmt = conn
                    .prepare(
                        "SELECT session_id, message_id, direction, umo, platform, instance_id,
                                chat_kind, chat_id, platform_message_id, sender_id,
                                reply_to_platform_message_id, chunk_index, created_at
                         FROM channel_messages
                         WHERE umo = ?1 AND platform_message_id = ?2
                         ORDER BY id DESC
                         LIMIT ?3",
                    )
                    .map_err(sqlite_err)?;
                let rows = stmt
                    .query_map(
                        params![
                            umo.as_str(),
                            query.platform_message_id.as_str(),
                            MAX_RESOLVE_RESULTS as i64
                        ],
                        extract_raw_row,
                    )
                    .map_err(sqlite_err)?;
                for row in rows {
                    out.push(decode_binding(row.map_err(sqlite_err)?)?);
                }
            },
            ResolveScope::Parts {
                platform,
                instance_id,
                chat_kind,
                chat_id,
            } => {
                let mut stmt = conn
                    .prepare(
                        "SELECT session_id, message_id, direction, umo, platform, instance_id,
                                chat_kind, chat_id, platform_message_id, sender_id,
                                reply_to_platform_message_id, chunk_index, created_at
                         FROM channel_messages
                         WHERE platform = ?1
                           AND instance_id = ?2
                           AND chat_kind = ?3
                           AND chat_id = ?4
                           AND platform_message_id = ?5
                         ORDER BY id DESC
                         LIMIT ?6",
                    )
                    .map_err(sqlite_err)?;
                let rows = stmt
                    .query_map(
                        params![
                            platform.as_str(),
                            instance_id.as_str(),
                            chat_kind.as_str(),
                            chat_id.as_str(),
                            query.platform_message_id.as_str(),
                            MAX_RESOLVE_RESULTS as i64
                        ],
                        extract_raw_row,
                    )
                    .map_err(sqlite_err)?;
                for row in rows {
                    out.push(decode_binding(row.map_err(sqlite_err)?)?);
                }
            },
        }
        Ok(out)
    }

    pub(crate) fn delete_session(&self, session_id: &str) -> Result<usize, ExtensionError> {
        let conn = self.conn.lock();
        let deleted = conn
            .execute(
                "DELETE FROM channel_messages WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(sqlite_err)?;
        if deleted > 0
            && let Err(error) = conn.execute_batch(&format!(
                "PRAGMA incremental_vacuum({INCREMENTAL_VACUUM_PAGES});"
            ))
        {
            tracing::debug!(
                extension_id = EXTENSION_ID,
                session_id = %session_id,
                error = %error,
                "channel message store incremental_vacuum failed"
            );
        }
        Ok(deleted)
    }

    pub(crate) async fn record_many_async(
        self: &Arc<Self>,
        bindings: Vec<NewChannelMessageBinding>,
    ) -> Result<(), ExtensionError> {
        if bindings.is_empty() {
            return Ok(());
        }
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.record_many(&bindings))
            .await
            .map_err(join_err)?
    }

    pub(crate) async fn batch_get_async(
        self: &Arc<Self>,
        session_id: String,
        message_ids: Vec<String>,
    ) -> Result<BTreeMap<String, Vec<ChannelMessageBinding>>, ExtensionError> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.batch_get(&session_id, &message_ids))
            .await
            .map_err(join_err)?
    }

    pub(crate) async fn resolve_async(
        self: &Arc<Self>,
        query: ResolveChannelMessageQuery,
    ) -> Result<Vec<ChannelMessageBinding>, ExtensionError> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.resolve(&query))
            .await
            .map_err(join_err)?
    }

    pub(crate) async fn delete_session_async(
        self: &Arc<Self>,
        session_id: String,
    ) -> Result<usize, ExtensionError> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.delete_session(&session_id))
            .await
            .map_err(join_err)?
    }
}

struct RawBindingRow {
    session_id: String,
    message_id: String,
    direction: String,
    umo: String,
    platform: String,
    instance_id: String,
    chat_kind: String,
    chat_id: String,
    platform_message_id: Option<String>,
    sender_id: Option<String>,
    reply_to_platform_message_id: Option<String>,
    chunk_index: i64,
    created_at: String,
}

fn extract_raw_row(row: &Row<'_>) -> rusqlite::Result<RawBindingRow> {
    Ok(RawBindingRow {
        session_id: row.get(0)?,
        message_id: row.get(1)?,
        direction: row.get(2)?,
        umo: row.get(3)?,
        platform: row.get(4)?,
        instance_id: row.get(5)?,
        chat_kind: row.get(6)?,
        chat_id: row.get(7)?,
        platform_message_id: row.get(8)?,
        sender_id: row.get(9)?,
        reply_to_platform_message_id: row.get(10)?,
        chunk_index: row.get(11)?,
        created_at: row.get(12)?,
    })
}

fn decode_binding(raw: RawBindingRow) -> Result<ChannelMessageBinding, ExtensionError> {
    let direction = MessageDirection::parse_stored(&raw.direction)?;
    let chunk_index = u32::try_from(raw.chunk_index).map_err(|_| {
        ExtensionError::Internal(format!(
            "corrupt channel message chunk_index {}",
            raw.chunk_index
        ))
    })?;
    Ok(ChannelMessageBinding {
        session_id: raw.session_id,
        message_id: raw.message_id,
        direction,
        umo: raw.umo,
        platform: raw.platform,
        instance_id: raw.instance_id,
        chat_kind: raw.chat_kind,
        chat_id: raw.chat_id,
        platform_message_id: raw.platform_message_id,
        sender_id: raw.sender_id,
        reply_to_platform_message_id: raw.reply_to_platform_message_id,
        chunk_index,
        created_at: raw.created_at,
    })
}

fn sqlite_err(error: rusqlite::Error) -> ExtensionError {
    ExtensionError::Internal(format!("channel message store sqlite error: {error}"))
}

fn join_err(error: tokio::task::JoinError) -> ExtensionError {
    ExtensionError::Internal(format!(
        "channel message store blocking task failed: {error}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::origin::{ChannelPlatform, ChatKind};

    fn sample_origin() -> ChannelOrigin {
        ChannelOrigin::new(
            ChannelPlatform::Telegram,
            "default",
            ChatKind::Group,
            "-100123",
        )
    }

    #[test]
    fn open_file_backed_db_enables_incremental_auto_vacuum() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChannelMessageStore::open(Some(dir.path())).unwrap();
        let mode: i64 = store
            .conn
            .lock()
            .query_row("PRAGMA auto_vacuum;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, 2, "expected SQLite auto_vacuum = INCREMENTAL (2)");
    }

    #[test]
    fn record_batch_get_resolve_and_delete_session_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = ChannelMessageStore::open(Some(dir.path())).unwrap();
        let origin = sample_origin();

        store
            .record_many(&[
                NewChannelMessageBinding {
                    session_id: "sess-1".into(),
                    message_id: "msg-user-1".into(),
                    direction: MessageDirection::Inbound,
                    origin: origin.clone(),
                    platform_message_id: Some("tg-10".into()),
                    sender_id: Some("user-42".into()),
                    reply_to_platform_message_id: None,
                    chunk_index: 0,
                },
                NewChannelMessageBinding {
                    session_id: "sess-1".into(),
                    message_id: "msg-asst-1".into(),
                    direction: MessageDirection::Outbound,
                    origin: origin.clone(),
                    platform_message_id: Some("tg-11".into()),
                    sender_id: None,
                    reply_to_platform_message_id: Some("tg-10".into()),
                    chunk_index: 0,
                },
                NewChannelMessageBinding {
                    session_id: "sess-1".into(),
                    message_id: "msg-asst-1".into(),
                    direction: MessageDirection::Outbound,
                    origin: origin.clone(),
                    platform_message_id: Some("tg-12".into()),
                    sender_id: None,
                    reply_to_platform_message_id: Some("tg-10".into()),
                    chunk_index: 1,
                },
                NewChannelMessageBinding {
                    session_id: "sess-2".into(),
                    message_id: "msg-other".into(),
                    direction: MessageDirection::Inbound,
                    origin: origin.clone(),
                    platform_message_id: Some("tg-99".into()),
                    sender_id: Some("user-99".into()),
                    reply_to_platform_message_id: None,
                    chunk_index: 0,
                },
            ])
            .unwrap();

        let batch = store
            .batch_get(
                "sess-1",
                &[
                    "msg-user-1".into(),
                    "msg-asst-1".into(),
                    "msg-missing".into(),
                ],
            )
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch["msg-user-1"].len(), 1);
        assert_eq!(
            batch["msg-user-1"][0].platform_message_id.as_deref(),
            Some("tg-10")
        );
        assert_eq!(batch["msg-asst-1"].len(), 2);
        assert_eq!(batch["msg-asst-1"][0].chunk_index, 0);
        assert_eq!(
            batch["msg-asst-1"][0].platform_message_id.as_deref(),
            Some("tg-11")
        );
        assert_eq!(batch["msg-asst-1"][1].chunk_index, 1);
        assert_eq!(
            batch["msg-asst-1"][1].platform_message_id.as_deref(),
            Some("tg-12")
        );

        let by_umo = store
            .resolve(&ResolveChannelMessageQuery {
                scope: ResolveScope::Umo(origin.umo()),
                platform_message_id: "tg-12".into(),
            })
            .unwrap();
        assert_eq!(by_umo.len(), 1);
        assert_eq!(by_umo[0].session_id, "sess-1");
        assert_eq!(by_umo[0].message_id, "msg-asst-1");
        assert_eq!(by_umo[0].chunk_index, 1);

        let by_parts = store
            .resolve(&ResolveChannelMessageQuery {
                scope: ResolveScope::Parts {
                    platform: "telegram".into(),
                    instance_id: "default".into(),
                    chat_kind: "group".into(),
                    chat_id: "-100123".into(),
                },
                platform_message_id: "tg-10".into(),
            })
            .unwrap();
        assert_eq!(by_parts.len(), 1);
        assert_eq!(by_parts[0].message_id, "msg-user-1");

        // Deleting sess-1 clears only sess-1 rows while leaving sess-2 untouched.
        assert_eq!(store.delete_session("sess-1").unwrap(), 3);
        assert!(
            store
                .batch_get("sess-1", &["msg-user-1".into(), "msg-asst-1".into()])
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .batch_get("sess-2", &["msg-other".into()])
                .unwrap()
                .len(),
            1
        );
    }
}
