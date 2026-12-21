//! Read-optimized conversation history boundary.
//!
//! HTTP depends on [`ConversationTimelineReader`], not on the event-log layout.
//! Durable JSONL remains the single source of truth; [`sqlite::SqliteConversationTimeline`]
//! maintains a disposable, rebuildable SQLite WAL materialized read model strictly consuming
//! `<= confirmed_watermark`, with [`EventLogConversationTimeline`] kept as fallback.

pub(in crate::http) mod sqlite;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use astrcode_core::{
    event::{DurableEventPayload, StoredEvent, ToolCallOutcome},
    llm::{LlmRole, attachments_from_user_message},
    message_attachment::MessageAttachment,
    tool::ToolResult,
    types::{SessionId, ToolCallId},
};
use astrcode_protocol::http::{ConversationBlockDto, ToolCallStatusDto};
use astrcode_storage::{SessionStore, StorageError};

use crate::http::projection::{
    blocks::{
        durable_block_from_payload, hydrate_attachments_to_dtos, persisted_transcript_blocks,
        tool_call_status,
    },
    into_tool_terminal_metadata,
};

const CURSOR_PREFIX: &str = "timeline-v1:";
const EVENT_CHUNK: usize = 512;
const EVENT_CHUNK_SCAN_TARGET: usize = 8;
pub(in crate::http) const DEFAULT_PAGE_ITEMS: usize = 50;
pub(in crate::http) const MAX_PAGE_ITEMS: usize = 100;
pub(in crate::http) const MAX_PAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmedSessionHead {
    pub(crate) confirmed_seq: u64,
    pub(crate) session_created_ns: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimelineCursor {
    encoded: String,
    position: TimelinePosition,
}

impl TimelineCursor {
    pub(crate) fn parse(value: String) -> Result<Self, ConversationTimelineError> {
        let position = decode_cursor(&value)?;
        Ok(Self {
            encoded: value,
            position,
        })
    }

    pub(crate) fn into_string(self) -> String {
        self.encoded
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PageBudget {
    pub(crate) max_items: usize,
    pub(crate) max_bytes: usize,
}

pub(crate) struct ConversationTimelinePage<T = ConversationBlockDto> {
    pub(crate) items: Vec<T>,
    pub(crate) older_cursor: Option<TimelineCursor>,
    pub(crate) has_older: bool,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum TimelineBlockJson {
    Raw(Box<serde_json::value::RawValue>),
    Parsed(ConversationBlockDto),
}

pub(crate) type ConversationTimelineRawPage = ConversationTimelinePage<TimelineBlockJson>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConversationTimelineError {
    #[error("invalid conversation timeline cursor")]
    InvalidCursor,
    #[error("tool settlement has no declaration in conversation history")]
    MissingToolDeclaration,
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("failed to encode conversation item: {0}")]
    Encode(#[from] serde_json::Error),
}

#[async_trait::async_trait]
pub(crate) trait ConversationTimelineReader: Send + Sync {
    async fn page_before_at_head(
        &self,
        session_id: &SessionId,
        head: Option<&ConfirmedSessionHead>,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelinePage, ConversationTimelineError>;

    #[cfg(test)]
    async fn page_before(
        &self,
        session_id: &SessionId,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelinePage, ConversationTimelineError> {
        self.page_before_at_head(session_id, None, before, budget)
            .await
    }

    /// 返回可直接序列化的 timeline 块页；无需二次装饰的历史页可复用预序列化 JSON
    /// 避免反序列化再序列化往返。
    async fn page_before_raw_at_head(
        &self,
        session_id: &SessionId,
        head: Option<&ConfirmedSessionHead>,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelineRawPage, ConversationTimelineError> {
        let page = self
            .page_before_at_head(session_id, head, before, budget)
            .await?;
        Ok(ConversationTimelineRawPage {
            items: page
                .items
                .into_iter()
                .map(TimelineBlockJson::Parsed)
                .collect(),
            older_cursor: page.older_cursor,
            has_older: page.has_older,
        })
    }

    /// Eagerly drop any cached materialized rows for a deleted session.
    async fn invalidate_session(&self, _session_id: &SessionId) {}
}

pub(in crate::http) struct EventLogConversationTimeline {
    events: Arc<dyn SessionStore>,
}

impl EventLogConversationTimeline {
    pub(in crate::http) fn new(events: Arc<dyn SessionStore>) -> Self {
        Self { events }
    }
}

#[async_trait::async_trait]
impl ConversationTimelineReader for EventLogConversationTimeline {
    async fn page_before_at_head(
        &self,
        session_id: &SessionId,
        head: Option<&ConfirmedSessionHead>,
        before: Option<&TimelineCursor>,
        budget: PageBudget,
    ) -> Result<ConversationTimelinePage, ConversationTimelineError> {
        let max_seq = head.map(|h| h.confirmed_seq);
        if let Some(TimelineCursor {
            position:
                TimelinePosition::ForkItem {
                    event_seq,
                    item_index,
                },
            ..
        }) = before
        {
            if max_seq.is_some_and(|limit| *event_seq > limit) {
                return Err(ConversationTimelineError::InvalidCursor);
            }
            return self
                .fork_page_before(session_id, max_seq, *event_seq, *item_index, budget)
                .await;
        }

        let head_upper_bound = max_seq.and_then(|seq| seq.checked_add(1));
        let mut before_seq = match (
            before.map(|cursor| cursor.position.event_seq()),
            head_upper_bound,
        ) {
            (Some(cursor_seq), Some(limit)) => Some(cursor_seq.min(limit)),
            (Some(cursor_seq), None) => Some(cursor_seq),
            (None, Some(limit)) => Some(limit),
            (None, None) => None,
        };
        let mut entries = Vec::new();
        let mut earliest_scanned_seq = None;
        let mut scanned_chunks = 0usize;
        let mut settlements = HashMap::new();

        let has_unscanned_events = loop {
            scanned_chunks += 1;
            let before_storage_cursor = before_seq.map(|seq| seq.to_string());
            let mut events = self
                .events
                .replay_before_limited(session_id, before_storage_cursor.as_ref(), EVENT_CHUNK + 1)
                .await?;
            if events.is_empty() {
                break false;
            }

            let chunk_has_older = events.len() > EVENT_CHUNK;
            if chunk_has_older {
                events.remove(0);
            }
            let first_seq = events.first().map(|event| event.seq);
            earliest_scanned_seq = first_seq;
            prepend_entries(&mut entries, project_events(events, &mut settlements)?);

            let has_unscanned_events = chunk_has_older || first_seq.is_some_and(|seq| seq > 0);
            if !has_unscanned_events
                || (settlements.is_empty()
                    && (page_budget_reached(&entries, budget)
                        || (scanned_chunks >= EVENT_CHUNK_SCAN_TARGET && !entries.is_empty())))
            {
                break has_unscanned_events;
            }
            before_seq = first_seq;
        };

        if !settlements.is_empty() && !has_unscanned_events {
            return Err(ConversationTimelineError::MissingToolDeclaration);
        }

        // The page excludes the cursor event, which may itself settle an older call.
        if let Some(after_seq) =
            before.and_then(|cursor| cursor.position.event_seq().checked_sub(1))
        {
            self.join_tool_settlements_after(
                session_id,
                after_seq,
                max_seq,
                &mut entries,
                budget.max_items,
            )
            .await?;
        }
        let (items, _, dropped_items) = bounded_suffix(entries, budget);
        let fallback_older_position = has_unscanned_events
            .then_some(earliest_scanned_seq)
            .flatten()
            .map(TimelinePosition::Event);
        Ok(finalize_timeline_page(
            session_id,
            self.events.as_ref(),
            items,
            dropped_items,
            true,
            fallback_older_position,
        )
        .await)
    }
}

impl EventLogConversationTimeline {
    async fn fork_page_before(
        &self,
        session_id: &SessionId,
        max_seq: Option<u64>,
        event_seq: u64,
        item_index: usize,
        budget: PageBudget,
    ) -> Result<ConversationTimelinePage, ConversationTimelineError> {
        let after_fork = event_seq
            .checked_add(1)
            .ok_or(ConversationTimelineError::InvalidCursor)?
            .to_string();
        let event = self
            .events
            .replay_before_limited(session_id, Some(&after_fork), 1)
            .await?
            .pop()
            .filter(|event| event.seq == event_seq)
            .ok_or(ConversationTimelineError::InvalidCursor)?;
        let DurableEventPayload::SessionForked { messages, .. } = &event.payload else {
            return Err(ConversationTimelineError::InvalidCursor);
        };
        let fork_items = persisted_transcript_blocks(messages, event_seq);
        if item_index > fork_items.len() {
            return Err(ConversationTimelineError::InvalidCursor);
        }
        let fork_attachments = fork_user_attachments_by_id(messages);
        let mut entries = fork_items
            .into_iter()
            .take(item_index)
            .enumerate()
            .map(|(item_index, block)| {
                let raw_attachments = fork_attachments.get(block_id(&block)).cloned();
                TimelineEntry::with_attachments(
                    TimelinePosition::ForkItem {
                        event_seq,
                        item_index,
                    },
                    block,
                    raw_attachments,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.join_tool_settlements_after(
            session_id,
            event_seq,
            max_seq,
            &mut entries,
            budget.max_items,
        )
        .await?;
        let (items, _, dropped_items) = bounded_suffix(entries, budget);
        Ok(finalize_timeline_page(
            session_id,
            self.events.as_ref(),
            items,
            dropped_items,
            false,
            None,
        )
        .await)
    }

    async fn join_tool_settlements_after(
        &self,
        session_id: &SessionId,
        after_seq: u64,
        max_seq: Option<u64>,
        entries: &mut [TimelineEntry],
        max_items: usize,
    ) -> Result<(), ConversationTimelineError> {
        let first_candidate = entries.len().saturating_sub(max_items);
        let entries = &mut entries[first_candidate..];
        let pending = entries
            .iter()
            .filter_map(|entry| match &entry.block {
                ConversationBlockDto::ToolCall {
                    id,
                    status: ToolCallStatusDto::Pending,
                    ..
                } => Some(ToolCallId::from(id.as_str())),
                _ => None,
            })
            .collect::<HashSet<_>>();
        if pending.is_empty() {
            return Ok(());
        }

        let mut settlements = self
            .events
            .tool_settlements_after(session_id, after_seq, pending)
            .await?
            .into_iter()
            .filter(|event| max_seq.is_none_or(|limit| event.seq <= limit))
            .filter_map(|event| match event.event.payload {
                DurableEventPayload::ToolCallSettled {
                    call_id,
                    outcome,
                    result,
                } => Some((call_id, (outcome, result))),
                _ => None,
            })
            .collect();
        for entry in entries {
            entry.apply_tool_settlement(&mut settlements)?;
        }
        Ok(())
    }
}

struct TimelineEntry<T = ConversationBlockDto> {
    position: TimelinePosition,
    block: T,
    is_user: bool,
    encoded_bytes: usize,
    raw_attachments: Option<Vec<MessageAttachment>>,
}

impl TimelineEntry {
    fn with_attachments(
        position: TimelinePosition,
        block: ConversationBlockDto,
        raw_attachments: Option<Vec<MessageAttachment>>,
    ) -> Result<Self, serde_json::Error> {
        let encoded_bytes = encoded_entry_bytes(&block, raw_attachments.as_deref())?;
        let is_user = matches!(block, ConversationBlockDto::User { .. });
        Ok(Self {
            position,
            block,
            is_user,
            encoded_bytes,
            raw_attachments,
        })
    }

    fn apply_tool_settlement(
        &mut self,
        settlements: &mut HashMap<ToolCallId, (ToolCallOutcome, ToolResult)>,
    ) -> Result<(), serde_json::Error> {
        if apply_tool_settlement(&mut self.block, settlements) {
            self.encoded_bytes = encoded_entry_bytes(&self.block, self.raw_attachments.as_deref())?;
        }
        Ok(())
    }
}

/// 估算外置附件水合后的额外字节数，避免单页同时水合多张大图撑爆 `PageBudget`。
fn externalized_attachments_hydrated_bytes(raw_attachments: Option<&[MessageAttachment]>) -> usize {
    raw_attachments
        .into_iter()
        .flatten()
        .filter(|att| att.is_externalized())
        .fold(0usize, |total, att| {
            total.saturating_add(att.estimated_hydrated_bytes())
        })
}

fn encoded_entry_bytes(
    block: &ConversationBlockDto,
    raw_attachments: Option<&[MessageAttachment]>,
) -> Result<usize, serde_json::Error> {
    let encoded_bytes = encoded_block_bytes(block)?;
    Ok(encoded_bytes.saturating_add(externalized_attachments_hydrated_bytes(raw_attachments)))
}

struct ByteCountWriter(usize);

impl std::io::Write for ByteCountWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encoded_block_bytes(block: &ConversationBlockDto) -> Result<usize, serde_json::Error> {
    let mut counter = ByteCountWriter(0);
    serde_json::to_writer(&mut counter, block)?;
    Ok(counter.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelinePosition {
    Event(u64),
    ForkItem { event_seq: u64, item_index: usize },
}

impl TimelinePosition {
    fn event_seq(self) -> u64 {
        match self {
            Self::Event(seq) | Self::ForkItem { event_seq: seq, .. } => seq,
        }
    }
}

fn project_events(
    events: Vec<StoredEvent>,
    settlements: &mut HashMap<ToolCallId, (ToolCallOutcome, ToolResult)>,
) -> Result<Vec<TimelineEntry>, serde_json::Error> {
    let mut entries = Vec::new();
    let mut seen_ids = HashSet::new();
    for stored in events.into_iter().rev() {
        let seq = stored.seq;
        match stored.event.payload {
            DurableEventPayload::ToolCallSettled {
                call_id,
                outcome,
                result,
            } => {
                settlements.insert(call_id, (outcome, result));
            },
            DurableEventPayload::SessionForked { messages, .. } => {
                let fork_attachments = fork_user_attachments_by_id(&messages);
                for (item_index, mut block) in persisted_transcript_blocks(&messages, seq)
                    .into_iter()
                    .enumerate()
                    .rev()
                {
                    apply_tool_settlement(&mut block, settlements);
                    let id = block_id(&block);
                    if !seen_ids.contains(id) {
                        let raw_attachments = fork_attachments.get(id).cloned();
                        seen_ids.insert(id.to_owned());
                        entries.push(TimelineEntry::with_attachments(
                            TimelinePosition::ForkItem {
                                event_seq: seq,
                                item_index,
                            },
                            block,
                            raw_attachments,
                        )?);
                    }
                }
            },
            payload => {
                let raw_attachments = match &payload {
                    DurableEventPayload::UserMessage { attachments, .. }
                        if attachments.iter().any(|att| att.is_externalized()) =>
                    {
                        Some(attachments.clone())
                    },
                    _ => None,
                };
                let Some(mut block) =
                    durable_block_from_payload(&payload, &stored.event.id, Some(seq))
                else {
                    continue;
                };
                apply_tool_settlement(&mut block, settlements);
                let id = block_id(&block);
                if !seen_ids.contains(id) {
                    seen_ids.insert(id.to_owned());
                    entries.push(TimelineEntry::with_attachments(
                        TimelinePosition::Event(seq),
                        block,
                        raw_attachments,
                    )?);
                }
            },
        }
    }
    entries.reverse();
    Ok(entries)
}

fn fork_user_attachments_by_id(
    messages: &[astrcode_core::llm::TranscriptMessage],
) -> HashMap<String, Vec<MessageAttachment>> {
    let mut map = HashMap::new();
    for (index, entry) in messages.iter().enumerate() {
        if entry.message.role != LlmRole::User {
            continue;
        }
        let attachments = attachments_from_user_message(&entry.message);
        if attachments.iter().any(|att| att.is_externalized()) {
            map.insert(format!("snapshot-message-{index}"), attachments);
        }
    }
    map
}

trait TimelineBlock {
    fn user_attachments_mut(
        &mut self,
    ) -> Option<&mut Vec<astrcode_protocol::http::PromptAttachmentDto>>;
}

impl TimelineBlock for ConversationBlockDto {
    fn user_attachments_mut(
        &mut self,
    ) -> Option<&mut Vec<astrcode_protocol::http::PromptAttachmentDto>> {
        match self {
            Self::User { attachments, .. } => Some(attachments),
            _ => None,
        }
    }
}

impl TimelineBlock for TimelineBlockJson {
    fn user_attachments_mut(
        &mut self,
    ) -> Option<&mut Vec<astrcode_protocol::http::PromptAttachmentDto>> {
        match self {
            Self::Parsed(dto) => dto.user_attachments_mut(),
            Self::Raw(_) => None,
        }
    }
}

async fn finalize_timeline_page<T: TimelineBlock>(
    session_id: &SessionId,
    store: &dyn astrcode_storage::SessionBlobStore,
    mut entries: Vec<TimelineEntry<T>>,
    dropped_items: bool,
    align_to_turn_start: bool,
    fallback_older_position: Option<TimelinePosition>,
) -> ConversationTimelinePage<T> {
    let turn_start = align_to_turn_start
        .then(|| {
            entries
                .iter()
                .position(|entry| entry.is_user)
                .filter(|index| *index > 0)
        })
        .flatten();
    if let Some(turn_start) = turn_start {
        entries.drain(..turn_start);
    }
    let trimmed = dropped_items || turn_start.is_some();
    let has_older = trimmed || fallback_older_position.is_some();
    let cursor_position = if trimmed {
        entries.first().map(|entry| entry.position)
    } else {
        fallback_older_position
    };
    for entry in &mut entries {
        if let Some(raw) = entry.raw_attachments.take()
            && let Some(attachments) = entry.block.user_attachments_mut()
        {
            *attachments = hydrate_attachments_to_dtos(session_id, store, &raw).await;
        }
    }
    ConversationTimelinePage {
        items: entries.into_iter().map(|entry| entry.block).collect(),
        older_cursor: has_older
            .then_some(cursor_position)
            .flatten()
            .map(TimelineCursor::from_position),
        has_older,
    }
}

fn apply_tool_settlement(
    block: &mut ConversationBlockDto,
    settlements: &mut HashMap<ToolCallId, (ToolCallOutcome, ToolResult)>,
) -> bool {
    let ConversationBlockDto::ToolCall {
        id,
        status,
        text,
        metadata,
        ..
    } = block
    else {
        return false;
    };
    let Some((outcome, result)) = settlements.remove(id.as_str()) else {
        return false;
    };
    *status = tool_call_status(outcome);
    *text = result.content;
    *metadata = into_tool_terminal_metadata(result.metadata, result.duration_ms);
    true
}

fn prepend_entries(current: &mut Vec<TimelineEntry>, older: Vec<TimelineEntry>) {
    let current_ids = current
        .iter()
        .map(|entry| block_id(&entry.block).to_owned())
        .collect::<HashSet<_>>();
    let mut merged = older
        .into_iter()
        .filter(|entry| !current_ids.contains(block_id(&entry.block)))
        .collect::<Vec<_>>();
    merged.append(current);
    *current = merged;
}

fn page_budget_reached(entries: &[TimelineEntry], budget: PageBudget) -> bool {
    if entries.len() >= budget.max_items {
        return true;
    }
    let mut bytes = 0usize;
    for entry in entries.iter().rev() {
        bytes = bytes.saturating_add(entry.encoded_bytes);
        if bytes >= budget.max_bytes {
            return true;
        }
    }
    false
}

fn bounded_suffix(
    entries: Vec<TimelineEntry>,
    budget: PageBudget,
) -> (Vec<TimelineEntry>, Option<TimelinePosition>, bool) {
    let mut bytes = 0usize;
    let mut kept = 0usize;
    for entry in entries.iter().rev().take(budget.max_items.max(1)) {
        bytes = bytes.saturating_add(entry.encoded_bytes);
        if kept > 0 && bytes > budget.max_bytes {
            break;
        }
        kept += 1;
    }
    let start = entries.len().saturating_sub(kept);
    let dropped = start > 0;
    let mut entries = entries;
    let retained = entries.split_off(start);
    let first_position = retained.first().map(|entry| entry.position);
    (retained, first_position, dropped)
}

fn block_id(block: &ConversationBlockDto) -> &str {
    match block {
        ConversationBlockDto::User { id, .. }
        | ConversationBlockDto::Assistant { id, .. }
        | ConversationBlockDto::ToolCall { id, .. }
        | ConversationBlockDto::Error { id, .. }
        | ConversationBlockDto::Recap { id, .. }
        | ConversationBlockDto::SystemNote { id, .. }
        | ConversationBlockDto::CompactSummary { id, .. } => id,
    }
}

impl TimelineCursor {
    fn from_position(position: TimelinePosition) -> Self {
        let encoded = match position {
            TimelinePosition::Event(seq) => format!("{CURSOR_PREFIX}e:{seq:x}"),
            TimelinePosition::ForkItem {
                event_seq,
                item_index,
            } => format!("{CURSOR_PREFIX}f:{event_seq:x}:{item_index:x}"),
        };
        Self { encoded, position }
    }
}

fn decode_cursor(cursor: &str) -> Result<TimelinePosition, ConversationTimelineError> {
    let mut parts = cursor
        .strip_prefix(CURSOR_PREFIX)
        .ok_or(ConversationTimelineError::InvalidCursor)?
        .split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("e"), Some(seq), None, None) => {
            let seq = u64::from_str_radix(seq, 16)
                .map_err(|_| ConversationTimelineError::InvalidCursor)?;
            i64::try_from(seq).map_err(|_| ConversationTimelineError::InvalidCursor)?;
            Ok(TimelinePosition::Event(seq))
        },
        (Some("f"), Some(event_seq), Some(item_index), None) => {
            let event_seq = u64::from_str_radix(event_seq, 16)
                .map_err(|_| ConversationTimelineError::InvalidCursor)?;
            let item_index = usize::from_str_radix(item_index, 16)
                .map_err(|_| ConversationTimelineError::InvalidCursor)?;
            i64::try_from(event_seq).map_err(|_| ConversationTimelineError::InvalidCursor)?;
            i64::try_from(item_index).map_err(|_| ConversationTimelineError::InvalidCursor)?;
            Ok(TimelinePosition::ForkItem {
                event_seq,
                item_index,
            })
        },
        _ => Err(ConversationTimelineError::InvalidCursor),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::{
        compaction::CompactStrategy,
        event::{CompactionDetails, DurableEvent, DurableEventPayload, TranscriptRewriteReason},
    };
    use astrcode_protocol::http::ConversationBlockStatusDto;
    use astrcode_storage::{SessionEventJournal, in_memory::InMemoryEventStore};

    use super::*;

    #[test]
    fn page_budget_is_a_hard_boundary_and_cursor_positions_round_trip() {
        let entries = (1..=3)
            .map(|seq| {
                TimelineEntry::with_attachments(
                    TimelinePosition::Event(seq),
                    ConversationBlockDto::Assistant {
                        id: format!("assistant-{seq}"),
                        text: "x".repeat(600 * 1024),
                        reasoning_content: None,
                        storage_seq: Some(seq),
                        status: ConversationBlockStatusDto::Complete,
                    },
                    None,
                )
                .unwrap()
            })
            .collect();
        let (page, first_position, dropped) = bounded_suffix(
            entries,
            PageBudget {
                max_items: 50,
                max_bytes: 1024 * 1024,
            },
        );

        assert_eq!(page.len(), 1);
        assert_eq!(first_position, Some(TimelinePosition::Event(3)));
        assert!(dropped);

        for position in [
            TimelinePosition::Event(42),
            TimelinePosition::ForkItem {
                event_seq: 7,
                item_index: 99,
            },
        ] {
            let cursor = TimelineCursor::from_position(position);
            assert_eq!(decode_cursor(&cursor.encoded).unwrap(), position);
        }
        assert!(decode_cursor("42").is_err());
    }

    #[tokio::test]
    async fn tool_settlement_joins_its_declaration_across_history_chunks() {
        let session_id = SessionId::new("tool-timeline");
        let store = Arc::new(InMemoryEventStore::new());
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test",
            ))
            .await
            .unwrap();
        let mut events = vec![DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallRequested {
                call_id: "runtime-call".into(),
                provider_call_id: "0".into(),
                tool_name: "read".into(),
                arguments: r#"{"path":"source.rs"}"#.into(),
            },
        )];
        events.extend((0..EVENT_CHUNK + 1).map(|_| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ModelIdChanged {
                    model_id: "test".into(),
                },
            )
        }));
        events.push(DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::ToolCallSettled {
                call_id: "runtime-call".into(),
                outcome: ToolCallOutcome::Interrupted,
                result: ToolResult::error("process stopped"),
            },
        ));
        store.append_events(events).await.unwrap();
        let timeline = EventLogConversationTimeline::new(store.clone());
        let page = timeline
            .page_before(
                &session_id,
                None,
                PageBudget {
                    max_items: 10,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(page.items.as_slice(), [ConversationBlockDto::ToolCall { id, name, text, arguments_json: Some(args), status: astrcode_protocol::http::ToolCallStatusDto::Interrupted, .. }] if id == "runtime-call" && name == "read" && text == "process stopped" && args["path"] == "source.rs")
        );

        let forked = store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionForked {
                    input_token_anchor: None,
                    source_session_id: "source".into(),
                    source_cursor: "1".into(),
                    first_user_message: None,
                    messages: vec![astrcode_core::llm::TranscriptMessage::plain(
                        astrcode_core::llm::LlmMessage {
                            role: astrcode_core::llm::LlmRole::Assistant,
                            content: vec![astrcode_core::llm::LlmContent::ToolCall {
                                call_id: "fork-call".into(),
                                provider_call_id: Some("0".into()),
                                name: "read".into(),
                                arguments: serde_json::json!({"path": "fork.rs"}),
                                raw_arguments: None,
                            }],
                            name: None,
                            reasoning_content: None,
                        },
                    )],
                },
            ))
            .await
            .unwrap();
        store
            .append_event(DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallSettled {
                    call_id: "fork-call".into(),
                    outcome: ToolCallOutcome::Interrupted,
                    result: ToolResult::error("fork repaired"),
                },
            ))
            .await
            .unwrap();
        let cursor = TimelineCursor::from_position(TimelinePosition::ForkItem {
            event_seq: forked.seq,
            item_index: 1,
        });
        let page = timeline
            .page_before(
                &session_id,
                Some(&cursor),
                PageBudget {
                    max_items: 10,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();
        assert!(
            matches!(page.items.as_slice(), [ConversationBlockDto::ToolCall { text, status: ToolCallStatusDto::Interrupted, .. }] if text == "fork repaired")
        );
    }

    #[tokio::test]
    async fn older_pages_join_tool_settlements_before_applying_budgets() {
        let session_id = SessionId::new("tool-history-pages");
        let store = Arc::new(InMemoryEventStore::new());
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test",
            ))
            .await
            .unwrap();
        let call_ids = ["first", "second", "third"];
        let mut events = call_ids
            .iter()
            .map(|id| {
                DurableEvent::session(
                    session_id.clone(),
                    DurableEventPayload::ToolCallRequested {
                        call_id: (*id).into(),
                        provider_call_id: (*id).into(),
                        tool_name: "read".into(),
                        arguments: "{}".into(),
                    },
                )
            })
            .collect::<Vec<_>>();
        events.extend((0..EVENT_CHUNK).map(|_| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ModelIdChanged {
                    model_id: "test".into(),
                },
            )
        }));
        events.extend(call_ids.iter().map(|id| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ToolCallSettled {
                    call_id: (*id).into(),
                    outcome: ToolCallOutcome::Completed,
                    result: ToolResult::success(id.repeat(200)),
                },
            )
        }));
        store.append_events(events).await.unwrap();

        let timeline = EventLogConversationTimeline::new(store);
        for budget in [
            PageBudget {
                max_items: 1,
                max_bytes: MAX_PAGE_BYTES,
            },
            PageBudget {
                max_items: 10,
                max_bytes: 1_500,
            },
        ] {
            let mut before = None;
            for expected in call_ids.iter().rev() {
                let page = timeline
                    .page_before(&session_id, before.as_ref(), budget)
                    .await
                    .unwrap();
                assert!(
                    matches!(
                        page.items.as_slice(),
                        [ConversationBlockDto::ToolCall { id, status: ToolCallStatusDto::Complete, text, .. }]
                            if id == expected && text == &expected.repeat(200)
                    ),
                    "expected only settled {expected}"
                );
                assert_eq!(page.has_older, *expected != "first");
                before = page.older_cursor;
                assert_eq!(before.is_some(), page.has_older);
            }
        }
    }

    #[test]
    fn reverse_projection_keeps_newest_compaction_at_its_position() {
        let compaction = |seq, summary: &str| {
            StoredEvent::new(
                seq,
                DurableEvent::session(
                    "compact-history".into(),
                    DurableEventPayload::TranscriptRewritten {
                        source_seq: seq - 1,
                        source_fingerprint: "fingerprint".into(),
                        messages: Vec::new(),
                        reason: TranscriptRewriteReason::Compaction(CompactionDetails {
                            trigger: "manual".into(),
                            pre_tokens: 100,
                            post_tokens: 20,
                            summary: summary.into(),
                            transcript_path: None,
                            strategy: CompactStrategy::Manual {
                                keep_recent_turns: None,
                            },
                        }),
                    },
                ),
            )
        };
        let entries = project_events(
            vec![compaction(1, "older"), compaction(2, "newest")],
            &mut HashMap::new(),
        )
        .unwrap();
        assert!(matches!(
            entries.as_slice(),
            [TimelineEntry {
                position: TimelinePosition::Event(2),
                block: ConversationBlockDto::CompactSummary { summary, .. },
                ..
            }] if summary == "newest"
        ));
    }

    #[tokio::test]
    async fn sparse_tail_scans_until_a_page_has_visible_content() {
        let session_id = SessionId::new("sparse-timeline");
        let store = Arc::new(InMemoryEventStore::new());
        store
            .create_session(crate::test_support::session_started_event_for_test(
                session_id.clone(),
                ".",
                "test-model",
            ))
            .await
            .unwrap();

        let mut events = vec![DurableEvent::session(
            session_id.clone(),
            DurableEventPayload::RecapGenerated {
                text: "visible recap".into(),
                source: "test".into(),
            },
        )];
        events.extend((0..EVENT_CHUNK * EVENT_CHUNK_SCAN_TARGET + 1).map(|index| {
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::ModelIdChanged {
                    model_id: format!("model-{index}"),
                },
            )
        }));
        store.append_events(events).await.unwrap();

        let timeline = EventLogConversationTimeline::new(store);
        let page = timeline
            .page_before(
                &session_id,
                None,
                PageBudget {
                    max_items: DEFAULT_PAGE_ITEMS,
                    max_bytes: MAX_PAGE_BYTES,
                },
            )
            .await
            .unwrap();

        assert!(matches!(
            page.items.as_slice(),
            [ConversationBlockDto::Recap { text, .. }] if text == "visible recap"
        ));
        assert!(!page.has_older);
    }
}
