//! InMemoryEventStore — 纯内存事件存储和投影，仅用于测试。
//!
//! 通过 crate feature `testing` 暴露给跨 crate 集成测试；本 crate 内单元测试也可启用该 feature。
//! 不要用 `#[cfg(test)]` 单独 gating：否则 `astrcode-server` 等集成测试无法链接此模块。

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use astrcode_core::{
    blob::{MAX_SESSION_BLOB_BYTES, SessionBlobRef, validate_blob_id},
    event::{DurableEvent, DurableEventPayload, StoredEvent},
    time::format_rfc3339,
    tokenizer::{candidate_token_set, tokenize_query},
    tool::ToolResultArtifactSlice,
    types::{Cursor, SessionId, utf8_prefix},
};
use astrcode_session_projection::{
    PreparedProjectionBatch, SessionReadModel, SessionReadModelProjection, SessionSummary,
};
use parking_lot::Mutex;

use crate::{
    EventReader, SessionBlobStore, SessionEventJournal, SessionMessageContextEntry,
    SessionMessageHit, SessionMessageQuery, SessionMessageRole, SessionPathResolver, SessionReader,
    SessionStore, StorageError, ToolResultArtifactInput, ToolResultArtifactRef,
    ToolResultArtifactStore,
    session_blobs::blob_id_for_bytes,
    tool_artifacts::{slice_tool_result_content, tool_result_artifact_id},
    traits::parse_cursor,
};

/// 纯内存 session persistence 实现。
///
/// 这个类型维护完整事件列表和同步投影，因此不是 no-op；测试使用它能覆盖
/// 文件系统存储相同的读模型语义。
#[derive(Default)]
pub struct InMemoryEventStore {
    sessions: Mutex<HashMap<SessionId, InMemorySession>>,
    fail_next_sync: AtomicBool,
    sync_count: AtomicUsize,
    journal_observer: Option<Arc<dyn Fn(&'static str) + Send + Sync>>,
    session_root_dir: Option<PathBuf>,
}

struct InMemorySession {
    events: Vec<StoredEvent>,
    projection: SessionReadModel,
    tool_results: HashMap<String, String>,
    blobs: HashMap<String, Vec<u8>>,
}

impl InMemoryEventStore {
    /// 创建新的空内存存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 创建绑定会话存储根目录的内存存储，供需要磁盘 `session_store_dir` 的集成测试使用。
    pub fn with_session_root_dir(session_root_dir: PathBuf) -> Self {
        Self {
            session_root_dir: Some(session_root_dir),
            ..Self::default()
        }
    }

    pub fn with_journal_observer(
        mut self,
        observer: impl Fn(&'static str) + Send + Sync + 'static,
    ) -> Self {
        self.journal_observer = Some(Arc::new(observer));
        self
    }

    fn observe_journal(&self, op: &'static str) {
        if let Some(observer) = &self.journal_observer {
            observer(op);
        }
    }

    pub fn fail_next_sync(&self) {
        self.fail_next_sync.store(true, Ordering::Release);
    }

    pub fn sync_count(&self) -> usize {
        self.sync_count.load(Ordering::Acquire)
    }

    fn record_sync(&self) -> Result<(), StorageError> {
        self.sync_count.fetch_add(1, Ordering::AcqRel);
        if self.fail_next_sync.swap(false, Ordering::AcqRel) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected durable sync failure",
            )));
        }
        Ok(())
    }

    fn append_events_inner(
        &self,
        events: Vec<DurableEvent>,
        sync: bool,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.observe_journal("append");
        if sync {
            self.observe_journal("sync");
        }
        let session_id = events
            .first()
            .map(|event| event.session_id.clone())
            .ok_or_else(|| StorageError::InvalidEvent("event batch cannot be empty".into()))?;
        let mut map = self.sessions.lock();
        let session = map
            .get_mut(&session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        let prepared = PreparedProjectionBatch::prepare(&session.projection, events)
            .map_err(|error| StorageError::InvalidEvent(error.to_string()))?;
        if sync {
            self.record_sync()?;
        }
        let stored_events = prepared.apply_to_model(&mut session.projection);
        session.events.extend(stored_events.iter().cloned());
        Ok(stored_events)
    }
}

