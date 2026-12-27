//! Durable session event projection.
//!
//! EventLog is the source of truth. This module validates event ordering and fans each validated
//! event out to the independent read-model components.

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    event::{
        AssistantAttemptOutcome, DurableEvent, DurableEventPayload, Phase, SessionStarted,
        StoredEvent,
    },
    time::format_rfc3339,
    types::{SessionId, ToolCallId, TurnId},
};
use jiff::Timestamp;

use crate::{
    ProjectionError, SessionReadModel, SessionSummary, agents, execution, model_context,
    presentation,
};

#[derive(Clone)]
pub struct SessionReadModelProjection {
    session_id: SessionId,
    model: Option<SessionReadModel>,
}

#[derive(Clone)]
pub struct SessionSummaryProjection {
    session_id: SessionId,
    summary: Option<SessionSummary>,
    phase: Phase,
    unsettled_turn_id: Option<TurnId>,
    pending_tool_calls: HashSet<ToolCallId>,
    pending_input_seqs: Vec<u64>,
    updated_at: Option<Timestamp>,
    last_seq: u64,
}

/// A validated projection update that can be applied after its events are durably appended.
///
/// The batch retains only its events without cloning the read model.
#[derive(Clone)]
pub struct PreparedProjectionBatch {
    first_seq: u64,
    events: Vec<StoredEvent>,
}

impl PreparedProjectionBatch {
    pub fn prepare(
        model: &SessionReadModel,
        events: Vec<DurableEvent>,
    ) -> Result<Self, ProjectionError> {
        if events.is_empty() {
            return Err(ProjectionError::EmptyBatch);
        }

        let first_seq = model
            .stats
            .last_seq
            .checked_add(1)
            .ok_or(ProjectionError::SequenceOverflow)?;
        let mut stored_events = Vec::with_capacity(events.len());
        for (index, event) in events.into_iter().enumerate() {
            let offset = u64::try_from(index).map_err(|_| ProjectionError::SequenceOverflow)?;
            let seq = first_seq
                .checked_add(offset)
                .ok_or(ProjectionError::SequenceOverflow)?;
            stored_events.push(StoredEvent::new(seq, event));
        }

        if let [single] = stored_events.as_slice() {
            validate_next_event(single.seq, &single.event, model)?;
            return Ok(Self {
                first_seq,
                events: stored_events,
            });
        }

        let mut current_seq = model.stats.last_seq;
        let mut tool_calls = stored_events
            .iter()
            .any(|event| {
                matches!(
                    event.payload,
                    DurableEventPayload::ToolCallRequested { .. }
                        | DurableEventPayload::ToolCallSettled { .. }
                )
            })
            .then(|| ToolCallValidationTracker::from_model(model));
        let mut pending_inputs = stored_events
            .iter()
            .any(|event| execution::settled_input_seq(&event.payload).is_some())
            .then(|| {
                model
                    .execution
                    .pending_inputs
                    .iter()
                    .map(|input| input.accepted_seq)
                    .collect::<HashSet<_>>()
            });
        for event in &stored_events {
            validate_next_event_details(
                event.seq,
                &event.event,
                &model.identity.session_id,
                current_seq,
            )?;
            if let Some(pending) = pending_inputs.as_mut() {
                if matches!(
                    &event.payload,
                    DurableEventPayload::UserInputAccepted { .. }
                ) {
                    pending.insert(event.seq);
                }
                if let Some(accepted_seq) = execution::settled_input_seq(&event.payload)
                    && !pending.remove(&accepted_seq)
                {
                    return Err(ProjectionError::InputNotPending {
                        seq: event.seq,
                        accepted_seq,
                    });
                }
            }
            if let Some(tool_calls) = tool_calls.as_ref() {
                tool_calls.validate(event)?;
            }
            if let Some(tool_calls) = tool_calls.as_mut() {
                tool_calls.apply(event);
            }
            current_seq = event.seq;
        }

        Ok(Self {
            first_seq,
            events: stored_events,
        })
    }

