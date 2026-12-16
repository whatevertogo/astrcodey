//! 并发安全的 session-scoped 命令服务。
//!
//! 显式携带 [`SessionId`] 的传输层请求直接调用本服务，不经过保存交互式
//! focus/model-selection 状态的全局 command actor。

use std::{collections::HashSet, sync::Arc, time::Duration};

use astrcode_context::ContextSnapshot;
use astrcode_core::{
    config::ModelSelection,
    event::{CompactionOutcome, DurableEventPayload, LiveEventPayload},
    hooks::LifecycleEvent,
    llm,
    permission::ApprovalDecision,
    tool::SessionToolSelection,
    types::{SessionId, ToolCallId},
    user_input::UserInput,
};
use astrcode_extension_sdk::extension::{
    CommandAvailability, CommandCompletions, ExtensionCommandResult, ExtensionError,
    internal::RuntimeHookCallContext,
};
use astrcode_extensions::runner::ResolvedSlashCommand;
use astrcode_session::{
    ToolApprovalResolveError,
    compaction::{ManualCompactionOutcome, compact_manual_session},
};
use astrcode_session_projection::{SessionIdentity, SessionReadModel, SessionSummary};
use parking_lot::Mutex;

use crate::{
    attachment_preparation::normalize_image_attachments,
    bootstrap::ServerRuntime,
    config_manager::ConfigUpdateError,
    delivery_gates::SessionOperationGuard,
    runtime_event_bus::RuntimeEventBus,
    session_command_contract::{
        AvailableModelsSnapshot, CommandInvocation, CommandList, HOST_SESSION_COMMAND_PRIORITY,
        HandlerError, InteractiveCommandSurface, KeybindingSummary, ParsedSlashCommand,
        PromptSubmission, SessionCommandEntry, SessionCommandSource, SlashCommandSummary,
        TrackedPromptSubmission, parse_slash_command,
    },
    turn_scheduler::{DeliveryOutcome, InputDelivery, TurnScheduler},
};

const RECAP_PROMPT: &str = "The user stepped away and is coming back. Write exactly 1-3 short \
                            summary. Start by stating the high-level task — what they are \
                            building or debugging, not implementation details. Next: the concrete \
                            next step. \nSkip status reports and commit recaps.";
const MIN_SESSION_LLM_COMMAND_TIMEOUT_SECS: u64 = 1;
const MAX_SESSION_LLM_COMMAND_TIMEOUT_SECS: u64 = 180;

#[derive(Clone)]
pub struct SessionCommandService {
    runtime: Arc<ServerRuntime>,
    active_recaps: Arc<Mutex<HashSet<SessionId>>>,
}

struct RecapFlightGuard {
    active_recaps: Arc<Mutex<HashSet<SessionId>>>,
    session_id: SessionId,
}

impl Drop for RecapFlightGuard {
    fn drop(&mut self) {
        self.active_recaps.lock().remove(&self.session_id);
    }
}

enum CommandDispatch {
    Completed(CommandInvocation),
    StartTurn {
        operation: SessionOperationGuard,
        input: UserInput,
    },
}

enum SlashDispatchAttempt {
    Dispatched(CommandDispatch),
    NotACommand(SessionOperationGuard),
}

#[derive(Clone, Copy)]
enum BuiltinSessionCommand {
    Compact,
    Recap,
}

impl BuiltinSessionCommand {
    const ALL: [Self; 2] = [Self::Compact, Self::Recap];

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "compact" => Some(Self::Compact),
            "recap" => Some(Self::Recap),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Recap => "recap",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Compact => "Compact the current session context",
            Self::Recap => "Show a brief recap of the conversation",
        }
    }

    fn to_entry(self) -> SessionCommandEntry {
        SessionCommandEntry {
            name: self.name().to_owned(),
            source: SessionCommandSource::Host,
            description: self.description().to_owned(),
            args_schema: None,
            requires_idle: true,
            argument_completions: false,
            priority: HOST_SESSION_COMMAND_PRIORITY,
            availability: CommandAvailability::AllTransports,
        }
    }
}

enum ResolvedEffectiveCommand {
    Builtin(BuiltinSessionCommand),
    Extension(ResolvedSlashCommand),
}

#[derive(Clone, Copy)]
enum CommandTransport {
    NonInteractive,
    Interactive,
}