#[async_trait::async_trait]
impl EventReader for InMemoryEventStore {
    async fn replay_events(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let map = self.sessions.lock();
        map.get(session_id)
            .map(|session| session.events.clone())
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))
    }

    async fn latest_cursor(&self, session_id: &SessionId) -> Result<Option<Cursor>, StorageError> {
        let map = self.sessions.lock();
        map.get(session_id)
            .map(|session| Some(session.projection.cursor()))
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))
    }

    async fn replay_from(
        &self,
        session_id: &SessionId,
        cursor: &Cursor,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let map = self.sessions.lock();
        let events = &map
            .get(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?
            .events;
        let seq = parse_cursor(cursor)?;
        let start = events.partition_point(|event| event.seq <= seq);
        Ok(events[start..].to_vec())
    }

    async fn replay_before_limited(
        &self,
        session_id: &SessionId,
        before: Option<&Cursor>,
        max_events: usize,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        let before_seq = before.map(parse_cursor).transpose()?;
        let map = self.sessions.lock();
        let events = &map
            .get(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?
            .events;
        let end = before_seq
            .map(|before| events.partition_point(|event| event.seq < before))
            .unwrap_or(events.len());
        Ok(events[end.saturating_sub(max_events)..end].to_vec())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionId>, StorageError> {
        Ok(self.sessions.lock().keys().cloned().collect())
    }
}

#[async_trait::async_trait]
impl SessionReader for InMemoryEventStore {
    async fn session_read_model(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, StorageError> {
        let map = self.sessions.lock();
        map.get(session_id)
            .map(|session| Arc::new(session.projection.clone()))
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))
    }

    async fn list_session_summaries(&self) -> Result<Vec<SessionSummary>, StorageError> {
        let mut summaries = self
            .sessions
            .lock()
            .values()
            .map(|session| session.projection.to_summary())
            .collect::<Vec<_>>();
        summaries.sort_by(|left, right| left.session_id.cmp(&right.session_id));
        Ok(summaries)
    }

    async fn search_messages(
        &self,
        query: &SessionMessageQuery,
    ) -> Result<Vec<SessionMessageHit>, StorageError> {
        let q_tokens = tokenize_query(&query.query);
        if q_tokens.is_empty() {
            return Ok(Vec::new());
        }
        let limit = query.effective_limit();
        let ctx_win = query.effective_context_window();
        let session_filter: Option<std::collections::HashSet<&SessionId>> =
            query.session_ids.as_ref().map(|ids| ids.iter().collect());
        let role_filter: Option<std::collections::HashSet<SessionMessageRole>> = query
            .roles
            .as_ref()
            .map(|roles| roles.iter().copied().collect());

        let map = self.sessions.lock();
        let mut hits = Vec::new();
        for (sid, session) in map.iter() {
            if let Some(ref allowed) = session_filter
                && !allowed.contains(sid)
            {
                continue;
            }
            let summary = session.projection.to_summary();
            if !query
                .source_extension
                .matches(summary.source_extension.as_deref())
            {
                continue;
            }
            if let Some(ref wd) = query.working_dir
                && summary.working_dir != *wd
            {
                continue;
            }

            let mut indexed_msgs: Vec<SessionMessageContextEntry> = Vec::new();
            for ev in &session.events {
                let (role, msg_id, text) = match &ev.event.payload {
                    DurableEventPayload::UserMessage {
                        message_id, text, ..
                    } => (
                        SessionMessageRole::User,
                        Some(message_id.as_str()),
                        text.as_str(),
                    ),
                    DurableEventPayload::AssistantMessage {
                        message_id, text, ..
                    } => (
                        SessionMessageRole::Assistant,
                        Some(message_id.as_str()),
                        text.as_str(),
                    ),
                    _ => continue,
                };
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                indexed_msgs.push(SessionMessageContextEntry {
                    seq: ev.seq,
                    message_id: msg_id.map(str::to_owned),
                    role,
                    timestamp: format_rfc3339(ev.event.timestamp),
                    text_preview: utf8_prefix(trimmed, 4096).to_owned(),
                });
            }

            for (idx, msg) in indexed_msgs.iter().enumerate() {
                if let Some(ref roles) = role_filter
                    && !roles.contains(&msg.role)
                {
                    continue;
                }
                if let Some(ref from) = query.time_from
                    && msg.timestamp.as_str() < from.as_str()
                {
                    continue;
                }
                if let Some(ref to) = query.time_to
                    && msg.timestamp.as_str() > to.as_str()
                {
                    continue;
                }
                let doc_tokens = candidate_token_set(&msg.text_preview, None, q_tokens.column);
                let matched = q_tokens
                    .tokens
                    .iter()
                    .filter(|t| doc_tokens.contains(*t))
                    .count();
                if matched == 0 {
                    continue;
                }
                let score = matched as f64 / q_tokens.tokens.len().max(1) as f64;
                let mut context = Vec::new();
                if ctx_win > 0 {
                    if let Some(prev) = idx.checked_sub(1).and_then(|i| indexed_msgs.get(i)) {
                        context.push(SessionMessageContextEntry {
                            seq: prev.seq,
                            message_id: prev.message_id.clone(),
                            role: prev.role,
                            timestamp: prev.timestamp.clone(),
                            text_preview: utf8_prefix(&prev.text_preview, 512).to_owned(),
                        });
                    }
                    if let Some(next) = indexed_msgs.get(idx + 1) {
                        context.push(SessionMessageContextEntry {
                            seq: next.seq,
                            message_id: next.message_id.clone(),
                            role: next.role,
                            timestamp: next.timestamp.clone(),
                            text_preview: utf8_prefix(&next.text_preview, 512).to_owned(),
                        });
                    }
                }
                hits.push(SessionMessageHit {
                    session_id: sid.clone(),
                    working_dir: summary.working_dir.clone(),
                    source_extension: summary.source_extension.clone(),
                    seq: msg.seq,
                    message_id: msg.message_id.clone(),
                    role: msg.role,
                    timestamp: msg.timestamp.clone(),
                    snippet: utf8_prefix(&msg.text_preview, 512).to_owned(),
                    score,
                    context,
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.timestamp.cmp(&a.timestamp))
                .then_with(|| b.seq.cmp(&a.seq))
        });
        hits.truncate(limit);
        Ok(hits)
    }
}

#[async_trait::async_trait]
impl ToolResultArtifactStore for InMemoryEventStore {
    async fn read_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact_id: &str,
        byte_offset: usize,
        max_bytes: usize,
    ) -> Result<ToolResultArtifactSlice, StorageError> {
        crate::tool_artifacts::validate_tool_result_artifact_id(artifact_id)
            .map_err(|message| StorageError::InvalidId(message.into()))?;
        let sessions = self.sessions.lock();
        let session = sessions
            .get(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        let content = session
            .tool_results
            .get(artifact_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        slice_tool_result_content(artifact_id, content, byte_offset, max_bytes)
            .map_err(StorageError::Io)
    }

    async fn write_tool_result_artifact(
        &self,
        session_id: &SessionId,
        artifact: ToolResultArtifactInput,
    ) -> Result<ToolResultArtifactRef, StorageError> {
        let mut sessions = self.sessions.lock();
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        for suffix in 0..crate::tool_artifacts::MAX_ARTIFACT_NAME_COLLISIONS {
            let artifact_id =
                tool_result_artifact_id(&artifact.tool_name, &artifact.call_id, suffix);
            match session.tool_results.get(&artifact_id) {
                Some(existing) if existing == &artifact.content => {
                    return Ok(ToolResultArtifactRef {
                        bytes: artifact.content.len(),
                        artifact_id,
                    });
                },
                Some(_) => continue,
                None => {
                    session
                        .tool_results
                        .insert(artifact_id.clone(), artifact.content.clone());
                    return Ok(ToolResultArtifactRef {
                        bytes: artifact.content.len(),
                        artifact_id,
                    });
                },
            }
        }
        Err(StorageError::InvalidId(
            "too many tool result artifact filename collisions".into(),
        ))
    }
}

#[async_trait::async_trait]
impl SessionPathResolver for InMemoryEventStore {
    async fn session_store_dir(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<PathBuf>, StorageError> {
        let Some(root) = &self.session_root_dir else {
            return Ok(None);
        };
        if !self.sessions.lock().contains_key(session_id) {
            return Ok(None);
        }
        Ok(Some(root.join(session_id.as_str())))
    }

    async fn planned_session_store_dir(
        &self,
        session_id: &SessionId,
        _working_dir: &str,
        _parent_session_id: Option<&SessionId>,
        _source_extension: Option<&str>,
    ) -> Result<Option<PathBuf>, StorageError> {
        Ok(self
            .session_root_dir
            .as_ref()
            .map(|root| root.join(session_id.as_str())))
    }
}

#[async_trait::async_trait]
impl SessionEventJournal for InMemoryEventStore {
    async fn create_session(&self, event: DurableEvent) -> Result<StoredEvent, StorageError> {
        if event.turn_id.is_some()
            || !matches!(&event.payload, DurableEventPayload::SessionStarted(_))
        {
            return Err(StorageError::InvalidId(
                "create_session requires a session-level SessionStarted event".into(),
            ));
        }
        let session_id = event.session_id.clone();
        let stored = StoredEvent::new(0, event);
        let mut projection = SessionReadModelProjection::new(session_id.clone());
        projection
            .apply(&stored)
            .map_err(|error| StorageError::InvalidEvent(error.to_string()))?;
        let projection = projection
            .into_model()
            .map_err(|error| StorageError::InvalidEvent(error.to_string()))?;
        let mut sessions = self.sessions.lock();
        if sessions.contains_key(&session_id) {
            return Err(StorageError::AlreadyExists(session_id));
        }
        sessions.insert(
            session_id,
            InMemorySession {
                events: vec![stored.clone()],
                projection,
                tool_results: HashMap::new(),
                blobs: HashMap::new(),
            },
        );
        Ok(stored)
    }

    async fn append_events(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.append_events_inner(events, false)
    }

    async fn append_events_and_sync(
        &self,
        events: Vec<DurableEvent>,
    ) -> Result<Vec<StoredEvent>, StorageError> {
        self.append_events_inner(events, true)
    }

    async fn sync_durable_events(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.observe_journal("sync");
        if !self.sessions.lock().contains_key(session_id) {
            return Err(StorageError::NotFound(session_id.clone()));
        }
        self.record_sync()
    }
}

#[async_trait::async_trait]
impl SessionBlobStore for InMemoryEventStore {
    async fn write_session_blob(
        &self,
        session_id: &SessionId,
        bytes: Vec<u8>,
    ) -> Result<SessionBlobRef, StorageError> {
        if bytes.len() > MAX_SESSION_BLOB_BYTES {
            return Err(StorageError::InvalidEvent(format!(
                "session blob size {} exceeds maximum of {MAX_SESSION_BLOB_BYTES} bytes",
                bytes.len()
            )));
        }
        let blob_id = blob_id_for_bytes(&bytes);
        let byte_len = u64::try_from(bytes.len()).map_err(|_| {
            StorageError::InvalidEvent("session blob size exceeds u64 range".into())
        })?;
        let mut sessions = self.sessions.lock();
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        session.blobs.entry(blob_id.clone()).or_insert(bytes);
        Ok(SessionBlobRef { blob_id, byte_len })
    }

    async fn read_session_blob(
        &self,
        session_id: &SessionId,
        blob_id: &str,
    ) -> Result<Vec<u8>, StorageError> {
        validate_blob_id(blob_id).map_err(|message| StorageError::InvalidId(message.into()))?;
        let sessions = self.sessions.lock();
        let session = sessions
            .get(session_id)
            .ok_or_else(|| StorageError::NotFound(session_id.clone()))?;
        session.blobs.get(blob_id).cloned().ok_or_else(|| {
            StorageError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("session blob `{blob_id}` not found"),
            ))
        })
    }
}

#[async_trait::async_trait]
impl SessionStore for InMemoryEventStore {
    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StorageError> {
        self.sessions.lock().remove(session_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
