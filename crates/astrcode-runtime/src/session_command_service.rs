//! 并发安全的 session-scoped 命令服务。
//!
//! 显式携带 [`SessionId`] 的传输层请求直接调用本服务，不经过保存交互式
//! focus/model-selection 状态的全局 command actor。

use std::sync::Arc;

use astrcode_context::ContextSnapshot;
use astrcode_core::{
    config::ModelSelection,
    event::DurableEventPayload,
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
use astrcode_session_projection::{SessionReadModel, SessionSummary};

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
        StatusItemSummary, TrackedPromptSubmission, parse_slash_command,
    },
    turn_scheduler::{DeliveryOutcome, InputDelivery, TurnScheduler},
};

const RECAP_PROMPT: &str = "The user stepped away and is coming back. Write exactly 1-3 short \
                            summary. Start by stating the high-level task — what they are \
                            building or debugging, not implementation details. Next: the concrete \
                            next step. \nSkip status reports and commit recaps.";

#[derive(Clone)]
pub struct SessionCommandService {
    runtime: Arc<ServerRuntime>,
}

enum CommandDispatch {
    Completed(CommandInvocation),
    StartTurn(UserInput),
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
        Self { runtime }
    }

    fn scheduler(&self) -> &Arc<TurnScheduler> {
        self.runtime.scheduler()
    }

    fn event_bus(&self) -> &Arc<RuntimeEventBus> {
        self.runtime.session_manager().event_bus()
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

    pub async fn submit_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<PromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;

        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        if let Some(command) = parse_slash_command(&input.text).filter(ParsedSlashCommand::has_name)
        {
            match self
                .dispatch_command_in_operation(
                    &operation,
                    command,
                    CommandTransport::NonInteractive,
                )
                .await
            {
                Ok(dispatch) => {
                    return self
                        .finish_command_dispatch(operation, dispatch)
                        .await
                        .map(CommandInvocation::into_prompt_submission);
                },
                // 未注册的斜杠命令按普通文本透传给模型；只有显式命令端点保留报错。
                Err(HandlerError::UnknownCommand(_)) => {},
                Err(error) => return Err(error),
            }
        }

        self.scheduler()
            .deliver_input_in_operation(operation, input, InputDelivery::QueueIfRunningElseStart)
            .await
            .map(delivery_to_submission)
            .map_err(HandlerError::from)
    }

    /// Interactive transport input submission (e.g. TUI): admits interactive-only
    /// extension commands and injects into a running turn when active.
    pub async fn submit_interactive_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<CommandInvocation, HandlerError> {
        let input = prepare_input(input).await?;

        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        if let Some(command) = parse_slash_command(&input.text).filter(ParsedSlashCommand::has_name)
        {
            match self
                .dispatch_command_in_operation(&operation, command, CommandTransport::Interactive)
                .await
            {
                Ok(dispatch) => {
                    return self.finish_command_dispatch(operation, dispatch).await;
                },
                Err(HandlerError::UnknownCommand(_)) => {},
                Err(error) => return Err(error),
            }
        }

        let outcome = self
            .scheduler()
            .deliver_input_in_operation(operation, input, InputDelivery::InjectIfRunningElseStart)
            .await?;
        Ok(delivery_to_invocation(outcome))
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
        self.recap_session_in_operation(&operation, source).await
    }

    async fn recap_session_in_operation(
        &self,
        operation: &SessionOperationGuard,
        source: &str,
    ) -> Result<String, HandlerError> {
        let session_id = operation.session_id();
        if self.scheduler().has_active_turn(session_id) {
            return Err(HandlerError::TurnAlreadyRunning);
        }

        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        let state = session.read_model().await.map_err(HandlerError::Session)?;

        if state.model_context.messages.is_empty() {
            return Err(HandlerError::InvalidRequest("Nothing to recap yet".into()));
        }

        let snapshot = ContextSnapshot::from_shared_transcript(
            state.stats.last_seq,
            state.system_prompt.text.clone(),
            state
                .model_context
                .messages
                .iter()
                .map(|message| astrcode_core::llm::SharedTranscriptMessage {
                    message: Arc::clone(&message.message),
                    origin: message.origin,
                })
                .collect(),
        );
        let mut transcript = snapshot.messages().to_vec();
        transcript.push(Arc::new(astrcode_core::llm::LlmMessage::user(RECAP_PROMPT)));
        let messages = snapshot.request_messages(transcript);

        let llm = self.runtime.runtime_services().llm();
        let rx = llm
            .generate_request(astrcode_core::llm::LlmRequest::new(messages, vec![]))
            .await
            .map_err(HandlerError::Llm)?;
        let text = llm::collect_stream_text(rx)
            .await
            .map_err(|error| HandlerError::InvalidRequest(error.to_string()))?;
        let text = strip_dsml_tags(&text);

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
            status_items: list
                .status_items
                .into_iter()
                .map(|item| StatusItemSummary {
                    id: item.id,
                    text: item.text,
                })
                .collect(),
        }
    }

    pub async fn deliver_plain_input(
        &self,
        session_id: SessionId,
        input: UserInput,
        delivery: InputDelivery,
    ) -> Result<PromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;
        self.scheduler()
            .deliver_input(session_id, input, delivery)
            .await
            .map(delivery_to_submission)
            .map_err(HandlerError::from)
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

        if input.attachments.is_empty()
            && let Some(command) =
                parse_slash_command(&input.text).filter(ParsedSlashCommand::has_name)
        {
            match self
                .dispatch_command_in_operation(
                    &operation,
                    command,
                    CommandTransport::NonInteractive,
                )
                .await
            {
                Ok(CommandDispatch::Completed(CommandInvocation::Display {
                    content,
                    is_error,
                })) => {
                    return Ok(TrackedPromptSubmission::Handled {
                        message: content,
                        is_error,
                    });
                },
                Ok(CommandDispatch::Completed(CommandInvocation::Handled { message })) => {
                    return Ok(TrackedPromptSubmission::Handled {
                        message,
                        is_error: false,
                    });
                },
                Ok(CommandDispatch::Completed(CommandInvocation::Started { .. })) => {
                    return Err(HandlerError::InvalidRequest(
                        "command unexpectedly returned Started without turn payload".into(),
                    ));
                },
                Ok(CommandDispatch::StartTurn(command_input)) => {
                    let (turn_id, completion) = self
                        .scheduler()
                        .start_tracked_with_completion_in_operation(operation, command_input)
                        .await?;
                    return Ok(TrackedPromptSubmission::Started {
                        turn_id,
                        completion,
                    });
                },
                // 未注册的斜杠命令按普通文本透传给模型。
                Err(HandlerError::UnknownCommand(_)) => {},
                Err(error) => return Err(error),
            }
        }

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
        self.compact_session_in_operation(&operation, keep_recent_turns)
            .await
    }

    async fn compact_session_in_operation(
        &self,
        operation: &SessionOperationGuard,
        keep_recent_turns: Option<usize>,
    ) -> Result<ManualCompactionOutcome, HandlerError> {
        let session_id = operation.session_id();
        if self.scheduler().has_active_turn(session_id) {
            return Err(HandlerError::CompactBlocked);
        }

        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await?;
        let outcome = compact_manual_session(&session, keep_recent_turns)
            .await
            .map_err(HandlerError::Session)?;
        if matches!(outcome, ManualCompactionOutcome::Compacted { .. }) {
            let state = session.read_model().await.map_err(HandlerError::Session)?;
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
        let operation = self
            .scheduler()
            .begin_session_operation(&session_id)
            .await?;
        let dispatch = self
            .dispatch_command_in_operation(&operation, command, transport)
            .await?;
        self.finish_command_dispatch(operation, dispatch).await
    }

    async fn dispatch_command_in_operation(
        &self,
        operation: &SessionOperationGuard,
        command: ParsedSlashCommand,
        transport: CommandTransport,
    ) -> Result<CommandDispatch, HandlerError> {
        let command = normalize_command(command)?;
        let session_id = operation.session_id();
        let context = self.command_context(session_id).await?;
        let resolved = self
            .resolve_effective_command(&context.working_dir().to_string_lossy(), &command.name)
            .await
            .ok_or_else(|| HandlerError::UnknownCommand(command.name.clone()))?;

        match resolved {
            ResolvedEffectiveCommand::Builtin(builtin) => {
                if self.session_is_busy(session_id).await {
                    return match builtin {
                        BuiltinSessionCommand::Compact => Err(HandlerError::CompactBlocked),
                        BuiltinSessionCommand::Recap => Err(HandlerError::TurnAlreadyRunning),
                    };
                }
                self.dispatch_builtin_command(operation, builtin, &command.arguments)
                    .await
            },
            ResolvedEffectiveCommand::Extension(resolved) => {
                admit_resolved_command(&resolved, transport)?;
                if resolved.command.requires_idle && self.session_is_busy(session_id).await {
                    return Err(HandlerError::TurnAlreadyRunning);
                }
                match self
                    .runtime
                    .extension_runner()
                    .invoke_resolved_command_typed(&resolved, &command.arguments, &context)
                    .await
                {
                    Ok(ExtensionCommandResult::Display {
                        content,
                        is_error,
                        status_update,
                    }) => {
                        if let Some(update) = status_update {
                            self.event_bus()
                                .send_status_item_update(update.id, update.text);
                        }
                        if !content.trim().is_empty() || is_error {
                            self.event_bus().send_extension_command_result(
                                command.name,
                                content.clone(),
                                is_error,
                            );
                        }
                        Ok(CommandDispatch::Completed(CommandInvocation::Display {
                            content,
                            is_error,
                        }))
                    },
                    Ok(ExtensionCommandResult::Handled { message }) => {
                        Ok(CommandDispatch::Completed(CommandInvocation::Handled {
                            message,
                        }))
                    },
                    Ok(ExtensionCommandResult::StartTurn { instructions }) => {
                        let user_text = if instructions.trim().is_empty() {
                            visible_command_text(&command)
                        } else {
                            instructions
                        };
                        Ok(CommandDispatch::StartTurn(UserInput::text_only(user_text)))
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
        operation: &SessionOperationGuard,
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
        operation: SessionOperationGuard,
        command: CommandDispatch,
    ) -> Result<CommandInvocation, HandlerError> {
        let input = match command {
            CommandDispatch::Completed(invocation) => return Ok(invocation),
            CommandDispatch::StartTurn(input) => input,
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
            status_items: extension_surface.ui.status_items,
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
        Ok(RuntimeHookCallContext::new(
            session_id.to_string(),
            working_dir,
            ModelSelection::simple(state.identity.model_id.clone()),
            self.runtime
                .session_manager()
                .session_store_dir(session_id)
                .await
                .ok()
                .flatten(),
        ))
    }

    async fn session_is_busy(&self, session_id: &SessionId) -> bool {
        self.scheduler()
            .execution_view(session_id)
            .await
            .map(|view| view.active_turn_id.is_some() || view.queued_inputs > 0)
            .unwrap_or(true)
    }
}

async fn prepare_input(mut input: UserInput) -> Result<UserInput, HandlerError> {
    astrcode_core::message_attachment::validate_attachments(&input.attachments)
        .map_err(|error| HandlerError::InvalidRequest(error.to_string()))?;
    normalize_image_attachments(&mut input.attachments).await;
    Ok(input)
}

fn delivery_to_submission(outcome: DeliveryOutcome) -> PromptSubmission {
    match outcome {
        DeliveryOutcome::Queued { .. } => PromptSubmission::Handled {
            message: "queued for next turn".into(),
        },
        DeliveryOutcome::Started { turn_id } => PromptSubmission::Accepted { turn_id },
        DeliveryOutcome::Injected { .. } => PromptSubmission::Handled {
            message: "injected into active turn".into(),
        },
    }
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