impl SessionCommandService {
    pub fn new(runtime: Arc<ServerRuntime>) -> Self {
        Self {
            runtime,
            active_recaps: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn scheduler(&self) -> &Arc<TurnScheduler> {
        self.runtime.scheduler()
    }

    fn event_bus(&self) -> &Arc<RuntimeEventBus> {
        self.runtime.session_manager().event_bus()
    }

    fn try_enter_recap(&self, session_id: &SessionId) -> Result<RecapFlightGuard, HandlerError> {
        if !self.active_recaps.lock().insert(session_id.clone()) {
            return Err(HandlerError::InvalidRequest(
                "A recap is already in progress".into(),
            ));
        }
        Ok(RecapFlightGuard {
            active_recaps: Arc::clone(&self.active_recaps),
            session_id: session_id.clone(),
        })
    }

    fn session_llm_command_timeout(&self) -> Duration {
        let configured = self
            .runtime
            .config_manager()
            .read_effective()
            .llm
            .read_timeout_secs;
        let secs = if configured == 0 {
            astrcode_core::config::defaults::DEFAULT_LLM_READ_TIMEOUT_SECS
        } else {
            configured.clamp(
                MIN_SESSION_LLM_COMMAND_TIMEOUT_SECS,
                MAX_SESSION_LLM_COMMAND_TIMEOUT_SECS,
            )
        };
        Duration::from_secs(secs)
    }

    fn resolve_session_llm(
        &self,
        identity: &SessionIdentity,
    ) -> Result<(Arc<dyn llm::LlmProvider>, ModelSelection), HandlerError> {
        if let Some(override_ref) = &identity.model_override {
            return self
                .runtime
                .runtime_services()
                .live_model_resolver()
                .resolve(&override_ref.profile_name, &override_ref.model_id)
                .map_err(|error| {
                    HandlerError::InvalidRequest(format!(
                        "failed to resolve session model override {}/{}: {error}",
                        override_ref.profile_name, override_ref.model_id
                    ))
                });
        }
        let llm = self.runtime.runtime_services().llm();
        let info = self
            .runtime
            .config_manager()
            .session_model_info(None, &identity.model_id);
        let selection = ModelSelection {
            profile_name: info.profile_name,
            model: info.model_id,
            provider_kind: info.provider_kind,
        };
        Ok((llm, selection))
    }

    pub async fn create_session(
        &self,
        working_dir: String,
        tool_selection: Option<SessionToolSelection>,
    ) -> Result<SessionId, HandlerError> {
        tracing::info!(%working_dir, "creating session");
        let session = self
            .runtime
            .session_manager()
            .create_with_tool_selection(&working_dir, tool_selection.as_ref())
            .await?;
        let session_id = session.id().clone();
        tracing::info!(%session_id, "session fully initialized");
        Ok(session_id)
    }

    async fn try_dispatch_slash_command(
        &self,
        operation: SessionOperationGuard,
        text: &str,
        transport: CommandTransport,
    ) -> Result<SlashDispatchAttempt, HandlerError> {
        let Some(command) = parse_slash_command(text).filter(ParsedSlashCommand::has_name) else {
            return Ok(SlashDispatchAttempt::NotACommand(operation));
        };
        let command = normalize_command(command)?;
        let context = self.command_context(operation.session_id()).await?;
        let Some(resolved) = self
            .resolve_effective_command(&context.working_dir().to_string_lossy(), &command.name)
            .await
        else {
            // 未注册的斜杠命令按普通文本透传给模型；只有显式命令端点保留报错。
            return Ok(SlashDispatchAttempt::NotACommand(operation));
        };
        self.dispatch_resolved_command_in_operation(
            operation, command, resolved, context, transport, true,
        )
        .await
    }

    async fn submit_with_policy(
        &self,
        session_id: SessionId,
        input: UserInput,
        transport: CommandTransport,
        delivery: InputDelivery,
    ) -> Result<CommandInvocation, HandlerError> {
        let input = prepare_input(input).await?;
        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        // Inputs with attachments bypass bare slash-command dispatch so attachments are never
        // silently dropped.
        let operation = if input.attachments.is_empty() {
            match self
                .try_dispatch_slash_command(operation, &input.text, transport)
                .await?
            {
                SlashDispatchAttempt::Dispatched(dispatch) => {
                    return self.finish_command_dispatch(dispatch).await;
                },
                SlashDispatchAttempt::NotACommand(operation) => operation,
            }
        } else {
            operation
        };

        let outcome = self
            .scheduler()
            .deliver_input_in_operation(operation, input, delivery)
            .await?;
        Ok(delivery_to_invocation(outcome))
    }

    pub async fn submit_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<PromptSubmission, HandlerError> {
        self.submit_with_policy(
            session_id,
            input,
            CommandTransport::NonInteractive,
            InputDelivery::QueueIfRunningElseStart,
        )
        .await
        .map(CommandInvocation::into_prompt_submission)
    }

    /// Interactive transport input submission (e.g. TUI): admits interactive-only
    /// extension commands and injects into a running turn when active.
    pub async fn submit_interactive_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<CommandInvocation, HandlerError> {
        self.submit_with_policy(
            session_id,
            input,
            CommandTransport::Interactive,
            InputDelivery::InjectIfRunningElseStart,
        )
        .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, HandlerError> {
        self.runtime
            .session_manager()
            .list_summaries()
            .await
            .map_err(HandlerError::from)
    }

    pub async fn resume_session(
        &self,
        session_id: &SessionId,
    ) -> Result<Arc<SessionReadModel>, HandlerError> {
        let _ = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        self.scheduler().repair_stale(session_id).await?;
        let state = self
            .runtime
            .session_manager()
            .read_model(session_id)
            .await?;
        self.event_bus().send_session_resumed(Arc::clone(&state));
        Ok(state)
    }

    /// Generate a short 1-3 sentence recap for an idle session without creating a turn.
    pub async fn recap_session(
        &self,
        session_id: &SessionId,
        source: &str,
    ) -> Result<String, HandlerError> {
        let operation = self.scheduler().begin_session_operation(session_id).await?;
        self.recap_session_in_operation(operation, source).await
    }

    async fn recap_session_in_operation(
        &self,
        operation: SessionOperationGuard,
        source: &str,
    ) -> Result<String, HandlerError> {
        let session_id = operation.session_id().clone();
        if self.scheduler().has_active_turn(&session_id) {
            return Err(HandlerError::TurnAlreadyRunning);
        }
        let _recap_flight = self.try_enter_recap(&session_id)?;

        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        let state = session.read_model().await.map_err(HandlerError::Session)?;

        if state.model_context.messages.is_empty() {
            return Err(HandlerError::InvalidRequest("Nothing to recap yet".into()));
        }

        let captured_message_count = state.model_context.messages.len();
        let captured_last_message_seq = state
            .model_context
            .messages
            .last()
            .map(|message| message.updated_seq);
        let (llm, _) = self.resolve_session_llm(&state.identity)?;

        let snapshot = ContextSnapshot::from_shared_transcript(
            state.stats.last_seq,
            state.system_prompt.text.clone(),
            state
                .model_context
                .messages
                .iter()
                .map(|message| astrcode_core::llm::SharedTranscriptMessage {
                    message_id: message.message_id.clone(),
                    message: Arc::clone(&message.message),
                    origin: message.origin,
                })
                .collect(),
        );
        let mut transcript = snapshot.messages().to_vec();
        transcript.push(Arc::new(astrcode_core::llm::LlmMessage::user(RECAP_PROMPT)));
        let messages = snapshot.request_messages(transcript);

        // Release `SessionOperationGuard` before LLM network I/O so abort, delete,
        // shutdown, and other session operations cannot block on an external provider.
        drop(state);
        drop(operation);

        let shutdown = self.runtime.shutdown_token().clone();
        let timeout = self.session_llm_command_timeout();
        let text = tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                return Err(HandlerError::SessionClose(
                    "recap cancelled because runtime is shutting down".into(),
                ));
            },
            result = tokio::time::timeout(timeout, async {
                let rx = llm
                    .generate_request(astrcode_core::llm::LlmRequest::new(messages, vec![]))
                    .await
                    .map_err(HandlerError::Llm)?;
                llm::collect_stream_text(rx)
                    .await
                    .map_err(|error| HandlerError::InvalidRequest(error.to_string()))
            }) => match result {
                Ok(text) => text?,
                Err(_) => {
                    return Err(HandlerError::InvalidRequest(format!(
                        "recap timed out after {}s",
                        timeout.as_secs()
                    )));
                },
            },
        };
        let text = strip_dsml_tags(&text);

        let _commit_operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        if self.scheduler().has_active_turn(&session_id) {
            return Err(HandlerError::TurnAlreadyRunning);
        }
        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        let current_state = session.read_model().await.map_err(HandlerError::Session)?;
        let transcript_changed = current_state.model_context.messages.len()
            != captured_message_count
            || current_state
                .model_context
                .messages
                .last()
                .map(|message| message.updated_seq)
                != captured_last_message_seq;
        if transcript_changed {
            return Err(HandlerError::InvalidRequest(
                "Session transcript changed while generating recap".into(),
            ));
        }

        session
            .emit_durable(
                None,
                DurableEventPayload::RecapGenerated {
                    text: text.clone(),
                    source: source.into(),
                },
            )
            .await
            .map_err(HandlerError::Session)?;

        if let Err(error) = session.emit_lifecycle(LifecycleEvent::PostRecap).await {
            tracing::warn!(%error, "PostRecap hook failed");
        }

        Ok(text)
    }

    pub fn available_models(&self) -> Result<AvailableModelsSnapshot, HandlerError> {
        let config = self.runtime.config_manager().raw_config_snapshot();
        let mut models: Vec<String> = config
            .profiles
            .iter()
            .flat_map(|profile| {
                profile
                    .models
                    .iter()
                    .map(|model| format!("{}/{}", profile.name, model.id))
            })
            .collect();
        if models.is_empty() {
            return Err(HandlerError::InvalidRequest("No models configured".into()));
        }
        let active = format!("{}/{}", config.active_profile, config.active_model);
        if let Some(position) = models.iter().position(|model| model == &active) {
            models.remove(position);
            models.insert(0, active);
        }
        Ok(AvailableModelsSnapshot {
            active_profile: config.active_profile.clone(),
            active_model: config.active_model.clone(),
            models,
        })
    }

    pub async fn set_global_default_model(
        &self,
        profile: &str,
        model: &str,
    ) -> Result<(), HandlerError> {
        self.runtime
            .config_manager()
            .update_and_save(|candidate| {
                validate_profile_model(candidate, profile, model)?;
                candidate.active_profile = profile.to_string();
                candidate.active_model = model.to_string();
                Ok(())
            })
            .await
            .map_err(|error| match error {
                ConfigUpdateError::Mutation(error) => error,
                ConfigUpdateError::Resolve(error) => {
                    HandlerError::InvalidRequest(format!("Invalid model selection: {error}"))
                },
                ConfigUpdateError::Provider(error) => {
                    HandlerError::InvalidRequest(format!("Failed to build model provider: {error}"))
                },
                ConfigUpdateError::ExtensionValidation(error) => HandlerError::InvalidRequest(
                    format!("Invalid extension configuration: {error}"),
                ),
                ConfigUpdateError::ExtensionCandidate(error) => HandlerError::InvalidRequest(
                    format!("Failed to prepare extension generation: {error}"),
                ),
                ConfigUpdateError::Store(error) => {
                    HandlerError::InvalidRequest(format!("Failed to write config: {error}"))
                },
                ConfigUpdateError::Transaction(error) => {
                    HandlerError::ConfigPublication(error.to_string())
                },
            })
    }

    pub async fn interactive_command_surface(
        &self,
        working_dir: &str,
    ) -> InteractiveCommandSurface {
        let list = self.command_list_for_working_dir(working_dir, true).await;
        InteractiveCommandSurface {
            commands: list
                .commands
                .into_iter()
                .map(|command| SlashCommandSummary {
                    name: command.name,
                    description: command.description,
                    needs_argument: command.args_schema.is_some(),
                })
                .collect(),
            keybindings: list
                .keybindings
                .into_iter()
                .map(|binding| KeybindingSummary {
                    key: binding.key,
                    command: binding.command,
                    arguments: binding.arguments,
                })
                .collect(),
        }
    }

    pub async fn configure_tools(
        &self,
        session_id: SessionId,
        selection: SessionToolSelection,
    ) -> Result<SessionToolSelection, HandlerError> {
        self.runtime
            .session_manager()
            .configure_session_tools(&session_id, selection)
            .await
            .map_err(HandlerError::from)
    }

    pub async fn configure_session_model(
        &self,
        session_id: &SessionId,
        target: astrcode_core::config::SessionModelTarget,
    ) -> Result<crate::config_manager::SessionModelInfo, HandlerError> {
        self.runtime
            .session_manager()
            .configure_session_model(session_id, target)
            .await?;
        let state = self
            .runtime
            .session_manager()
            .read_model(session_id)
            .await?;
        Ok(self.runtime.config_manager().session_model_info(
            state.identity.model_override.as_ref(),
            &state.identity.model_id,
        ))
    }

    pub async fn resolve_tool_approval(
        &self,
        session_id: &SessionId,
        call_id: &str,
        decision: ApprovalDecision,
    ) -> Result<bool, HandlerError> {
        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        match session
            .runtime()
            .resolve_tool_approval(&ToolCallId::from(call_id), decision)
        {
            Ok(()) => Ok(true),
            Err(ToolApprovalResolveError::NotPending { .. }) => Ok(false),
            Err(error @ ToolApprovalResolveError::ReceiverDropped { .. }) => {
                Err(HandlerError::ApprovalUnavailable(error.to_string()))
            },
        }
    }

    pub async fn submit_input_with_completion(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<TrackedPromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;
        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;

        let operation = if input.attachments.is_empty() {
            match self
                .try_dispatch_slash_command(
                    operation,
                    &input.text,
                    CommandTransport::NonInteractive,
                )
                .await?
            {
                SlashDispatchAttempt::Dispatched(dispatch) => match dispatch {
                    CommandDispatch::Completed(CommandInvocation::Display {
                        content,
                        is_error,
                    }) => {
                        return Ok(TrackedPromptSubmission::Handled {
                            message: content,
                            is_error,
                        });
                    },
                    CommandDispatch::Completed(CommandInvocation::Handled { message }) => {
                        return Ok(TrackedPromptSubmission::Handled {
                            message,
                            is_error: false,
                        });
                    },
                    CommandDispatch::Completed(CommandInvocation::Started { .. }) => {
                        return Err(HandlerError::InvalidRequest(
                            "command unexpectedly returned Started without turn payload".into(),
                        ));
                    },
                    CommandDispatch::StartTurn {
                        operation,
                        input: command_input,
                    } => {
                        let (turn_id, completion) = self
                            .scheduler()
                            .start_tracked_with_completion_in_operation(operation, command_input)
                            .await?;
                        return Ok(TrackedPromptSubmission::Started {
                            turn_id,
                            completion,
                        });
                    },
                },
                SlashDispatchAttempt::NotACommand(operation) => operation,
            }
        } else {
            operation
        };

        let (turn_id, completion) = self
            .scheduler()
            .start_tracked_with_completion_in_operation(operation, input)
            .await?;
        Ok(TrackedPromptSubmission::Started {
            turn_id,
            completion,
        })
    }

    pub async fn inject_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<PromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;
        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        match self
            .scheduler()
            .deliver_input_in_operation(operation, input, InputDelivery::InjectOnly)
            .await?
        {
            DeliveryOutcome::Injected { .. } => Ok(PromptSubmission::Handled {
                message: "injected into active turn".into(),
            }),
            DeliveryOutcome::Started { .. } | DeliveryOutcome::Queued { .. } => Err(
                HandlerError::InvalidRequest("inject delivery unexpectedly enqueued input".into()),
            ),
        }
    }

