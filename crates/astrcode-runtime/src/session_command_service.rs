//! 并发安全的 session-scoped 命令服务。
//!
//! 显式携带 [`SessionId`] 的传输层请求直接调用本服务，不经过保存交互式
//! focus/model-selection 状态的全局 command actor。

use std::sync::Arc;

use astrcode_core::{
    config::ModelSelection,
    tool::SessionToolSelection,
    types::{SessionId, TurnId},
    user_input::UserInput,
};
use astrcode_extension_sdk::extension::{
    CommandAvailability, CommandCompletions, CommandExecution, ExtensionCommandResult,
    ExtensionError, SessionCommandKind, internal::RuntimeHookCallContext,
};
use astrcode_session::compaction::{ManualCompactionOutcome, compact_manual_session};

use crate::{
    attachment_preparation::normalize_image_attachments,
    bootstrap::ServerRuntime,
    delivery_gates::SessionOperationGuard,
    runtime_event_bus::RuntimeEventBus,
    session_command_contract::{
        CommandInfo, CommandInvocation, CommandList, CommandOutcome, HandlerError,
        ParsedSlashCommand, PromptSubmission, parse_slash_command,
    },
    turn_scheduler::{DeliveryOutcome, InputDelivery, TurnCompletion, TurnScheduler},
};

#[derive(Clone)]
pub struct SessionCommandService {
    runtime: Arc<ServerRuntime>,
    scheduler: Arc<TurnScheduler>,
    event_bus: Arc<RuntimeEventBus>,
}

enum CommandDispatch {
    Completed(CommandOutcome),
    StartTurn(UserInput),
}

#[derive(Clone, Copy)]
enum CommandTransport {
    NonInteractive,
    Interactive,
}

