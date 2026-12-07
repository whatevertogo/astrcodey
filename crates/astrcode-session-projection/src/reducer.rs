//! Durable session event projection.
//!
//! EventLog is the source of truth. This module validates event ordering and fans each validated
//! event out to the independent read-model components.

use std::{collections::HashSet, sync::Arc};

use astrcode_core::{
    event::{
        CustomEventAudience, DurableEvent, DurableEventPayload, Phase, SessionStarted, StoredEvent,
    },
    time::format_rfc3339,
    types::SessionId,
};
use jiff::Timestamp;

use crate::{
    PendingInput, ProjectionError, SessionExecutionState, SessionReadModel, SessionSummary, agents,
    execution, model_context, model_context::ModelContextValidationState, presentation,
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
    execution: SessionExecutionState,
    updated_at: Option<Timestamp>,
    last_seq: u64,
}

/// A validated projection update that can be applied after its events are durably appended.
///
/// The batch retains only its events. Rewrite validation clones the narrow provider-input state,
/// never the complete read model.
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
            validate_next_event_details(
                single.seq,
                &single.event,
                &model.identity.session_id,
                model.stats.last_seq,
            )?;
            validate_pending_input(single.seq, &single.payload, &model.execution.pending_inputs)?;
            match &single.payload {
                DurableEventPayload::ToolCallRequested { call_id, .. }
                    if model.execution.pending_tool_calls.contains(call_id)
                        || model
                            .model_context
                            .has_tail_unanswered_tool_call(call_id.as_str()) =>
                {
                    return Err(ProjectionError::ToolCallAlreadyPending(single.seq));
                },
                DurableEventPayload::ToolCallSettled { call_id, .. }
                    if !model.execution.pending_tool_calls.contains(call_id)
                        && !model
                            .model_context
                            .has_tail_unanswered_tool_call(call_id.as_str()) =>
                {
                    return Err(ProjectionError::UnmatchedToolCallSettlement(single.seq));
                },
                _ => {},
            }
            model_context::validate_rewrite_fingerprint(
                &single.event,
                &model.system_prompt,
                &model.model_context,
            )?;
            return Ok(Self {
                first_seq,
                events: stored_events,
            });
        }

        let mut model_context = stored_events
            .iter()
            .any(|event| {
                matches!(
                    event.payload,
                    DurableEventPayload::TranscriptRewritten { .. }
                )
            })
            .then(|| ModelContextValidationState::new(&model.system_prompt, &model.model_context));

        let mut current_seq = model.stats.last_seq;
        let mut pending_calls: Option<HashSet<&str>> = None;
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
            if let DurableEventPayload::ToolCallRequested { call_id, .. }
            | DurableEventPayload::ToolCallSettled { call_id, .. } = &event.payload
            {
                let pending = pending_calls.get_or_insert_with(|| {
                    let mut pending: HashSet<&str> = model
                        .execution
                        .pending_tool_calls
                        .iter()
                        .map(|id| id.as_str())
                        .collect();
                    pending.extend(model.model_context.tail_unanswered_call_ids());
                    pending
                });
                match &event.payload {
                    DurableEventPayload::ToolCallRequested { .. }
                        if !pending.insert(call_id.as_str()) =>
                    {
                        return Err(ProjectionError::ToolCallAlreadyPending(event.seq));
                    },
                    DurableEventPayload::ToolCallSettled { .. }
                        if !pending.remove(call_id.as_str()) =>
                    {
                        return Err(ProjectionError::UnmatchedToolCallSettlement(event.seq));
                    },
                    _ => {},
                }
            }
            if let Some(model_context) = model_context.as_mut() {
                model_context.validate_and_apply(event)?;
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
        if event.session_id != self.session_id {
            return Err(ProjectionError::SessionMismatch {
                expected: self.session_id.clone(),
                actual: event.session_id.clone(),
            });
        }

        match self.model.as_mut() {
            Some(model) => reduce(event, model),
            None => {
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
            execution: SessionExecutionState::default(),
            updated_at: None,
            last_seq: 0,
        }
    }

    pub fn apply(&mut self, event: &StoredEvent) -> Result<(), ProjectionError> {
        if event.session_id != self.session_id {
            return Err(ProjectionError::SessionMismatch {
                expected: self.session_id.clone(),
                actual: event.session_id.clone(),
            });
        }

        let Some(summary) = self.summary.as_mut() else {
            let started = validate_first_event(event)?;
            self.summary = Some(SessionSummary {
                session_id: self.session_id.clone(),
                created_at: format_rfc3339(event.timestamp),
                updated_at: String::new(),
                working_dir: started.working_dir.clone(),
                model_id: started.model_id.clone(),
                model_override: started.model_override.clone(),
                parent_session_id: started
                    .parent
                    .as_ref()
                    .map(|parent| parent.session_id.clone()),
                phase: self.execution.phase,
                latest_cursor: String::new(),
                first_user_message: None,
                source_extension: started.source_extension.clone(),
            });
            self.updated_at = Some(event.timestamp);
            self.last_seq = event.seq;
            return Ok(());
        };

        validate_next_event_details(event.seq, &event.event, &self.session_id, self.last_seq)?;
        validate_pending_input(event.seq, &event.payload, &self.execution.pending_inputs)?;
        execution::apply_event(event, &mut self.execution);
        match &event.payload {
            DurableEventPayload::ModelIdChanged { model_id } => {
                summary.model_id.clone_from(model_id);
            },
            DurableEventPayload::SessionModelConfigured { selection } => {
                summary.model_override.clone_from(selection);
                if let Some(selected) = selection {
                    summary.model_id.clone_from(&selected.model_id);
                }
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
        finalize_summary(
            &mut summary,
            self.updated_at,
            self.last_seq,
            self.execution.phase,
        );
        Ok(summary)
    }
}

fn finalize_summary(
    summary: &mut SessionSummary,
    updated_at: Option<Timestamp>,
    last_seq: u64,
    phase: Phase,
) {
    if let Some(updated_at) = updated_at {
        summary.updated_at = format_rfc3339(updated_at);
    }
    summary.latest_cursor = last_seq.to_string();
    summary.phase = phase;
}

pub fn replay(
    session_id: SessionId,
    events: &[StoredEvent],
) -> Result<SessionReadModel, ProjectionError> {
    let mut projection = SessionReadModelProjection::new(session_id);
    for event in events {
        projection.apply(event)?;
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

    model_context::apply_event(event, &mut model.system_prompt, &mut model.model_context);
    presentation::apply_event(event, &mut model.presentation);
    execution::apply_event(event, &mut model.execution);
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

/// 校验事件能否作为读模型的下一条事实，不修改读模型。
fn validate_next_event(
    seq: u64,
    event: &DurableEvent,
    model: &SessionReadModel,
) -> Result<(), ProjectionError> {
    validate_next_event_details(seq, event, &model.identity.session_id, model.stats.last_seq)?;
    validate_pending_input(seq, &event.payload, &model.execution.pending_inputs)?;
    if let DurableEventPayload::ToolCallSettled { call_id, .. } = &event.payload
        && !model.execution.pending_tool_calls.contains(call_id)
        && !model
            .model_context
            .has_tail_unanswered_tool_call(call_id.as_str())
    {
        return Err(ProjectionError::UnmatchedToolCallSettlement(seq));
    }
    if let DurableEventPayload::ToolCallRequested { call_id, .. } = &event.payload
        && model.execution.pending_tool_calls.contains(call_id)
    {
        return Err(ProjectionError::ToolCallAlreadyPending(seq));
    }
    model_context::validate_rewrite_fingerprint(event, &model.system_prompt, &model.model_context)
}

fn validate_pending_input(
    seq: u64,
    payload: &DurableEventPayload,
    pending: &[PendingInput],
) -> Result<(), ProjectionError> {
    if let Some(accepted_seq) = execution::settled_input_seq(payload)
        && !pending
            .iter()
            .any(|input| input.accepted_seq == accepted_seq)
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
    if matches!(
        &event.payload,
        DurableEventPayload::CustomEvent(event)
            if event.audience != CustomEventAudience::Session
    ) {
        return Err(ProjectionError::InvalidDurableCustomEventAudience(seq));
    }
    if let DurableEventPayload::ToolCallSettled {
        outcome, result, ..
    } = &event.payload
        && *outcome != astrcode_core::event::ToolCallOutcome::Completed
        && !result.is_error
    {
        return Err(ProjectionError::InvalidToolCallSettlement(seq));
    }
    if let DurableEventPayload::TranscriptRewritten { source_seq, .. } = &event.payload
        && *source_seq > current_seq
    {
        return Err(ProjectionError::InvalidTranscriptRewriteSource {
            source_seq: *source_seq,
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