    pub async fn compact_session(
        &self,
        session_id: &SessionId,
        keep_recent_turns: Option<usize>,
    ) -> Result<ManualCompactionOutcome, HandlerError> {
        let operation = self.scheduler().begin_session_operation(session_id).await?;
        self.compact_session_in_operation(operation, keep_recent_turns)
            .await
    }

    async fn compact_session_in_operation(
        &self,
        operation: SessionOperationGuard,
        keep_recent_turns: Option<usize>,
    ) -> Result<ManualCompactionOutcome, HandlerError> {
        let session_id = operation.session_id().clone();
        if self.scheduler().has_active_turn(&session_id) {
            return Err(HandlerError::CompactBlocked);
        }

        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        let shutdown = self.runtime.shutdown_token().clone();
        let timeout = self.session_llm_command_timeout();
        // `compact_manual_session` requires holding `operation` while persisting the compaction
        // boundary; link shutdown cancellation and a bounded timeout so the guard can never stall.
        let outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                let reason = "compaction cancelled because runtime is shutting down".to_owned();
                session.emit_live(
                    None,
                    LiveEventPayload::CompactionEnded {
                        outcome: CompactionOutcome::Failed {
                            reason: reason.clone(),
                        },
                    },
                );
                return Err(HandlerError::SessionClose(reason));
            },
            result = tokio::time::timeout(
                timeout,
                compact_manual_session(&session, keep_recent_turns),
            ) => match result {
                Ok(outcome) => outcome.map_err(HandlerError::Session)?,
                Err(_) => {
                    let reason = format!("compaction timed out after {}s", timeout.as_secs());
                    session.emit_live(
                        None,
                        LiveEventPayload::CompactionEnded {
                            outcome: CompactionOutcome::Failed {
                                reason: reason.clone(),
                            },
                        },
                    );
                    return Err(HandlerError::InvalidRequest(reason));
                },
            },
        };
        let resumed_state = if matches!(outcome, ManualCompactionOutcome::Compacted { .. }) {
            Some(session.read_model().await.map_err(HandlerError::Session)?)
        } else {
            None
        };
        drop(operation);
        if let Some(state) = resumed_state {
            self.event_bus().send_session_resumed(state);
        }
        Ok(outcome)
    }

    pub async fn abort_session(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        self.scheduler()
            .abort(session_id)
            .await
            .map(|_| ())
            .map_err(HandlerError::from)
    }

    pub async fn delete_session(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        self.scheduler()
            .delete_session(session_id)
            .await
            .map_err(HandlerError::from)
    }

    pub async fn delete_project(&self, working_dir: &str) -> Result<usize, HandlerError> {
        let catalog = self
            .runtime
            .session_manager()
            .query_catalog(&astrcode_storage::SessionQuery {
                working_dir: Some(working_dir.to_owned()),
                ..astrcode_storage::SessionQuery::default()
            })
            .await?;
        let mut deleted_count = 0;
        for summary in catalog.summaries {
            match self.delete_session(&summary.session_id).await {
                Ok(()) => deleted_count += 1,
                Err(error) => tracing::warn!(
                    session_id = %summary.session_id,
                    %error,
                    "failed to delete session while deleting project"
                ),
            }
        }
        let project_key =
            astrcode_core::types::project_key_from_path(std::path::Path::new(working_dir));
        if let Err(error) = astrcode_session::emit_project_deleted(
            self.runtime.runtime_services(),
            working_dir,
            &project_key,
        )
        .await
        {
            tracing::warn!(
                working_dir,
                project_key,
                %error,
                "failed to emit ProjectDeleted lifecycle hook"
            );
        }
        Ok(deleted_count)
    }

    pub async fn fork_session(
        &self,
        source_id: SessionId,
        at_cursor: Option<String>,
    ) -> Result<SessionId, HandlerError> {
        let session = self
            .runtime
            .session_manager()
            .fork(&source_id, at_cursor.as_ref(), None)
            .await?;
        let new_session_id = session.id().clone();
        let state = self
            .runtime
            .session_manager()
            .read_model(&new_session_id)
            .await?;
        self.event_bus().send_session_resumed(state);
        tracing::info!(
            source_session_id = %source_id,
            %new_session_id,
            "session forked"
        );
        Ok(new_session_id)
    }

    pub async fn invoke_interactive_command(
        &self,
        session_id: SessionId,
        command: ParsedSlashCommand,
    ) -> Result<CommandInvocation, HandlerError> {
        self.invoke_command(session_id, command, CommandTransport::Interactive)
            .await
    }

    async fn invoke_command(
        &self,
        session_id: SessionId,
        command: ParsedSlashCommand,
        transport: CommandTransport,
    ) -> Result<CommandInvocation, HandlerError> {
        let command = normalize_command(command)?;
        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        let context = self.command_context(operation.session_id()).await?;
        let resolved = self
            .resolve_effective_command(&context.working_dir().to_string_lossy(), &command.name)
            .await
            .ok_or_else(|| HandlerError::UnknownCommand(command.name.clone()))?;
        match self
            .dispatch_resolved_command_in_operation(
                operation, command, resolved, context, transport, false,
            )
            .await?
        {
            SlashDispatchAttempt::Dispatched(dispatch) => {
                self.finish_command_dispatch(dispatch).await
            },
            SlashDispatchAttempt::NotACommand(_) => {
                Err(HandlerError::UnknownCommand(String::new()))
            },
        }
    }

    async fn dispatch_resolved_command_in_operation(
        &self,
        operation: SessionOperationGuard,
        command: ParsedSlashCommand,
        resolved: ResolvedEffectiveCommand,
        context: RuntimeHookCallContext,
        transport: CommandTransport,
        allow_unknown_fallthrough: bool,
    ) -> Result<SlashDispatchAttempt, HandlerError> {
        let session_id = operation.session_id().clone();
        match resolved {
            ResolvedEffectiveCommand::Builtin(builtin) => {
                if self.session_is_busy(&session_id).await? {
                    return match builtin {
                        BuiltinSessionCommand::Compact => Err(HandlerError::CompactBlocked),
                        BuiltinSessionCommand::Recap => Err(HandlerError::TurnAlreadyRunning),
                    };
                }
                self.dispatch_builtin_command(operation, builtin, &command.arguments)
                    .await
                    .map(SlashDispatchAttempt::Dispatched)
            },
            ResolvedEffectiveCommand::Extension(resolved) => {
                admit_resolved_command(&resolved, transport)?;
                if resolved.command.requires_idle && self.session_is_busy(&session_id).await? {
                    return Err(HandlerError::TurnAlreadyRunning);
                }
                match self
                    .runtime
                    .extension_runner()
                    .invoke_resolved_command_typed(&resolved, &command.arguments, &context)
                    .await
                {
                    Ok(ExtensionCommandResult::Display { content, is_error }) => {
                        drop(operation);
                        self.event_bus().send_extension_command_result(
                            command.name,
                            content.clone(),
                            is_error,
                        );
                        Ok(SlashDispatchAttempt::Dispatched(
                            CommandDispatch::Completed(CommandInvocation::Display {
                                content,
                                is_error,
                            }),
                        ))
                    },
                    Ok(ExtensionCommandResult::Handled { message }) => {
                        drop(operation);
                        Ok(SlashDispatchAttempt::Dispatched(
                            CommandDispatch::Completed(CommandInvocation::Handled { message }),
                        ))
                    },
                    Ok(ExtensionCommandResult::StartTurn { instructions }) => {
                        let user_text = if instructions.trim().is_empty() {
                            visible_command_text(&command)
                        } else {
                            instructions
                        };
                        Ok(SlashDispatchAttempt::Dispatched(
                            CommandDispatch::StartTurn {
                                operation,
                                input: UserInput::text_only(user_text),
                            },
                        ))
                    },
                    Err(ExtensionError::NotFound(_)) if allow_unknown_fallthrough => {
                        Ok(SlashDispatchAttempt::NotACommand(operation))
                    },
                    Err(ExtensionError::NotFound(name)) => Err(HandlerError::UnknownCommand(
                        name.trim_start_matches('/').to_string(),
                    )),
                    Err(ExtensionError::InvalidInput { message, .. }) => {
                        Err(HandlerError::InvalidRequest(message))
                    },
                    Err(error) => Err(HandlerError::Extension(error)),
                }
            },
        }
    }

    async fn resolve_effective_command(
        &self,
        working_dir: &str,
        command_name: &str,
    ) -> Option<ResolvedEffectiveCommand> {
        let extension = self
            .runtime
            .extension_runner()
            .resolve_commands_for_typed(working_dir)
            .await
            .into_iter()
            .find(|resolved| resolved.command.name == command_name);
        match (BuiltinSessionCommand::from_name(command_name), extension) {
            (Some(builtin), Some(ext)) => {
                if ext.command.priority > HOST_SESSION_COMMAND_PRIORITY {
                    Some(ResolvedEffectiveCommand::Extension(ext))
                } else {
                    Some(ResolvedEffectiveCommand::Builtin(builtin))
                }
            },
            (Some(builtin), None) => Some(ResolvedEffectiveCommand::Builtin(builtin)),
            (None, Some(ext)) => Some(ResolvedEffectiveCommand::Extension(ext)),
            (None, None) => None,
        }
    }

    async fn dispatch_builtin_command(
        &self,
        operation: SessionOperationGuard,
        builtin: BuiltinSessionCommand,
        arguments: &str,
    ) -> Result<CommandDispatch, HandlerError> {
        match builtin {
            BuiltinSessionCommand::Compact => {
                let argument = arguments.trim();
                let keep_recent_turns = if argument.is_empty() {
                    None
                } else {
                    Some(argument.parse::<usize>().map_err(|_| {
                        HandlerError::InvalidRequest(
                            "compact expects an optional non-negative integer".into(),
                        )
                    })?)
                };
                let invocation = match self
                    .compact_session_in_operation(operation, keep_recent_turns)
                    .await?
                {
                    ManualCompactionOutcome::Compacted { messages_removed } => {
                        CommandInvocation::Handled {
                            message: format!(
                                "compact completed; {messages_removed} messages removed"
                            ),
                        }
                    },
                    ManualCompactionOutcome::Skipped { message } => {
                        CommandInvocation::Handled { message }
                    },
                };
                Ok(CommandDispatch::Completed(invocation))
            },
            BuiltinSessionCommand::Recap => {
                if !arguments.trim().is_empty() {
                    return Err(HandlerError::InvalidRequest(
                        "recap does not accept arguments".into(),
                    ));
                }
                let text = self.recap_session_in_operation(operation, "manual").await?;
                Ok(CommandDispatch::Completed(CommandInvocation::Handled {
                    message: text,
                }))
            },
        }
    }

    async fn finish_command_dispatch(
        &self,
        command: CommandDispatch,
    ) -> Result<CommandInvocation, HandlerError> {
        let (operation, input) = match command {
            CommandDispatch::Completed(invocation) => return Ok(invocation),
            CommandDispatch::StartTurn { operation, input } => (operation, input),
        };
        match self
            .scheduler()
            .deliver_input_in_operation(operation, input, InputDelivery::StartNew)
            .await?
        {
            DeliveryOutcome::Started { turn_id } => Ok(CommandInvocation::Started { turn_id }),
            DeliveryOutcome::Injected { .. } | DeliveryOutcome::Queued { .. } => Err(
                HandlerError::InvalidRequest("command start returned a non-started outcome".into()),
            ),
        }
    }

    pub async fn invoke_named_command(
        &self,
        session_id: SessionId,
        command_name: String,
        arguments: String,
    ) -> Result<CommandInvocation, HandlerError> {
        self.invoke_command(
            session_id,
            ParsedSlashCommand {
                name: command_name,
                arguments,
            },
            CommandTransport::NonInteractive,
        )
        .await
    }

    pub async fn complete_command(
        &self,
        session_id: SessionId,
        command_name: String,
        argument: String,
        cursor: Option<usize>,
    ) -> Result<CommandCompletions, HandlerError> {
        let command_name = normalize_command_name(&command_name);
        if command_name.is_empty() {
            return Err(HandlerError::InvalidRequest(
                "command must not be empty".into(),
            ));
        }
        let context = self.command_context(&session_id).await?;
        let resolved = self
            .resolve_effective_command(&context.working_dir().to_string_lossy(), &command_name)
            .await
            .ok_or_else(|| HandlerError::UnknownCommand(command_name.clone()))?;
        let ResolvedEffectiveCommand::Extension(resolved) = resolved else {
            return Ok(CommandCompletions::default());
        };
        admit_resolved_command(&resolved, CommandTransport::NonInteractive)?;
        if !resolved.command.argument_completions {
            return Ok(CommandCompletions::default());
        }

        let cursor = cursor.unwrap_or_else(|| argument.chars().count());
        self.runtime
            .extension_runner()
            .complete_resolved_command_typed(&resolved, &argument, cursor, &context)
            .await
            .map_err(HandlerError::Extension)
    }

    pub async fn command_list(
        &self,
        session_id: &SessionId,
        include_interactive: bool,
    ) -> Result<CommandList, HandlerError> {
        let state = self
            .runtime
            .session_manager()
            .read_model(session_id)
            .await?;
        Ok(self
            .command_list_for_working_dir(&state.identity.working_dir, include_interactive)
            .await)
    }

    pub async fn command_list_for_working_dir(
        &self,
        working_dir: &str,
        include_interactive: bool,
    ) -> CommandList {
        let extension_surface = self
            .runtime
            .extension_runner()
            .resolve_command_surface(working_dir)
            .await;
        let transport = if include_interactive {
            CommandTransport::Interactive
        } else {
            CommandTransport::NonInteractive
        };
        let commands = merge_command_list(extension_surface.commands, transport);
        CommandList {
            commands,
            keybindings: extension_surface.ui.keybindings,
        }
    }

    async fn command_context(
        &self,
        session_id: &SessionId,
    ) -> Result<RuntimeHookCallContext, HandlerError> {
        let state = self
            .runtime
            .session_manager()
            .read_model(session_id)
            .await?;
        let working_dir = state.identity.working_dir.clone();
        let store_dir = self
            .runtime
            .session_manager()
            .session_store_dir(session_id)
            .await?;
        let (resolved_llm, model_selection) = match self.resolve_session_llm(&state.identity) {
            Ok((llm, selection)) => (Some(llm), selection),
            Err(_) => {
                // Keep non-LLM commands (such as `/model`) usable even if a persisted
                // model override points to a removed profile/model.
                let info = self.runtime.config_manager().session_model_info(
                    state.identity.model_override.as_ref(),
                    &state.identity.model_id,
                );
                (
                    None,
                    ModelSelection {
                        profile_name: info.profile_name,
                        model: info.model_id,
                        provider_kind: info.provider_kind,
                    },
                )
            },
        };
        let ctx = RuntimeHookCallContext::new(
            session_id.to_string(),
            working_dir,
            model_selection,
            store_dir,
        );
        Ok(match resolved_llm {
            Some(llm) => ctx.with_llm_provider(llm),
            None => ctx,
        })
    }

    async fn session_is_busy(&self, session_id: &SessionId) -> Result<bool, HandlerError> {
        let view = self.scheduler().execution_view(session_id).await?;
        Ok(view.active_turn_id.is_some() || view.queued_inputs > 0)
    }
}