impl SessionCommandService {
    pub fn new(
        runtime: Arc<ServerRuntime>,
        scheduler: Arc<TurnScheduler>,
        event_bus: Arc<RuntimeEventBus>,
    ) -> Self {
        Self {
            runtime,
            scheduler,
            event_bus,
        }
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
            .await
            .map_err(HandlerError::SessionManager)?;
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

        let operation = self.scheduler.begin_session_operation(&session_id).await?;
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
                        .and_then(CommandOutcome::into_prompt_submission);
                },
                // 未注册的斜杠命令按普通文本透传给模型；只有显式命令端点保留报错。
                Err(HandlerError::UnknownCommand(_)) => {},
                Err(error) => return Err(error),
            }
        }

        self.scheduler
            .deliver_input_in_operation(operation, input, InputDelivery::QueueIfRunningElseStart)
            .await
            .map(delivery_to_submission)
            .map_err(HandlerError::from)
    }

    pub async fn deliver_plain_input(
        &self,
        session_id: SessionId,
        input: UserInput,
        delivery: InputDelivery,
    ) -> Result<PromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;
        self.scheduler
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
        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await
            .map_err(|error| match error {
                error if error.is_not_found() => {
                    HandlerError::SessionNotFound(session_id.to_string())
                },
                error => HandlerError::SessionManager(error),
            })?;
        self.runtime
            .session_manager()
            .configure_session_tools(&session, selection)
            .await
            .map_err(HandlerError::Session)
    }

    pub async fn get_session_model(
        &self,
        session_id: &SessionId,
    ) -> Result<crate::config_manager::SessionModelInfo, HandlerError> {
        let state = self
            .runtime
            .session_manager()
            .read_model(session_id)
            .await
            .map_err(|error| match error {
                error if error.is_not_found() => {
                    HandlerError::SessionNotFound(session_id.to_string())
                },
                error => HandlerError::SessionManager(error),
            })?;
        Ok(self.runtime.config_manager().session_model_info(
            state.identity.model_override.as_ref(),
            &state.identity.model_id,
        ))
    }

    pub async fn configure_session_model(
        &self,
        session_id: &SessionId,
        target: astrcode_core::config::SessionModelTarget,
    ) -> Result<crate::config_manager::SessionModelInfo, HandlerError> {
        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await
            .map_err(|error| match error {
                error if error.is_not_found() => {
                    HandlerError::SessionNotFound(session_id.to_string())
                },
                error => HandlerError::SessionManager(error),
            })?;
        self.runtime
            .session_manager()
            .configure_session_model(&session, target)
            .await
            .map_err(|error| match error {
                crate::session_manager::SessionManagerError::InvalidRequest(message) => {
                    HandlerError::InvalidRequest(message)
                },
                error => HandlerError::SessionManager(error),
            })?;
        let state = session.read_model().await.map_err(HandlerError::Session)?;
        Ok(self.runtime.config_manager().session_model_info(
            state.identity.model_override.as_ref(),
            &state.identity.model_id,
        ))
    }

    pub async fn submit_input_with_completion(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<(TurnId, tokio::sync::oneshot::Receiver<TurnCompletion>), HandlerError> {
        self.scheduler
            .start_tracked_with_completion(session_id, input)
            .await
            .map_err(HandlerError::from)
    }

    pub async fn inject_input(
        &self,
        session_id: SessionId,
        input: UserInput,
    ) -> Result<PromptSubmission, HandlerError> {
        let input = prepare_input(input).await?;
        let operation = self.scheduler.begin_session_operation(&session_id).await?;
        match self
            .scheduler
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
        let operation = self.scheduler.begin_session_operation(session_id).await?;
        self.compact_session_in_operation(&operation, keep_recent_turns)
            .await
    }

    async fn compact_session_in_operation(
        &self,
        operation: &SessionOperationGuard,
        keep_recent_turns: Option<usize>,
    ) -> Result<ManualCompactionOutcome, HandlerError> {
        let session_id = operation.session_id();
        if self.scheduler.registry().has_active(session_id) {
            return Err(HandlerError::CompactBlocked);
        }

        let session = self
            .runtime
            .session_manager()
            .open(session_id.clone())
            .await
            .map_err(HandlerError::SessionManager)?;
        let outcome = compact_manual_session(&session, keep_recent_turns)
            .await
            .map_err(HandlerError::Session)?;
        if matches!(outcome, ManualCompactionOutcome::Compacted { .. }) {
            let state = session.read_model().await.map_err(HandlerError::Session)?;
            self.event_bus.send_session_resumed(&state);
        }
        Ok(outcome)
    }

    pub async fn abort_session(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        self.scheduler
            .abort(session_id)
            .await
            .map(|_| ())
            .map_err(HandlerError::from)
    }

    pub async fn repair_stale_session(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        self.scheduler
            .repair_stale(session_id)
            .await
            .map_err(HandlerError::from)
    }

    pub async fn delete_session(&self, session_id: &SessionId) -> Result<(), HandlerError> {
        self.scheduler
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
            .await
            .map_err(HandlerError::SessionManager)?;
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
            .await
            .map_err(HandlerError::SessionManager)?;
        let new_session_id = session.id().clone();
        let state = self
            .runtime
            .session_manager()
            .read_model(&new_session_id)
            .await
            .map_err(HandlerError::SessionManager)?;
        self.event_bus.send_session_resumed(&state);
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
    ) -> Result<CommandOutcome, HandlerError> {
        self.invoke_command(session_id, command, CommandTransport::Interactive)
            .await
    }

    async fn invoke_command(
        &self,
        session_id: SessionId,
        command: ParsedSlashCommand,
        transport: CommandTransport,
    ) -> Result<CommandOutcome, HandlerError> {
        let operation = self.scheduler.begin_session_operation(&session_id).await?;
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
        self.dispatch_extension_command(operation, command, transport)
            .await
    }

    async fn dispatch_extension_command(
        &self,
        operation: &SessionOperationGuard,
        command: ParsedSlashCommand,
        transport: CommandTransport,
    ) -> Result<CommandDispatch, HandlerError> {
        let session_id = operation.session_id();
        let context = self.command_context(session_id).await?;
        let resolved = self
            .runtime
            .extension_runner()
            .resolve_commands_for_typed(&context.working_dir().to_string_lossy())
            .await
            .into_iter()
            .find(|resolved| resolved.command.name == command.name)
            .ok_or_else(|| HandlerError::UnknownCommand(command.name.clone()))?;
        admit_resolved_command(&resolved, transport)?;

        if resolved.command.requires_idle && self.session_is_busy(session_id).await {
            return if resolved.command.execution
                == CommandExecution::Host(SessionCommandKind::CompactSession)
            {
                Err(HandlerError::CompactBlocked)
            } else {
                Err(HandlerError::TurnAlreadyRunning)
            };
        }

        match resolved.command.execution {
            CommandExecution::Host(kind) => {
                self.dispatch_session_command(operation, kind, &command.arguments)
                    .await
            },
            CommandExecution::Extension => {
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
                            self.event_bus
                                .send_status_item_update(update.id, update.text);
                        }
                        self.event_bus.send_extension_command_result(
                            command.name,
                            content.clone(),
                            is_error,
                        );
                        Ok(CommandDispatch::Completed(CommandOutcome::Invocation(
                            CommandInvocation::Display { content, is_error },
                        )))
                    },
                    Ok(ExtensionCommandResult::Handled { message }) => {
                        Ok(CommandDispatch::Completed(CommandOutcome::Invocation(
                            CommandInvocation::Handled { message },
                        )))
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

    async fn dispatch_session_command(
        &self,
        operation: &SessionOperationGuard,
        kind: SessionCommandKind,
        arguments: &str,
    ) -> Result<CommandDispatch, HandlerError> {
        match kind {
            SessionCommandKind::CompactSession => {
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
                Ok(CommandDispatch::Completed(CommandOutcome::Invocation(
                    invocation,
                )))
            },
            SessionCommandKind::SelectModel => {
                if !arguments.trim().is_empty() {
                    return Err(HandlerError::InvalidRequest(
                        "model does not accept arguments".into(),
                    ));
                }
                Ok(CommandDispatch::Completed(CommandOutcome::ModelSelection))
            },
        }
    }

    async fn finish_command_dispatch(
        &self,
        operation: SessionOperationGuard,
        command: CommandDispatch,
    ) -> Result<CommandOutcome, HandlerError> {
        let input = match command {
            CommandDispatch::Completed(outcome) => return Ok(outcome),
            CommandDispatch::StartTurn(input) => input,
        };
        match self
            .scheduler
            .deliver_input_in_operation(operation, input, InputDelivery::StartNew)
            .await?
        {
            DeliveryOutcome::Started { turn_id } => {
                Ok(CommandOutcome::Invocation(CommandInvocation::Started {
                    turn_id,
                }))
            },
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
        .await?
        .into_noninteractive()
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
            .runtime
            .extension_runner()
            .resolve_commands_for_typed(&context.working_dir().to_string_lossy())
            .await
            .into_iter()
            .find(|resolved| resolved.command.name == command_name)
            .ok_or_else(|| HandlerError::UnknownCommand(command_name.clone()))?;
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
            .await
            .map_err(HandlerError::SessionManager)?;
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
        let commands = extension_surface
            .commands
            .into_iter()
            .filter(|resolved| command_is_available(resolved, transport))
            .map(|resolved| CommandInfo {
                needs_argument: resolved.command.args_schema.is_some(),
                name: resolved.command.name,
                extension_id: resolved.extension_id,
                description: resolved.command.description,
                args_schema: resolved.command.args_schema,
                requires_idle: resolved.command.requires_idle,
                argument_completions: resolved.command.argument_completions,
                priority: resolved.command.priority,
                availability: resolved.command.availability,
                execution: resolved.command.execution,
            })
            .collect();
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
            .await
            .map_err(HandlerError::SessionManager)?;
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
        self.scheduler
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

fn admit_resolved_command(
    resolved: &astrcode_extensions::runner::ResolvedSlashCommand,
    transport: CommandTransport,
) -> Result<(), HandlerError> {
    if command_is_available(resolved, transport) {
        return Ok(());
    }
    Err(HandlerError::InvalidRequest(format!(
        "command /{} is only available on interactive transports",
        resolved.command.name
    )))
}

fn command_is_available(
    resolved: &astrcode_extensions::runner::ResolvedSlashCommand,
    transport: CommandTransport,
) -> bool {
    resolved.command.availability == CommandAvailability::AllTransports
        || matches!(transport, CommandTransport::Interactive)
}