    pub const fn first_seq(&self) -> u64 {
        self.first_seq
    }

    pub fn events(&self) -> &[StoredEvent] {
        &self.events
    }

    pub fn apply(self, model: &mut Arc<SessionReadModel>) -> Vec<StoredEvent> {
        self.apply_to_model(Arc::make_mut(model))
    }

    pub fn apply_to_model(self, model: &mut SessionReadModel) -> Vec<StoredEvent> {
        for event in &self.events {
            apply_validated_event(event, model);
        }
        self.events
    }
}

impl SessionReadModelProjection {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            model: None,
        }
    }

    pub fn apply(&mut self, event: &StoredEvent) -> Result<(), ProjectionError> {
        match self.model.as_mut() {
            Some(model) => reduce(event, model),
            None => {
                if event.session_id != self.session_id {
                    return Err(ProjectionError::SessionMismatch {
                        expected: self.session_id.clone(),
                        actual: event.session_id.clone(),
                    });
                }
                let started = validate_first_event(event)?;
                self.model = Some(SessionReadModel::from_started(
                    self.session_id.clone(),
                    started,
                    event.timestamp,
                ));
                Ok(())
            },
        }
    }

    pub fn into_model(self) -> Result<SessionReadModel, ProjectionError> {
        self.model
            .ok_or(ProjectionError::MissingSessionStarted(self.session_id))
    }
}

impl SessionSummaryProjection {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            session_id,
            summary: None,
            phase: Phase::default(),
            unsettled_turn_id: None,
            pending_tool_calls: HashSet::new(),
            pending_input_seqs: Vec::new(),
            updated_at: None,
            last_seq: 0,
        }
    }

    pub fn apply(&mut self, event: &StoredEvent) -> Result<(), ProjectionError> {
        let Some(summary) = self.summary.as_mut() else {
            if event.session_id != self.session_id {
                return Err(ProjectionError::SessionMismatch {
                    expected: self.session_id.clone(),
                    actual: event.session_id.clone(),
                });
            }
            let started = validate_first_event(event)?;
            self.summary = Some(SessionSummary {
                session_id: self.session_id.clone(),
                created_at: format_rfc3339(event.timestamp),
                updated_at: String::new(),
                working_dir: started.working_dir.clone(),
                model_id: started.model_id.clone(),
                parent_session_id: started
                    .parent
                    .as_ref()
                    .map(|parent| parent.session_id.clone()),
                phase: self.phase,
                latest_cursor: String::new(),
                first_user_message: None,
                source_extension: started.source_extension.clone(),
            });
            self.updated_at = Some(event.timestamp);
            self.last_seq = event.seq;
            return Ok(());
        };

        validate_next_event_details(event.seq, &event.event, &self.session_id, self.last_seq)?;
        if let Some(accepted_seq) = execution::settled_input_seq(&event.payload) {
            let Some(pos) = self
                .pending_input_seqs
                .iter()
                .position(|&seq| seq == accepted_seq)
            else {
                return Err(ProjectionError::InputNotPending {
                    seq: event.seq,
                    accepted_seq,
                });
            };
            self.pending_input_seqs.swap_remove(pos);
        }
        if matches!(event.payload, DurableEventPayload::UserInputAccepted { .. }) {
            self.pending_input_seqs.push(event.seq);
        }
        execution::apply_phase_transition(
            event,
            &mut self.phase,
            &mut self.unsettled_turn_id,
            &mut self.pending_tool_calls,
        );
        match &event.payload {
            DurableEventPayload::ModelIdChanged { model_id } => {
                summary.model_id.clone_from(model_id);
            },
            DurableEventPayload::SessionModelConfigured {
                selection: Some(selected),
            } => {
                summary.model_id.clone_from(&selected.model_id);
            },
            DurableEventPayload::UserMessage { text, .. } => {
                if summary.first_user_message.is_none() {
                    summary.first_user_message = Some(text.clone());
                }
            },
            DurableEventPayload::SessionForked {
                first_user_message, ..
            } => summary.first_user_message.clone_from(first_user_message),
            _ => {},
        }
        self.updated_at = Some(event.timestamp);
        self.last_seq = event.seq;
        Ok(())
    }

    pub fn into_summary(self) -> Result<SessionSummary, ProjectionError> {
        let mut summary = self
            .summary
            .ok_or(ProjectionError::MissingSessionStarted(self.session_id))?;
        if let Some(updated_at) = self.updated_at {
            summary.updated_at = format_rfc3339(updated_at);
        }
        summary.latest_cursor = self.last_seq.to_string();
        summary.phase = self.phase;
        Ok(summary)
    }
}