async fn prepare_input(mut input: UserInput) -> Result<UserInput, HandlerError> {
    astrcode_core::message_attachment::validate_attachments(&input.attachments)
        .map_err(|error| HandlerError::InvalidRequest(error.to_string()))?;
    normalize_image_attachments(&mut input.attachments).await;
    Ok(input)
}

fn delivery_to_invocation(outcome: DeliveryOutcome) -> CommandInvocation {
    match outcome {
        DeliveryOutcome::Queued { .. } => CommandInvocation::Handled {
            message: "queued for next turn".into(),
        },
        DeliveryOutcome::Started { turn_id } => CommandInvocation::Started { turn_id },
        DeliveryOutcome::Injected { .. } => CommandInvocation::Handled {
            message: "injected into active turn".into(),
        },
    }
}

fn validate_profile_model(
    config: &astrcode_core::config::Config,
    profile: &str,
    model: &str,
) -> Result<(), HandlerError> {
    let profile_config = config
        .profiles
        .iter()
        .find(|candidate| candidate.name == profile)
        .ok_or_else(|| HandlerError::InvalidRequest(format!("Profile not found: {profile}")))?;
    if profile_config
        .models
        .iter()
        .any(|candidate| candidate.id == model)
    {
        Ok(())
    } else {
        Err(HandlerError::InvalidRequest(format!(
            "Model not found in profile {profile}: {model}"
        )))
    }
}

