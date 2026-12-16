use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    sync::Arc,
};

use astrcode_core::{
    event::{DurableEventPayload, StoredEvent},
    time::format_rfc3339,
    tool::{SessionAccessPair, SessionApiError, SessionOperations},
    types::SessionId,
};
use astrcode_extension_sdk::{
    host::{
        HostOperation, HostSessionProviderMessagesOutput, HostSessionSummariesOutput,
        HostSessionSummary, HostSessionTokenUsage, HostSessionTokenUsageOutput,
        HostSessionTranscript, HostSessionTranscriptMessage, internal::llm_message_to_wire,
    },
    wire::{
        ErrorPayload, WireErrorCode,
        session::{
            HostSessionEvent, HostSessionEventsPageOutput, HostSessionEventsPageRequest,
            HostSessionTargetRequest, SessionLifecycleStateDto,
        },
        session_inspect::{
            HostSessionSearchMessagesOutput, HostSessionSearchMessagesRequest,
            SessionHistorySnapshotOutput, SessionMessageContextEntryDto, SessionMessageHitDto,
            SessionMessageRoleDto, SessionSearchSourceFilterDto,
        },
    },
};
use astrcode_session_projection::session_lineage::{ParentChainWalkError, collect_parent_chain};
use astrcode_storage::{
    SessionMessageQuery, SessionMessageRole, SessionSourceFilter, StorageError,
};

use super::{SessionGroup, message_origin_dto, storage_call};
use crate::host_router::{
    HOST_INVOKE_TIMEOUT, InvokeContext, backend_unavailable, session_inspect, wire_payload,
};

const MAX_READ_EVENTS_LIMIT: usize = 500;