pub fn replay(
    session_id: SessionId,
    events: &[StoredEvent],
) -> Result<SessionReadModel, ProjectionError> {
    let mut projection = SessionReadModelProjection::new(session_id);
    if let Some((first, rest)) = events.split_first() {
        projection.apply(first)?;
        if let Some(model) = projection.model.as_mut() {
            model.model_context.messages.reserve(rest.len() / 2);
            for event in rest {
                reduce(event, model)?;
            }
        }
    }
    projection.into_model()
}

pub fn reduce(event: &StoredEvent, model: &mut SessionReadModel) -> Result<(), ProjectionError> {
    validate_next_event(event.seq, &event.event, model)?;
    apply_validated_event(event, model);
    Ok(())
}

fn apply_validated_event(event: &StoredEvent, model: &mut SessionReadModel) {
    model.stats.last_seq = event.seq;
    model.stats.updated_at = event.timestamp;
    model.stats.event_count += 1;

    let had_pending_tools = !model.execution.pending_tool_calls.is_empty();
    model_context::apply_event(event, &mut model.system_prompt, &mut model.model_context);
    presentation::apply_event(event, &mut model.presentation);
    execution::apply_event(event, &mut model.execution);
    if had_pending_tools
        && model.execution.pending_tool_calls.is_empty()
        && matches!(event.payload, DurableEventPayload::TurnEnded { .. })
    {
        model.model_context.has_external_unanswered_tail =
            model.model_context.has_tail_unanswered_tool_calls();
    }
    agents::apply_event(event, &mut model.agent_sessions);

    match &event.payload {
        DurableEventPayload::ModelIdChanged { model_id } => {
            model.identity.model_id = model_id.clone();
        },
        DurableEventPayload::SessionModelConfigured { selection } => {
            model.identity.model_override.clone_from(selection);
            if let Some(selected) = selection {
                model.identity.model_id.clone_from(&selected.model_id);
            }
        },
        DurableEventPayload::SessionToolsConfigured { selection } => {
            model.identity.tool_selection = selection.clone();
        },
        _ => {},
    }
}

/// 在多事件批次校验中镜像 `execution.pending_tool_calls` 与 `model_context` 未结算尾窗，
/// 确保 `PreparedProjectionBatch::prepare` 与 `reduce()` / `replay()`
/// 执行完全一致的工具调用配对约束。
struct ToolCallValidationTracker {
    phase: Phase,
    unsettled_turn_id: Option<TurnId>,
    pending_tool_calls: HashSet<ToolCallId>,
    tail_unanswered_tool_calls: HashSet<String>,
    tail_coalesces_tool_call: bool,
    last_message_seq: u64,
    tail_window_start_seq: u64,
}