/// 剥离模型内部 tool call 格式标签（如 DeepSeek 的 `<｜｜DSML｜｜...>`）。
fn strip_dsml_tags(text: &str) -> String {
    const DSML_OPEN: &str = "<｜｜DSML｜｜";
    if !text.contains(DSML_OPEN) {
        return text.to_string();
    }
    let mut result = String::with_capacity(text.len());
    let mut remaining: &str = text;
    while let Some(start) = remaining.find(DSML_OPEN) {
        result.push_str(&remaining[..start]);
        remaining = &remaining[start..];
        let end_tag = "</｜｜DSML｜｜";
        if let Some(end) = remaining.find(end_tag) {
            let after_close = &remaining[end..];
            remaining = after_close
                .find('>')
                .map(|i| &after_close[i + 1..])
                .unwrap_or("");
        } else {
            remaining = remaining.find('\n').map(|i| &remaining[i..]).unwrap_or("");
        }
    }
    result.push_str(remaining);
    let cleaned = result.trim().to_string();
    if cleaned.is_empty() {
        text.to_string()
    } else {
        cleaned
    }
}

fn normalize_command(mut command: ParsedSlashCommand) -> Result<ParsedSlashCommand, HandlerError> {
    command.name = normalize_command_name(&command.name);
    if command.name.is_empty() {
        return Err(HandlerError::InvalidRequest(
            "command must not be empty".into(),
        ));
    }
    Ok(command)
}

fn normalize_command_name(name: &str) -> String {
    // Shared input-side rule with the SDK: strip `/`, trim, lowercase. The
    // strict registration format check stays on the registration side only;
    // unknown slash text falls through to the model as a plain prompt.
    astrcode_extension_sdk::wire::normalize_slash_command_name(name)
}

fn visible_command_text(command: &ParsedSlashCommand) -> String {
    if command.arguments.trim().is_empty() {
        format!("/{}", command.name)
    } else {
        format!("/{} {}", command.name, command.arguments.trim())
    }
}