impl SessionGroup {
    pub(super) async fn read_events(
        &self,
        operation: HostOperation,
        request: HostSessionEventsPageRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSessionEventsPageOutput, ErrorPayload> {
        let caller_session_id = required_history_context(operation, ctx)?;
        let access = SessionAccessPair::new(caller_session_id, &request.session_id);
        authorize_history_target(ctx.session_ops.as_deref(), &access).await?;
        self.read_events_page_unchecked(operation, request).await
    }

    pub(super) async fn inspect_events_page(
        &self,
        operation: HostOperation,
        request: HostSessionEventsPageRequest,
    ) -> Result<HostSessionEventsPageOutput, ErrorPayload> {
        // Authorized upfront by `ExtensionCapability::SessionInspect` in `HostRouter::invoke_spec`.
        self.read_events_page_unchecked(operation, request).await
    }

    pub(super) async fn inspect_search_messages(
        &self,
        operation: HostOperation,
        request: HostSessionSearchMessagesRequest,
    ) -> Result<HostSessionSearchMessagesOutput, ErrorPayload> {
        // Authorized upfront by `ExtensionCapability::SessionInspect` in `HostRouter::invoke_spec`.
        let reader = self.session_reader()?;
        let source_extension = match request.source_extension {
            SessionSearchSourceFilterDto::UserOnly => SessionSourceFilter::UserOnly,
            SessionSearchSourceFilterDto::Extension { extension_id } => {
                SessionSourceFilter::Extension(extension_id)
            },
            SessionSearchSourceFilterDto::Any => SessionSourceFilter::Any,
        };
        let roles = request.roles.map(|roles| {
            roles
                .into_iter()
                .map(|r| match r {
                    SessionMessageRoleDto::User => SessionMessageRole::User,
                    SessionMessageRoleDto::Assistant => SessionMessageRole::Assistant,
                })
                .collect()
        });
        let storage_query = SessionMessageQuery {
            query: request.query,
            working_dir: request
                .working_dir
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            source_extension,
            session_ids: request
                .session_ids
                .map(|ids| ids.into_iter().map(SessionId::new).collect()),
            roles,
            time_from: request
                .time_from
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            time_to: request
                .time_to
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            limit: request.limit,
            context_window: request.context_window,
        };
        let hits = storage_call(operation, reader.search_messages(&storage_query)).await?;
        let dto_hits = hits
            .into_iter()
            .map(|hit| SessionMessageHitDto {
                session_id: hit.session_id.into_string(),
                working_dir: hit.working_dir,
                source_extension: hit.source_extension,
                seq: hit.seq,
                message_id: hit.message_id,
                role: match hit.role {
                    SessionMessageRole::User => SessionMessageRoleDto::User,
                    SessionMessageRole::Assistant => SessionMessageRoleDto::Assistant,
                },
                timestamp: hit.timestamp,
                snippet: hit.snippet,
                score: hit.score,
                context: hit
                    .context
                    .into_iter()
                    .map(|c| SessionMessageContextEntryDto {
                        seq: c.seq,
                        message_id: c.message_id,
                        role: match c.role {
                            SessionMessageRole::User => SessionMessageRoleDto::User,
                            SessionMessageRole::Assistant => SessionMessageRoleDto::Assistant,
                        },
                        timestamp: c.timestamp,
                        text_preview: c.text_preview,
                    })
                    .collect(),
            })
            .collect();
        Ok(HostSessionSearchMessagesOutput { hits: dto_hits })
    }

    async fn read_events_page_unchecked(
        &self,
        operation: HostOperation,
        request: HostSessionEventsPageRequest,
    ) -> Result<HostSessionEventsPageOutput, ErrorPayload> {
        let reader = self
            .event_reader
            .as_ref()
            .ok_or_else(|| backend_unavailable("session_read not configured"))?;
        if request.session_id.trim().is_empty() {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                "session_id must not be empty",
            ));
        }
        if !(1..=MAX_READ_EVENTS_LIMIT).contains(&request.limit) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("limit must be between 1 and {MAX_READ_EVENTS_LIMIT}"),
            ));
        }
        let session_id = SessionId::new(&request.session_id);
        let mut events = match request.cursor.as_ref() {
            Some(cursor) => {
                storage_call(
                    operation,
                    reader.replay_from_active_or_recycled_limited(
                        &session_id,
                        cursor,
                        request.limit + 1,
                    ),
                )
                .await?
            },
            None => {
                storage_call(
                    operation,
                    reader.replay_from_start_active_or_recycled_limited(
                        &session_id,
                        request.limit + 1,
                    ),
                )
                .await?
            },
        };
        let has_more = events.len() > request.limit;
        events.truncate(request.limit);
        let next_cursor = events
            .last()
            .map(|event| event.seq.to_string())
            .or(request.cursor)
            .unwrap_or_else(|| "0".into());
        let events = events
            .into_iter()
            .map(host_session_event)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(HostSessionEventsPageOutput {
            events,
            next_cursor,
            has_more,
        })
    }

    pub(super) async fn history_snapshot(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<SessionHistorySnapshotOutput, ErrorPayload> {
        let access = history_access_from_target(operation, request, ctx)?;
        let reader = self.session_reader()?;
        authorize_history_target(ctx.session_ops.as_deref(), &access).await?;

        let session_id = SessionId::new(&access.target_session_id);
        let (lifecycle, model) =
            match tokio::time::timeout(HOST_INVOKE_TIMEOUT, reader.session_read_model(&session_id))
                .await
            {
                Ok(Ok(model)) => (SessionLifecycleStateDto::Active, model),
                Ok(Err(StorageError::NotFound(_))) => (
                    SessionLifecycleStateDto::Recycled,
                    storage_call(operation, reader.recycled_session_read_model(&session_id))
                        .await?,
                ),
                Ok(Err(error)) => return Err(wire_payload(error)),
                Err(_) => {
                    return Err(ErrorPayload::new(
                        WireErrorCode::Timeout,
                        format!("{} timed out", operation.wire_name()),
                    ));
                },
            };
        Ok(SessionHistorySnapshotOutput {
            lifecycle,
            read_model: session_inspect::read_model_dto(&model),
        })
    }

    pub(super) async fn history_list(
        &self,
        operation: HostOperation,
        ctx: &InvokeContext,
    ) -> Result<HostSessionSummariesOutput, ErrorPayload> {
        let caller_session_id = required_history_context(operation, ctx)?.to_owned();
        let reader = self.session_reader()?;
        let summaries = storage_call(operation, reader.list_all_session_summaries()).await?;
        let mut parents = HashMap::with_capacity(summaries.len());
        for summary in &summaries {
            if parents
                .insert(
                    summary.session_id.clone(),
                    summary.parent_session_id.clone(),
                )
                .is_some()
            {
                return Err(ErrorPayload::new(
                    WireErrorCode::ReadFailed,
                    format!("duplicate session summary for {}", summary.session_id),
                ));
            }
        }
        let visible =
            visible_history_sessions(&SessionId::new(caller_session_id), &parents).await?;
        let mut sessions = Vec::new();
        for summary in summaries {
            if !visible.contains(&summary.session_id) {
                continue;
            }
            sessions.push(HostSessionSummary {
                session_id: summary.session_id.into_string(),
                parent_session_id: summary.parent_session_id.map(SessionId::into_string),
                source_extension: summary.source_extension,
                working_dir: summary.working_dir,
                model_id: summary.model_id,
                created_at: summary.created_at,
                updated_at: summary.updated_at,
                latest_cursor: summary.latest_cursor,
            });
        }
        Ok(HostSessionSummariesOutput { sessions })
    }

    async fn authorized_history_model(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<Arc<astrcode_session_projection::SessionReadModel>, ErrorPayload> {
        let access = history_access_from_target(operation, request, ctx)?;
        let reader = self.session_reader()?;
        authorize_history_target(ctx.session_ops.as_deref(), &access).await?;
        let session_id = SessionId::new(&access.target_session_id);
        storage_call(
            operation,
            reader.session_read_model_active_or_recycled(&session_id),
        )
        .await
    }

    pub(super) async fn history_transcript(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSessionTranscript, ErrorPayload> {
        let model = self
            .authorized_history_model(operation, request, ctx)
            .await?;
        let messages = model
            .model_context
            .messages
            .iter()
            .filter(|message| extension_visible_message(&message.message))
            .map(|message| HostSessionTranscriptMessage {
                message_id: message.message_id.as_ref().map(|id| id.as_str().to_owned()),
                message: llm_message_to_wire((*message.message).clone()),
                origin: message.origin.map(message_origin_dto),
            })
            .collect();
        Ok(HostSessionTranscript {
            session_id: model.identity.session_id.to_string(),
            messages,
        })
    }

    pub(super) async fn history_provider_messages(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSessionProviderMessagesOutput, ErrorPayload> {
        let model = self
            .authorized_history_model(operation, request, ctx)
            .await?;
        Ok(HostSessionProviderMessagesOutput {
            session_id: model.identity.session_id.to_string(),
            messages: session_inspect::provider_visible_wire_messages(&model),
        })
    }

    pub(super) async fn history_token_usage(
        &self,
        operation: HostOperation,
        request: HostSessionTargetRequest,
        ctx: &InvokeContext,
    ) -> Result<HostSessionTokenUsageOutput, ErrorPayload> {
        let access = history_access_from_target(operation, request, ctx)?;
        let reader = self
            .event_reader
            .as_ref()
            .ok_or_else(|| backend_unavailable("session event reader not configured"))?;
        authorize_history_target(ctx.session_ops.as_deref(), &access).await?;
        let session_id = SessionId::new(access.target_session_id);
        let events = storage_call(
            operation,
            reader.replay_events_active_or_recycled(&session_id),
        )
        .await?;
        let mut total_tokens = 0u64;
        let mut saw_usage = false;
        let mut model_context_window = None;
        for event in events {
            if let DurableEventPayload::TokenUsageRecorded {
                usage,
                model_context_window: window,
            } = event.event.payload
            {
                if let Some(tokens) = usage.non_cached_tokens() {
                    total_tokens = total_tokens.saturating_add(tokens);
                    saw_usage = true;
                }
                model_context_window = Some(window);
            }
        }
        Ok(HostSessionTokenUsageOutput {
            usage: saw_usage.then_some(HostSessionTokenUsage {
                total_tokens,
                model_context_window,
            }),
        })
    }
}

async fn visible_history_sessions(
    caller_session_id: &SessionId,
    parents: &HashMap<SessionId, Option<SessionId>>,
) -> Result<HashSet<SessionId>, ErrorPayload> {
    // 已确认无环的后缀无需重复遍历；新路径的环检测在 collect_parent_chain 内完成。
    let mut resolved = HashSet::with_capacity(parents.len());
    for session_id in parents.keys() {
        if resolved.contains(session_id) {
            continue;
        }
        let path = collect_parent_chain(session_id, |current: SessionId| {
            let parent = if resolved.contains(&current) {
                None
            } else {
                parents.get(&current).and_then(Option::as_ref).cloned()
            };
            async move { Ok::<Option<SessionId>, Infallible>(parent) }
        })
        .await
        .map_err(|error| match error {
            ParentChainWalkError::Cycle(cycle) => {
                ErrorPayload::new(WireErrorCode::ReadFailed, cycle.to_string())
            },
            ParentChainWalkError::Resolve(error) => match error {},
        })?;
        resolved.extend(path);
    }

    let mut children: HashMap<_, Vec<_>> = HashMap::new();
    for (session_id, parent_session_id) in parents {
        if let Some(parent_session_id) = parent_session_id {
            children
                .entry(parent_session_id)
                .or_default()
                .push(session_id);
        }
    }
    let mut visible = HashSet::new();
    let mut pending = vec![caller_session_id];
    while let Some(session_id) = pending.pop() {
        if !visible.insert((*session_id).clone()) {
            continue;
        }
        if let Some(descendants) = children.get(session_id) {
            pending.extend(descendants.iter().copied());
        }
    }
    Ok(visible)
}

fn required_history_context(
    operation: HostOperation,
    ctx: &InvokeContext,
) -> Result<&str, ErrorPayload> {
    ctx.require_extension_id()?;
    ctx.require_session_id(operation)
}

fn history_access_from_target(
    operation: HostOperation,
    request: HostSessionTargetRequest,
    ctx: &InvokeContext,
) -> Result<SessionAccessPair, ErrorPayload> {
    let caller = required_history_context(operation, ctx)?;
    Ok(SessionAccessPair::new(caller, request.target_session_id))
}

async fn authorize_history_target(
    ops: Option<&dyn SessionOperations>,
    access: &SessionAccessPair,
) -> Result<(), ErrorPayload> {
    if history_target_is_visible(ops, access).await? {
        return Ok(());
    }
    Err(ErrorPayload::new(
        WireErrorCode::PermissionDenied,
        "session history target is outside the caller session lineage",
    ))
}

async fn history_target_is_visible(
    ops: Option<&dyn SessionOperations>,
    access: &SessionAccessPair,
) -> Result<bool, ErrorPayload> {
    if access.caller_session_id == access.target_session_id {
        return Ok(true);
    }
    let Some(ops) = ops else {
        return Ok(false);
    };
    match ops.session_state(access.as_access()).await {
        Ok(_) => Ok(true),
        Err(SessionApiError::PermissionDenied(_) | SessionApiError::NotFound(_)) => Ok(false),
        Err(error) => Err(wire_payload(error)),
    }
}

fn extension_visible_message(message: &astrcode_core::llm::LlmMessage) -> bool {
    !astrcode_core::compaction::is_compact_summary_message(message)
}

fn host_session_event(stored: StoredEvent) -> Result<HostSessionEvent, ErrorPayload> {
    let StoredEvent { seq, event, .. } = stored;
    let timestamp = format_rfc3339(event.timestamp);
    let payload = serde_json::to_value(event.payload).map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::SerializationFailed,
            format!("failed to serialize session event payload: {error}"),
        )
    })?;
    Ok(HostSessionEvent {
        seq,
        id: event.id.into_string(),
        session_id: event.session_id.into_string(),
        turn_id: event.turn_id.map(|turn_id| turn_id.into_string()),
        timestamp,
        payload,
    })
}