impl ToolCallValidationTracker {
    fn from_model(model: &SessionReadModel) -> Self {
        Self {
            phase: model.execution.phase,
            unsettled_turn_id: model.execution.unsettled_turn_id.clone(),
            pending_tool_calls: model.execution.pending_tool_calls.clone(),
            tail_unanswered_tool_calls: model
                .model_context
                .tail_unanswered_call_ids()
                .map(str::to_owned)
                .collect(),
            tail_coalesces_tool_call: model.model_context.tail_coalesces_tool_call(),
            last_message_seq: model.model_context.last_message_seq(),
            tail_window_start_seq: model.model_context.tail_tool_call_window_start_seq(),
        }
    }

    fn validate(&self, event: &StoredEvent) -> Result<(), ProjectionError> {
        validate_tool_call_event(event.seq, &event.payload, |call_id| {
            self.pending_tool_calls.contains(call_id)
                || self.tail_unanswered_tool_calls.contains(call_id.as_str())
        })
    }

    fn apply(&mut self, event: &StoredEvent) {
        execution::apply_phase_transition(
            event,
            &mut self.phase,
            &mut self.unsettled_turn_id,
            &mut self.pending_tool_calls,
        );
        match &event.payload {
            DurableEventPayload::UserMessage { .. } | DurableEventPayload::TurnAbortedContext => {
                self.tail_unanswered_tool_calls.clear();
                self.tail_coalesces_tool_call = false;
                self.last_message_seq = event.seq;
                self.tail_window_start_seq = event.seq;
            },
            DurableEventPayload::AssistantMessage { outcome, .. } => {
                self.tail_unanswered_tool_calls.clear();
                self.tail_coalesces_tool_call = *outcome == AssistantAttemptOutcome::Completed;
                self.last_message_seq = event.seq;
                self.tail_window_start_seq = event.seq;
            },
            DurableEventPayload::ToolCallRequested { call_id, .. } => {
                if !self.tail_coalesces_tool_call {
                    self.tail_unanswered_tool_calls.clear();
                }
                self.tail_unanswered_tool_calls
                    .insert(call_id.as_str().to_owned());
                self.tail_coalesces_tool_call = true;
                self.last_message_seq = event.seq;
                self.tail_window_start_seq = event.seq;
            },
            DurableEventPayload::ToolCallSettled { call_id, .. } => {
                self.tail_unanswered_tool_calls.remove(call_id.as_str());
                self.tail_coalesces_tool_call = false;
                self.last_message_seq = event.seq;
            },
            DurableEventPayload::SessionForked { messages, .. } => {
                self.tail_unanswered_tool_calls =
                    model_context::transcript_tail_unanswered_call_ids(messages)
                        .map(str::to_owned)
                        .collect();
                self.tail_coalesces_tool_call =
                    model_context::transcript_tail_coalesces_tool_call(messages);
                self.last_message_seq = if messages.is_empty() { 0 } else { event.seq };
                self.tail_window_start_seq = self.last_message_seq;
            },
            DurableEventPayload::ContextCompacted {
                replaced_through_seq,
                replacement,
                ..
            } => {
                if *replaced_through_seq >= self.last_message_seq {
                    self.tail_unanswered_tool_calls =
                        model_context::transcript_tail_unanswered_call_ids(replacement)
                            .map(str::to_owned)
                            .collect();
                    self.tail_coalesces_tool_call =
                        model_context::transcript_tail_coalesces_tool_call(replacement);
                    self.last_message_seq = if replacement.is_empty() {
                        0
                    } else {
                        *replaced_through_seq
                    };
                    self.tail_window_start_seq = self.last_message_seq;
                } else if *replaced_through_seq >= self.tail_window_start_seq {
                    self.tail_unanswered_tool_calls.clear();
                    self.tail_coalesces_tool_call = false;
                    self.tail_window_start_seq = self.last_message_seq;
                }
            },
            _ => {},
        }
    }
}