fn merge_command_list(
    extension_commands: Vec<ResolvedSlashCommand>,
    transport: CommandTransport,
) -> Vec<SessionCommandEntry> {
    let mut entries =
        Vec::with_capacity(extension_commands.len() + BuiltinSessionCommand::ALL.len());
    let mut shadowed_builtins = std::collections::HashSet::new();

    for resolved in extension_commands {
        let name = resolved.command.name;
        if BuiltinSessionCommand::from_name(&name).is_some() {
            if resolved.command.priority > HOST_SESSION_COMMAND_PRIORITY {
                shadowed_builtins.insert(name.clone());
            } else {
                continue;
            }
        }
        if !availability_matches(resolved.command.availability, transport) {
            continue;
        }
        entries.push(SessionCommandEntry {
            name,
            source: SessionCommandSource::Extension(resolved.extension_id),
            description: resolved.command.description,
            args_schema: resolved.command.args_schema,
            requires_idle: resolved.command.requires_idle,
            argument_completions: resolved.command.argument_completions,
            priority: resolved.command.priority,
            availability: resolved.command.availability,
        });
    }

    for builtin in BuiltinSessionCommand::ALL {
        if !shadowed_builtins.contains(builtin.name()) {
            entries.push(builtin.to_entry());
        }
    }

    entries.sort_by(|left, right| {
        right
            .priority
            .cmp(&left.priority)
            .then_with(|| left.source.as_str().cmp(right.source.as_str()))
            .then_with(|| left.name.cmp(&right.name))
    });
    entries
}

fn admit_resolved_command(
    resolved: &ResolvedSlashCommand,
    transport: CommandTransport,
) -> Result<(), HandlerError> {
    if availability_matches(resolved.command.availability, transport) {
        return Ok(());
    }
    Err(HandlerError::InvalidRequest(format!(
        "command /{} is only available on interactive transports",
        resolved.command.name
    )))
}