/// 校验事件能否作为读模型的下一条事实，不修改读模型。
fn validate_next_event(
    seq: u64,
    event: &DurableEvent,
    model: &SessionReadModel,
) -> Result<(), ProjectionError> {
    validate_next_event_details(seq, event, &model.identity.session_id, model.stats.last_seq)?;
    validate_pending_input(seq, &event.payload, |accepted_seq| {
        model
            .execution
            .pending_inputs
            .iter()
            .any(|input| input.accepted_seq == accepted_seq)
    })?;
    validate_tool_call_event(seq, &event.payload, |call_id| {
        model.execution.pending_tool_calls.contains(call_id)
            || (model.model_context.has_external_unanswered_tail
                && model
                    .model_context
                    .has_tail_unanswered_tool_call(call_id.as_str()))
    })
}

fn validate_tool_call_event(
    seq: u64,
    payload: &DurableEventPayload,
    is_pending: impl Fn(&ToolCallId) -> bool,
) -> Result<(), ProjectionError> {
    match payload {
        DurableEventPayload::ToolCallRequested { call_id, .. } if is_pending(call_id) => {
            Err(ProjectionError::ToolCallAlreadyPending(seq))
        },
        DurableEventPayload::ToolCallSettled { call_id, .. } if !is_pending(call_id) => {
            Err(ProjectionError::UnmatchedToolCallSettlement(seq))
        },
        _ => Ok(()),
    }
}

fn validate_pending_input(
    seq: u64,
    payload: &DurableEventPayload,
    mut has_pending: impl FnMut(u64) -> bool,
) -> Result<(), ProjectionError> {
    if let Some(accepted_seq) = execution::settled_input_seq(payload)
        && !has_pending(accepted_seq)
    {
        return Err(ProjectionError::InputNotPending { seq, accepted_seq });
    }
    Ok(())
}

fn validate_next_event_details(
    seq: u64,
    event: &DurableEvent,
    expected_session_id: &SessionId,
    current_seq: u64,
) -> Result<(), ProjectionError> {
    if event.session_id != *expected_session_id {
        return Err(ProjectionError::SessionMismatch {
            expected: expected_session_id.clone(),
            actual: event.session_id.clone(),
        });
    }
    if matches!(event.payload, DurableEventPayload::SessionStarted(_)) {
        return Err(ProjectionError::DuplicateSessionStarted(seq));
    }
    if let DurableEventPayload::ToolCallSettled {
        outcome, result, ..
    } = &event.payload
        && *outcome != astrcode_core::event::ToolCallOutcome::Completed
        && !result.is_error
    {
        return Err(ProjectionError::InvalidToolCallSettlement(seq));
    }
    if let DurableEventPayload::ContextCompacted {
        replaced_through_seq,
        ..
    } = &event.payload
        && *replaced_through_seq > current_seq
    {
        return Err(ProjectionError::InvalidCompactionSeq {
            replaced_through_seq: *replaced_through_seq,
            current_seq,
        });
    }
    if let DurableEventPayload::SessionForked {
        messages,
        input_token_anchor: Some(anchor),
        ..
    } = &event.payload
        && (anchor.covered_message_count > messages.len() || anchor.model_context_window == 0)
    {
        return Err(ProjectionError::InvalidForkInputTokenAnchor(seq));
    }
    let expected_seq = current_seq
        .checked_add(1)
        .ok_or(ProjectionError::SequenceOverflow)?;
    if seq != expected_seq {
        return Err(ProjectionError::NonContiguousSequence {
            expected: expected_seq,
            actual: seq,
        });
    }
    Ok(())
}

fn validate_first_event(event: &StoredEvent) -> Result<&SessionStarted, ProjectionError> {
    if event.seq != 0 {
        return Err(ProjectionError::InvalidFirstSequence(event.seq));
    }
    if event.turn_id.is_some() {
        return Err(ProjectionError::SessionStartedHasTurn);
    }
    let DurableEventPayload::SessionStarted(started) = &event.payload else {
        return Err(ProjectionError::InvalidFirstEvent);
    };
    Ok(started)
}

#[cfg(test)]
mod tests;