fn availability_matches(availability: CommandAvailability, transport: CommandTransport) -> bool {
    availability == CommandAvailability::AllTransports
        || matches!(transport, CommandTransport::Interactive)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use astrcode_core::{
        config::{
            Config, ConfigStore, EffectiveConfig, ExtensionSettings, LlmSettings, ModelConfig,
            Profile, ProviderAuthScheme, ProviderCapabilities, ProviderWireFormat,
            SessionModelOverride, SessionModelTarget,
        },
        event::{AssistantAttemptOutcome, DurableEvent, DurableEventPayload},
        llm::{
            ConfiguredModelInfo, LlmError, LlmEvent, LlmProvider, LlmRequest, ModelLimits,
            ModelProviderResolver, testing::ScriptedLlm,
        },
        message_attachment::MessageAttachment,
        types::{new_message_id, new_turn_id},
    };
    use astrcode_extension_sdk::{
        builder::manifest,
        extension::{
            CommandContext, CommandHandler, Extension, ExtensionManifest, Registrar, SlashCommand,
        },
    };
    use astrcode_extensions::{runner::ExtensionRunner, testing::extension_runner_with_extensions};
    use astrcode_session::{SessionExtensionPorts, SessionRuntimeServices};
    use astrcode_storage::{
        EventReader, SessionEventJournal, SessionStore, config_store::FileConfigStore,
        in_memory::InMemoryEventStore,
    };
    use tokio::sync::{Notify, Semaphore, mpsc};

    use super::*;
    use crate::{
        config_manager::ConfigManager, session_manager::SessionManager,
        test_support::assemble_server_runtime,
    };

    fn test_raw_config() -> Config {
        Config {
            active_profile: "primary".into(),
            active_model: "default-model".into(),
            profiles: vec![
                Profile {
                    name: "primary".into(),
                    provider_kind: "openai".into(),
                    wire_format: ProviderWireFormat::OpenAiChatCompletions,
                    auth_scheme: ProviderAuthScheme::None,
                    base_url: "http://127.0.0.1:1".into(),
                    api_key: Some("k1".into()),
                    models: vec![ModelConfig {
                        id: "default-model".into(),
                        max_tokens: Some(1024),
                        context_limit: Some(8192),
                        model_options: None,
                        thinking_capability: None,
                    }],
                    capabilities: ProviderCapabilities::default(),
                },
                Profile {
                    name: "alt".into(),
                    provider_kind: "anthropic".into(),
                    wire_format: ProviderWireFormat::AnthropicMessages,
                    auth_scheme: ProviderAuthScheme::None,
                    base_url: "http://127.0.0.1:2".into(),
                    api_key: Some("k2".into()),
                    models: vec![ModelConfig {
                        id: "override-model".into(),
                        max_tokens: Some(1024),
                        context_limit: Some(8192),
                        model_options: None,
                        thinking_capability: None,
                    }],
                    capabilities: ProviderCapabilities::default(),
                },
            ],
            ..Config::default()
        }
    }

    fn test_effective_config(read_timeout_secs: u64) -> EffectiveConfig {
        EffectiveConfig {
            llm: LlmSettings {
                provider_kind: "openai".into(),
                base_url: "http://127.0.0.1:1".into(),
                api_key: "k1".into(),
                wire_format: ProviderWireFormat::OpenAiChatCompletions,
                auth_scheme: ProviderAuthScheme::None,
                model_id: "default-model".into(),
                max_tokens: 1024,
                context_limit: 8192,
                connect_timeout_secs: 1,
                read_timeout_secs,
                max_retries: 0,
                retry_base_delay_ms: 0,
                supports_prompt_cache_key: false,
                supports_stream_usage: false,
                supports_strict_tool_use: false,
                prompt_cache_retention: None,
                thinking: Default::default(),
                thinking_capability: None,
                thinking_configured: false,
            },
            context: Default::default(),
            agent: Default::default(),
            workspace: Default::default(),
            permissions: Default::default(),
            extensions: ExtensionSettings::default(),
        }
    }

    fn text_llm(reply: &str) -> Arc<dyn LlmProvider> {
        Arc::new(ScriptedLlm::always(vec![
            LlmEvent::ContentDelta {
                delta: reply.into(),
            },
            LlmEvent::Done {
                finish_reason: "stop".into(),
            },
        ]))
    }

    struct TwoModelResolver {
        default_llm: Arc<dyn LlmProvider>,
        override_llm: Arc<dyn LlmProvider>,
    }

    impl ModelProviderResolver for TwoModelResolver {
        fn resolve(
            &self,
            profile_name: &str,
            model_id: &str,
        ) -> Result<(Arc<dyn LlmProvider>, ModelSelection), String> {
            match (profile_name, model_id) {
                ("primary" | "", "default-model") => Ok((
                    Arc::clone(&self.default_llm),
                    ModelSelection {
                        profile_name: "primary".into(),
                        model: "default-model".into(),
                        provider_kind: "openai".into(),
                    },
                )),
                ("alt", "override-model") => Ok((
                    Arc::clone(&self.override_llm),
                    ModelSelection {
                        profile_name: "alt".into(),
                        model: "override-model".into(),
                        provider_kind: "anthropic".into(),
                    },
                )),
                _ => Err(format!("unknown model {profile_name}/{model_id}")),
            }
        }

        fn resolve_preference(&self, raw_preference: &str) -> Result<SessionModelOverride, String> {
            match raw_preference.trim() {
                "alt/override-model" | "override-model" => Ok(SessionModelOverride {
                    profile_name: "alt".into(),
                    model_id: "override-model".into(),
                }),
                "primary/default-model" | "default-model" => Ok(SessionModelOverride {
                    profile_name: "primary".into(),
                    model_id: "default-model".into(),
                }),
                other => Err(format!("unknown preference {other}")),
            }
        }

        fn default_selection(&self) -> Option<ModelSelection> {
            Some(ModelSelection {
                profile_name: "primary".into(),
                model: "default-model".into(),
                provider_kind: "openai".into(),
            })
        }

        fn list_models(&self) -> Vec<ConfiguredModelInfo> {
            vec![
                ConfiguredModelInfo {
                    profile_name: "primary".into(),
                    model_id: "default-model".into(),
                    provider_kind: "openai".into(),
                },
                ConfiguredModelInfo {
                    profile_name: "alt".into(),
                    model_id: "override-model".into(),
                    provider_kind: "anthropic".into(),
                },
            ]
        }
    }

    struct BlockingLlm {
        entered: Notify,
        calls: AtomicUsize,
        release: Semaphore,
        reply: String,
    }

    impl BlockingLlm {
        fn new(reply: impl Into<String>) -> Self {
            Self {
                entered: Notify::new(),
                calls: AtomicUsize::new(0),
                release: Semaphore::new(0),
                reply: reply.into(),
            }
        }

        async fn wait_entered(&self) {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.calls.load(Ordering::Acquire) > 0 {
                    return;
                }
                notified.await;
            }
        }
    }

    #[async_trait::async_trait]
    impl LlmProvider for BlockingLlm {
        async fn generate_request(
            &self,
            _request: LlmRequest,
        ) -> Result<mpsc::UnboundedReceiver<LlmEvent>, LlmError> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.entered.notify_waiters();
            self.release.acquire().await.unwrap().forget();
            let (tx, rx) = mpsc::unbounded_channel();
            let _ = tx.send(LlmEvent::ContentDelta {
                delta: self.reply.clone(),
            });
            let _ = tx.send(LlmEvent::Done {
                finish_reason: "stop".into(),
            });
            Ok(rx)
        }

        fn model_limits(&self) -> ModelLimits {
            ModelLimits {
                max_input_tokens: 8192,
                max_output_tokens: 1024,
            }
        }
    }

    struct EchoModelExtension {
        seen_models: Arc<Mutex<Vec<ModelSelection>>>,
    }

    struct EchoModelCommand {
        seen_models: Arc<Mutex<Vec<ModelSelection>>>,
    }

    #[async_trait::async_trait]
    impl CommandHandler for EchoModelCommand {
        async fn execute(
            &self,
            ctx: CommandContext,
        ) -> Result<ExtensionCommandResult, ExtensionError> {
            let model = ctx.model().clone();
            self.seen_models.lock().push(model.clone());
            Ok(ExtensionCommandResult::Handled {
                message: format!("{}/{}", model.profile_name, model.model),
            })
        }
    }

    struct InteractiveOnlyCommand;

    #[async_trait::async_trait]
    impl CommandHandler for InteractiveOnlyCommand {
        async fn execute(
            &self,
            _ctx: CommandContext,
        ) -> Result<ExtensionCommandResult, ExtensionError> {
            Ok(ExtensionCommandResult::Handled {
                message: "interactive-ok".into(),
            })
        }
    }

    #[async_trait::async_trait]
    impl Extension for EchoModelExtension {
        fn manifest(&self) -> ExtensionManifest {
            manifest("test-commands")
                .version("test")
                .description("Test commands for SessionCommandService")
                .build()
        }

        fn register(&self, registrar: &mut Registrar) {
            registrar.command(
                SlashCommand {
                    name: "inspect-model".into(),
                    description: "Inspect command model context".into(),
                    args_schema: None,
                    requires_idle: false,
                    argument_completions: false,
                    priority: 50,
                    availability: CommandAvailability::AllTransports,
                },
                Arc::new(EchoModelCommand {
                    seen_models: Arc::clone(&self.seen_models),
                }),
            );
            registrar.command(
                SlashCommand {
                    name: "tui-only".into(),
                    description: "Interactive only command".into(),
                    args_schema: None,
                    requires_idle: false,
                    argument_completions: false,
                    priority: 50,
                    availability: CommandAvailability::InteractiveOnly,
                },
                Arc::new(InteractiveOnlyCommand),
            );
        }
    }

    struct TestHarness {
        _temp: tempfile::TempDir,
        store: Arc<InMemoryEventStore>,
        runtime: Arc<ServerRuntime>,
        service: SessionCommandService,
    }

    async fn build_harness(
        raw_config: Config,
        default_llm: Arc<dyn LlmProvider>,
        override_llm: Arc<dyn LlmProvider>,
        extension_runner: Arc<ExtensionRunner>,
        read_timeout_secs: u64,
    ) -> TestHarness {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(InMemoryEventStore::new());
        let store_port: Arc<dyn SessionStore> = store.clone();
        let config_store: Arc<dyn ConfigStore> =
            Arc::new(FileConfigStore::new(temp.path().join("config.toml")));
        let resolver: Arc<dyn ModelProviderResolver> = Arc::new(TwoModelResolver {
            default_llm: Arc::clone(&default_llm),
            override_llm,
        });
        let runtime_services = Arc::new(SessionRuntimeServices::new_with_resolver(
            default_llm,
            test_effective_config(read_timeout_secs),
            SessionExtensionPorts::from_adapter(Arc::clone(&extension_runner)),
            resolver,
        ));
        let config_manager = Arc::new(ConfigManager::new(
            config_store,
            raw_config,
            Arc::clone(&extension_runner),
            Arc::clone(&runtime_services),
            temp.path().to_path_buf(),
        ));
        let session_manager = Arc::new(SessionManager::new(
            Arc::clone(&store_port),
            Arc::clone(&runtime_services),
            vec![],
        ));
        let scheduler = TurnScheduler::new(Arc::clone(&session_manager));
        let runtime = Arc::new(assemble_server_runtime(
            store_port,
            config_manager,
            session_manager,
            scheduler,
            extension_runner,
            runtime_services,
            temp.path().to_path_buf(),
        ));
        let service = SessionCommandService::new(Arc::clone(&runtime));
        TestHarness {
            _temp: temp,
            store,
            runtime,
            service,
        }
    }

    async fn seed_completed_turn(store: &InMemoryEventStore, session_id: &SessionId) {
        let turn_id = new_turn_id();
        for payload in [
            DurableEventPayload::TurnStarted,
            DurableEventPayload::UserMessage {
                message_id: new_message_id(),
                text: "build feature X".into(),
                attachments: Vec::new(),
                accepted_seq: None,
            },
            DurableEventPayload::AssistantMessage {
                message_id: new_message_id(),
                text: "implemented step 1".into(),
                reasoning_content: None,
                thinking_blocks: Vec::new(),
                outcome: AssistantAttemptOutcome::Completed,
            },
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        ] {
            store
                .append_event(DurableEvent::new(
                    session_id.clone(),
                    Some(turn_id.clone()),
                    payload,
                ))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn recap_uses_session_model_override_and_strips_dsml() {
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
        let harness = build_harness(
            test_raw_config(),
            text_llm("default model recap"),
            text_llm("override recap <｜｜DSML｜｜tag>noise</｜｜DSML｜｜tag>"),
            runner,
            30,
        )
        .await;
        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        seed_completed_turn(&harness.store, &session_id).await;

        harness
            .service
            .configure_session_model(
                &session_id,
                SessionModelTarget::Explicit(SessionModelOverride {
                    profile_name: "alt".into(),
                    model_id: "override-model".into(),
                }),
            )
            .await
            .unwrap();

        let recap = harness
            .service
            .recap_session(&session_id, "manual")
            .await
            .unwrap();
        assert_eq!(recap, "override recap");

        let events = harness.store.replay_events(&session_id).await.unwrap();
        assert!(events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::RecapGenerated { text, source }
                if text == "override recap" && source == "manual"
        )));
    }

    #[tokio::test]
    async fn recap_releases_operation_guard_during_llm_io_and_cancels_on_shutdown() {
        let blocking_llm = Arc::new(BlockingLlm::new("slow recap"));
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
        let harness = build_harness(
            test_raw_config(),
            Arc::clone(&blocking_llm) as Arc<dyn LlmProvider>,
            text_llm("unused"),
            runner,
            30,
        )
        .await;
        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        seed_completed_turn(&harness.store, &session_id).await;

        let service = harness.service.clone();
        let sid = session_id.clone();
        let recap_task = tokio::spawn(async move { service.recap_session(&sid, "manual").await });
        blocking_llm.wait_entered().await;

        // Operation guard must be released while recap waits on LLM I/O, while a second
        // concurrent recap is still rejected by single-flight tracking.
        let concurrent_recap = harness.service.recap_session(&session_id, "manual").await;
        assert!(matches!(
            concurrent_recap,
            Err(HandlerError::InvalidRequest(message)) if message.contains("already in progress")
        ));
        let op = tokio::time::timeout(
            Duration::from_millis(200),
            harness
                .runtime
                .scheduler()
                .begin_session_operation(&session_id),
        )
        .await
        .expect("SessionOperationGuard must not be held during recap LLM I/O")
        .unwrap();
        drop(op);

        harness.runtime.shutdown_token().cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(1), recap_task)
            .await
            .expect("recap must cancel immediately on shutdown")
            .unwrap();
        assert!(matches!(outcome, Err(HandlerError::SessionClose(_))));
    }

    #[tokio::test]
    async fn compact_cancels_on_shutdown_and_releases_operation_guard() {
        let blocking_llm = Arc::new(BlockingLlm::new("compacted summary"));
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
        let harness = build_harness(
            test_raw_config(),
            Arc::clone(&blocking_llm) as Arc<dyn LlmProvider>,
            text_llm("unused"),
            runner,
            30,
        )
        .await;
        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        for _ in 0..4 {
            seed_completed_turn(&harness.store, &session_id).await;
        }

        let service = harness.service.clone();
        let sid = session_id.clone();
        let compact_task =
            tokio::spawn(async move { service.compact_session(&sid, Some(0)).await });
        blocking_llm.wait_entered().await;

        harness.runtime.shutdown_token().cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(1), compact_task)
            .await
            .expect("compact must cancel on shutdown")
            .unwrap();
        assert!(matches!(outcome, Err(HandlerError::SessionClose(_))));

        // Guard must be released immediately after shutdown cancellation.
        tokio::time::timeout(
            Duration::from_millis(200),
            harness
                .runtime
                .scheduler()
                .begin_session_operation(&session_id),
        )
        .await
        .expect("SessionOperationGuard must be released after cancelled compact")
        .unwrap();
    }

    #[tokio::test]
    async fn submit_with_attachments_bypasses_slash_command_dispatch() {
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
        let harness = build_harness(
            test_raw_config(),
            text_llm("turn reply"),
            text_llm("unused"),
            runner,
            30,
        )
        .await;
        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        seed_completed_turn(&harness.store, &session_id).await;

        let input = UserInput {
            text: "/recap please explain this attachment".into(),
            attachments: vec![MessageAttachment::inline(
                "note.txt",
                "attached body",
                "text/plain",
            )],
        };
        let submission = harness
            .service
            .submit_input(session_id.clone(), input)
            .await
            .unwrap();
        assert!(
            matches!(submission, PromptSubmission::Accepted { .. }),
            "prompt with attachments must start a turn instead of running /recap and dropping \
             attachments"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while harness.runtime.scheduler().has_active_turn(&session_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn started by attachment-bearing prompt did not settle in time"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = harness.store.replay_events(&session_id).await.unwrap();
        assert!(events.iter().any(|event| matches!(
            &event.payload,
            DurableEventPayload::UserMessage { text, attachments, .. }
                if text.starts_with("/recap") && attachments.len() == 1
        )));
    }

    #[tokio::test]
    async fn command_context_respects_model_override_and_transport_availability() {
        let seen_models = Arc::new(Mutex::new(Vec::new()));
        let runner = extension_runner_with_extensions(
            Duration::from_secs(1),
            None,
            vec![Arc::new(EchoModelExtension {
                seen_models: Arc::clone(&seen_models),
            })],
        )
        .await
        .unwrap();
        let harness = build_harness(
            test_raw_config(),
            text_llm("default"),
            text_llm("override"),
            runner,
            30,
        )
        .await;
        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        harness
            .service
            .configure_session_model(
                &session_id,
                SessionModelTarget::Explicit(SessionModelOverride {
                    profile_name: "alt".into(),
                    model_id: "override-model".into(),
                }),
            )
            .await
            .unwrap();

        let invocation = harness
            .service
            .invoke_named_command(session_id.clone(), "inspect-model".into(), String::new())
            .await
            .unwrap();
        assert!(matches!(
            invocation,
            CommandInvocation::Handled { ref message } if message == "alt/override-model"
        ));
        let seen: Vec<(String, String, String)> = seen_models
            .lock()
            .iter()
            .map(|selection| {
                (
                    selection.profile_name.clone(),
                    selection.model.clone(),
                    selection.provider_kind.clone(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![(
                "alt".to_owned(),
                "override-model".to_owned(),
                "anthropic".to_owned(),
            )]
        );

        let non_interactive = harness
            .service
            .invoke_named_command(session_id.clone(), "tui-only".into(), String::new())
            .await;
        assert!(matches!(
            non_interactive,
            Err(HandlerError::InvalidRequest(_))
        ));

        let interactive = harness
            .service
            .invoke_interactive_command(
                session_id.clone(),
                ParsedSlashCommand {
                    name: "tui-only".into(),
                    arguments: String::new(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            interactive,
            CommandInvocation::Handled { ref message } if message == "interactive-ok"
        ));

        let non_interactive_list = harness
            .service
            .command_list(&session_id, false)
            .await
            .unwrap();
        assert!(
            !non_interactive_list
                .commands
                .iter()
                .any(|c| c.name == "tui-only")
        );
        assert!(
            non_interactive_list
                .commands
                .iter()
                .any(|c| c.name == "compact")
        );

        let interactive_list = harness
            .service
            .command_list(&session_id, true)
            .await
            .unwrap();
        assert!(
            interactive_list
                .commands
                .iter()
                .any(|c| c.name == "tui-only")
        );
    }

    #[tokio::test]
    async fn available_models_unknown_commands_and_missing_session_errors() {
        let runner = Arc::new(ExtensionRunner::new(Duration::from_secs(1)));
        let harness = build_harness(
            test_raw_config(),
            text_llm("ok"),
            text_llm("ok"),
            runner,
            30,
        )
        .await;

        let snapshot = harness.service.available_models().unwrap();
        assert_eq!(snapshot.active_profile, "primary");
        assert_eq!(snapshot.active_model, "default-model");
        assert_eq!(snapshot.models[0], "primary/default-model");
        assert!(snapshot.models.contains(&"alt/override-model".to_owned()));

        let session_id = harness
            .service
            .create_session(".".into(), None)
            .await
            .unwrap();
        let unknown = harness
            .service
            .invoke_named_command(session_id.clone(), "does-not-exist".into(), String::new())
            .await;
        assert!(matches!(
            unknown,
            Err(HandlerError::UnknownCommand(name)) if name == "does-not-exist"
        ));

        let empty_recap = harness.service.recap_session(&session_id, "manual").await;
        assert!(matches!(empty_recap, Err(HandlerError::InvalidRequest(_))));

        let bad_compact = harness
            .service
            .invoke_named_command(session_id.clone(), "compact".into(), "not-a-number".into())
            .await;
        assert!(matches!(bad_compact, Err(HandlerError::InvalidRequest(_))));

        // Missing session must propagate SessionNotFound rather than masking as CompactBlocked.
        let missing = SessionId::from("missing-session");
        let missing_busy = harness.service.session_is_busy(&missing).await;
        assert!(matches!(
            missing_busy,
            Err(HandlerError::SessionNotFound(_))
        ));
    }

    #[test]
    fn strip_dsml_tags_removes_markup_and_preserves_non_empty_fallback() {
        assert_eq!(
            strip_dsml_tags("summary <｜｜DSML｜｜invoke>body</｜｜DSML｜｜invoke> end"),
            "summary  end"
        );
        assert_eq!(
            strip_dsml_tags("<｜｜DSML｜｜only>hidden</｜｜DSML｜｜only>"),
            "<｜｜DSML｜｜only>hidden</｜｜DSML｜｜only>"
        );
    }
}
