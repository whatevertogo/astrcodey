//! ACP (Agent Client Protocol) server adapter.
//!
//! Bridges the ACP JSON-RPC protocol (over stdio or HTTP WebSocket) to astrcode's
//! session command service and event bus. This module is purely a DTO-mapping
//! boundary — no session-runtime types leak through.

mod events;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, Error,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Dispatch, Responder,
        schema::{
            AgentCapabilities, AgentNotification, CancelNotification, CloseSessionRequest,
            CloseSessionResponse, ConfigOptionUpdate, ContentBlock, CurrentModeUpdate,
            DeleteSessionRequest, DeleteSessionResponse, EmbeddedResourceResource, Implementation,
            InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
            LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
            PermissionOption, PermissionOptionId, PermissionOptionKind, PromptCapabilities,
            PromptRequest, PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
            RequestPermissionResponse, ResumeSessionRequest, ResumeSessionResponse,
            SessionCapabilities, SessionCloseCapabilities, SessionConfigOption,
            SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption,
            SessionDeleteCapabilities, SessionId as AcpSessionId, SessionInfo,
            SessionListCapabilities, SessionMode, SessionModeState, SessionNotification,
            SessionResumeCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
            SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
            StopReason, ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
        },
    },
};
use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    event::{DurableEventPayload, Event, EventPayload},
    message_attachment::{MessageAttachment, validate_attachments},
    permission::ApprovalDecision,
    time::format_rfc3339,
    types::{SessionId, inline_preview},
    user_input::UserInput,
};
use astrcode_runtime::{
    HandlerError, SessionCommandService,
    session_command_contract::{CommandInvocation, SessionCommandEntry, TrackedPromptSubmission},
    turn_scheduler::TurnCompletion,
};
use parking_lot::RwLock;
use tokio::sync::broadcast;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use self::events::{ClientUpdateCapabilities, CompactionTracker};
use crate::bootstrap::ServerApp;

const MODEL_CONFIG_ID: &str = "model";
const MODEL_DEFAULT_VALUE: &str = "default";
const MODE_COMMAND_NAME: &str = "mode";
const LIST_SESSIONS_PAGE_SIZE: usize = 100;
const APPROVAL_OPTION_ALLOW_ONCE: &str = "allow_once";
const APPROVAL_OPTION_ALLOW_ALWAYS: &str = "allow_always";
const APPROVAL_OPTION_REJECT_ONCE: &str = "reject_once";
const APPROVAL_OPTION_REJECT_ALWAYS: &str = "reject_always";
const MAX_SESSION_TITLE_CHARS: usize = 120;

/// Serve a single ACP connection over any transport (stdio, WebSocket, or in-memory channel)
/// against an already-owned [`ServerApp`].
///
/// Unlike [`run_acp_server`], closing this connection does not shut down `server_app`,
/// allowing shared servers (such as HTTP/desktop sidecar) to accept multiple ACP clients
/// concurrently. If `server_app`'s shutdown token is cancelled, the connection exits cleanly.
pub async fn serve_acp_connection<T>(
    server_app: Arc<ServerApp>,
    transport: T,
) -> agent_client_protocol::Result<()>
where
    T: ConnectTo<Agent>,
{
    server_app.initialize().await;
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    let client_caps = Arc::new(RwLock::new(ClientUpdateCapabilities::default()));

    let connection = Agent
        .v1()
        .name("astrcode")
        .on_receive_request(
            {
                let client_caps = Arc::clone(&client_caps);
                async move |req: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx: ConnectionTo<Client>| {
                    *client_caps.write() = ClientUpdateCapabilities::from_client_capabilities(
                        &req.client_capabilities,
                    );
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(advertised_agent_capabilities())
                            .agent_info(Implementation::new("astrcode", env!("CARGO_PKG_VERSION"))),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    let working_dir = req.cwd.to_string_lossy().to_string();
                    let session_commands = server_app.session_commands();
                    match session_commands
                        .create_session(working_dir.clone(), None)
                        .await
                    {
                        Ok(session_id) => {
                            let commands = session_commands
                                .command_list_for_working_dir(&working_dir, false)
                                .await
                                .commands;
                            let modes = build_session_mode_state(&commands);
                            let config_options =
                                build_session_config_options(&server_app, &session_id).await;
                            let acp_sid = AcpSessionId::new(session_id.to_string());
                            let response = NewSessionResponse::new(acp_sid.clone())
                                .modes(modes)
                                .config_options(non_empty_options(config_options));
                            responder.respond(response)?;
                            send_available_commands(&cx, acp_sid.0.as_ref(), &commands);
                            Ok(())
                        },
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: ListSessionsRequest,
                            responder: Responder<ListSessionsResponse>,
                            _cx: ConnectionTo<Client>| {
                    match handle_list_sessions(&server_app, req).await {
                        Ok(response) => responder.respond(response),
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: LoadSessionRequest,
                            responder: Responder<LoadSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    let session_id = SessionId::from(req.session_id.to_string());
                    let session_commands = server_app.session_commands();
                    match session_commands.resume_session(&session_id).await {
                        Ok(read_model) => {
                            for notification in events::replay_read_model_notifications(
                                req.session_id.0.as_ref(),
                                &read_model,
                            ) {
                                let _ = cx.send_notification(
                                    AgentNotification::SessionNotification(notification),
                                );
                            }
                            let commands = session_commands
                                .command_list_for_working_dir(
                                    &read_model.identity.working_dir,
                                    false,
                                )
                                .await
                                .commands;
                            let modes = build_session_mode_state(&commands);
                            let config_options = build_session_config_options_from_override(
                                &server_app,
                                read_model.identity.model_override.as_ref(),
                            );
                            let response = LoadSessionResponse::new()
                                .modes(modes)
                                .config_options(non_empty_options(config_options));
                            responder.respond(response)?;
                            send_available_commands(&cx, req.session_id.0.as_ref(), &commands);
                            Ok(())
                        },
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: ResumeSessionRequest,
                            responder: Responder<ResumeSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    let session_id = SessionId::from(req.session_id.to_string());
                    let session_commands = server_app.session_commands();
                    match session_commands.resume_session(&session_id).await {
                        Ok(read_model) => {
                            let commands = session_commands
                                .command_list_for_working_dir(
                                    &read_model.identity.working_dir,
                                    false,
                                )
                                .await
                                .commands;
                            let modes = build_session_mode_state(&commands);
                            let config_options = build_session_config_options_from_override(
                                &server_app,
                                read_model.identity.model_override.as_ref(),
                            );
                            let response = ResumeSessionResponse::new()
                                .modes(modes)
                                .config_options(non_empty_options(config_options));
                            responder.respond(response)?;
                            send_available_commands(&cx, req.session_id.0.as_ref(), &commands);
                            Ok(())
                        },
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: CloseSessionRequest,
                            responder: Responder<CloseSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    let session_id = SessionId::from(req.session_id.to_string());
                    match server_app
                        .session_commands()
                        .abort_session(&session_id)
                        .await
                    {
                        Ok(())
                        | Err(HandlerError::NoActiveTurn | HandlerError::SessionNotFound(_)) => {
                            responder.respond(CloseSessionResponse::new())
                        },
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: DeleteSessionRequest,
                            responder: Responder<DeleteSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    let session_id = SessionId::from(req.session_id.to_string());
                    match server_app
                        .session_commands()
                        .delete_session(&session_id)
                        .await
                    {
                        Ok(()) => responder.respond(DeleteSessionResponse::new()),
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: SetSessionModeRequest,
                            responder: Responder<SetSessionModeResponse>,
                            cx: ConnectionTo<Client>| {
                    let session_id = SessionId::from(req.session_id.to_string());
                    let mode_id = req.mode_id.to_string();
                    match server_app
                        .session_commands()
                        .invoke_named_command(session_id, MODE_COMMAND_NAME.into(), mode_id)
                        .await
                    {
                        Ok(CommandInvocation::Display {
                            content,
                            is_error: true,
                        }) => responder.respond_with_error(Error::invalid_params().data(content)),
                        Ok(_) => {
                            responder.respond(SetSessionModeResponse::new())?;
                            let notif = SessionNotification::new(
                                req.session_id.to_string(),
                                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
                                    req.mode_id,
                                )),
                            );
                            let _ =
                                cx.send_notification(AgentNotification::SessionNotification(notif));
                            Ok(())
                        },
                        Err(e) => responder.respond_with_error(handler_error_to_acp(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: SetSessionConfigOptionRequest,
                            responder: Responder<SetSessionConfigOptionResponse>,
                            cx: ConnectionTo<Client>| {
                    let acp_sid = req.session_id.to_string();
                    match handle_set_config_option(&server_app, req).await {
                        Ok(config_options) => {
                            responder.respond(SetSessionConfigOptionResponse::new(
                                config_options.clone(),
                            ))?;
                            if !config_options.is_empty() {
                                let notif = SessionNotification::new(
                                    acp_sid,
                                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                                        config_options,
                                    )),
                                );
                                let _ = cx.send_notification(
                                    AgentNotification::SessionNotification(notif),
                                );
                            }
                            Ok(())
                        },
                        Err(error) => responder.respond_with_error(error),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                let client_caps = Arc::clone(&client_caps);

                async move |req: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    // Spawn prompt execution off the dispatch loop so `session/cancel`,
                    // `session/request_permission` replies, and concurrent session requests
                    // remain responsive while a turn is running.
                    let server_app = Arc::clone(&server_app);
                    let caps = *client_caps.read();
                    let prompt_cx = cx.clone();
                    cx.spawn(async move {
                        let outcome = handle_prompt(req, &server_app, caps, &prompt_cx).await;
                        let reply_result = match outcome {
                            Ok(stop_reason) => responder.respond(PromptResponse::new(stop_reason)),
                            Err(error) => responder.respond_with_error(error),
                        };
                        if let Err(error) = reply_result {
                            tracing::debug!(%error, "failed to send ACP prompt response");
                        }
                        Ok(())
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let server_app = Arc::clone(&server_app);

                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    let sid = SessionId::from(notif.session_id.to_string());
                    let _ = server_app.session_commands().abort_session(&sid).await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_dispatch(
            async move |message: Dispatch, _cx: ConnectionTo<Client>| match message {
                Dispatch::Request(_, responder) => {
                    responder.respond_with_error(Error::method_not_found())
                },
                Dispatch::Notification(_) | Dispatch::Response(_, _) => Ok(()),
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_to(transport);

    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => Ok(()),
        result = connection => result,
    }
}

/// Run the standalone ACP server, reading from stdin and writing to stdout.
///
/// This function blocks until the connection is closed or an unrecoverable
/// error occurs, then shuts down `server_app`.
pub async fn run_acp_server(server_app: Arc<ServerApp>) -> agent_client_protocol::Result<()> {
    let result = serve_acp_connection(
        Arc::clone(&server_app),
        ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ),
    )
    .await;
    server_app.shutdown().await;
    result
}

fn advertised_agent_capabilities() -> AgentCapabilities {
    AgentCapabilities::new()
        .load_session(true)
        .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .delete(SessionDeleteCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new()),
        )
}

async fn handle_list_sessions(
    server_app: &Arc<ServerApp>,
    req: ListSessionsRequest,
) -> Result<ListSessionsResponse, Error> {
    let offset = match req.cursor.as_deref() {
        None | Some("") => 0usize,
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| Error::invalid_params().data("invalid pagination cursor"))?,
    };
    let summaries = server_app
        .session_commands()
        .list_sessions()
        .await
        .map_err(handler_error_to_acp)?;

    let filtered: Vec<SessionInfo> = summaries
        .into_iter()
        .filter(|summary| {
            req.cwd
                .as_ref()
                .is_none_or(|cwd| Path::new(&summary.working_dir) == cwd.as_path())
        })
        .map(|summary| {
            SessionInfo::new(
                summary.session_id.to_string(),
                PathBuf::from(&summary.working_dir),
            )
            .title(summary.first_user_message)
            .updated_at(summary.updated_at)
        })
        .collect();

    let total = filtered.len();
    let page: Vec<SessionInfo> = filtered
        .into_iter()
        .skip(offset)
        .take(LIST_SESSIONS_PAGE_SIZE)
        .collect();
    let next_offset = offset.saturating_add(page.len());
    let next_cursor = (next_offset < total).then(|| next_offset.to_string());
    Ok(ListSessionsResponse::new(page).next_cursor(next_cursor))
}

async fn handle_set_config_option(
    server_app: &Arc<ServerApp>,
    req: SetSessionConfigOptionRequest,
) -> Result<Vec<SessionConfigOption>, Error> {
    if req.config_id.0.as_ref() != MODEL_CONFIG_ID {
        return Err(
            Error::invalid_params().data(format!("unsupported config option '{}'", req.config_id))
        );
    }
    let raw_value = match req.value {
        SessionConfigOptionValue::ValueId { value } => value.to_string(),
        SessionConfigOptionValue::Boolean { .. } => {
            return Err(Error::invalid_params().data("model config option requires a string value"));
        },
        _ => {
            return Err(Error::invalid_params().data("unsupported config option value"));
        },
    };
    let target = parse_model_config_target(&raw_value)?;
    let session_id = SessionId::from(req.session_id.to_string());
    let info = server_app
        .session_commands()
        .configure_session_model(&session_id, target)
        .await
        .map_err(handler_error_to_acp)?;

    let override_ref = info.is_override.then_some(SessionModelOverride {
        profile_name: info.profile_name,
        model_id: info.model_id,
    });
    Ok(build_session_config_options_from_override(
        server_app,
        override_ref.as_ref(),
    ))
}

fn parse_model_config_target(raw: &str) -> Result<SessionModelTarget, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::invalid_params().data("model value must not be empty"));
    }
    if trimmed == MODEL_DEFAULT_VALUE {
        return Ok(SessionModelTarget::InheritDefault);
    }
    if let Some((profile_name, model_id)) = trimmed.split_once('/') {
        let profile_name = profile_name.trim();
        let model_id = model_id.trim();
        if profile_name.is_empty() || model_id.is_empty() {
            return Err(Error::invalid_params().data(format!("invalid model selector '{raw}'")));
        }
        return Ok(SessionModelTarget::Explicit(SessionModelOverride {
            profile_name: profile_name.to_owned(),
            model_id: model_id.to_owned(),
        }));
    }
    Ok(SessionModelTarget::Preference(trimmed.to_owned()))
}

async fn build_session_config_options(
    server_app: &ServerApp,
    session_id: &SessionId,
) -> Vec<SessionConfigOption> {
    let override_ref = server_app
        .runtime()
        .session_manager()
        .read_model(session_id)
        .await
        .ok()
        .and_then(|model| model.identity.model_override.clone());
    build_session_config_options_from_override(server_app, override_ref.as_ref())
}

fn build_session_config_options_from_override(
    server_app: &ServerApp,
    model_override: Option<&SessionModelOverride>,
) -> Vec<SessionConfigOption> {
    let raw = server_app.runtime().config_manager().raw_config_snapshot();
    let mut select_options: Vec<SessionConfigSelectOption> = raw
        .profiles
        .iter()
        .flat_map(|profile| {
            profile.models.iter().map(move |model| {
                let value = format!("{}/{}", profile.name, model.id);
                let label = format!("{} ({})", model.id, profile.name);
                SessionConfigSelectOption::new(value, label)
            })
        })
        .collect();
    if select_options.is_empty() {
        return Vec::new();
    }

    let current_value = match model_override {
        Some(override_ref) => format!("{}/{}", override_ref.profile_name, override_ref.model_id),
        None => format!("{}/{}", raw.active_profile, raw.active_model),
    };
    if !select_options
        .iter()
        .any(|opt| opt.value.0.as_ref() == current_value)
        && !current_value.trim_matches('/').is_empty()
    {
        select_options.insert(
            0,
            SessionConfigSelectOption::new(current_value.clone(), current_value.clone()),
        );
    }

    let active = if select_options
        .iter()
        .any(|opt| opt.value.0.as_ref() == current_value)
    {
        current_value
    } else {
        select_options[0].value.to_string()
    };

    vec![
        SessionConfigOption::select(MODEL_CONFIG_ID, "Model", active, select_options)
            .category(SessionConfigOptionCategory::Model)
            .description("Model used for this session"),
    ]
}

fn build_session_mode_state(commands: &[SessionCommandEntry]) -> Option<SessionModeState> {
    commands
        .iter()
        .any(|cmd| cmd.name == MODE_COMMAND_NAME)
        .then(|| {
            SessionModeState::new(
                "code",
                vec![
                    SessionMode::new("code", "Code")
                        .description("Full coding execution mode with all enabled tools"),
                    SessionMode::new("plan", "Plan")
                        .description("Read-only planning mode for designing before editing"),
                ],
            )
        })
}

fn non_empty_options(options: Vec<SessionConfigOption>) -> Option<Vec<SessionConfigOption>> {
    (!options.is_empty()).then_some(options)
}

fn send_available_commands(
    cx: &ConnectionTo<Client>,
    session_id: &str,
    commands: &[SessionCommandEntry],
) {
    let notif = events::available_commands_notification(session_id, commands);
    let _ = cx.send_notification(AgentNotification::SessionNotification(notif));
}

async fn handle_prompt(
    req: PromptRequest,
    server_app: &Arc<ServerApp>,
    client_caps: ClientUpdateCapabilities,
    cx: &ConnectionTo<Client>,
) -> Result<StopReason, Error> {
    let session_id = SessionId::from(req.session_id.to_string());
    let input = prompt_to_user_input(&req.prompt)?;
    let event_bus = Arc::clone(server_app.event_bus());
    let session_commands = server_app.session_commands().clone();
    let has_session_title = server_app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
        .ok()
        .is_some_and(|model| model.first_user_message().is_some());
    let mut event_rx = event_bus.subscribe_conversation_events(&session_id);

    let (turn_id, mut completion_rx) = match session_commands
        .submit_input_with_completion(session_id.clone(), input)
        .await
        .map_err(handler_error_to_acp)?
    {
        TrackedPromptSubmission::Handled { message, is_error } => {
            let mut forwarder = PromptForwarder {
                acp_session_id: &session_id,
                server_app,
                session_commands: &session_commands,
                client_caps,
                compaction_tracker: CompactionTracker::new("command"),
                has_session_title,
                cx,
            };
            while let Ok(event) = event_rx.try_recv() {
                if event.session_id == session_id && event.turn_id.is_none() {
                    forwarder.forward_event(&event);
                }
            }
            if !message.is_empty() {
                let text = if is_error {
                    format!("[Error] {message}")
                } else {
                    message
                };
                let notif =
                    SessionNotification::new(session_id.to_string(), events::text_chunk(text));
                let _ = cx.send_notification(AgentNotification::SessionNotification(notif));
            }
            return Ok(StopReason::EndTurn);
        },
        TrackedPromptSubmission::Started {
            turn_id,
            completion,
        } => (turn_id, completion),
    };

    let mut accepted_sessions = HashSet::new();
    accepted_sessions.insert(session_id.clone());
    let mut forwarder = PromptForwarder {
        acp_session_id: &session_id,
        server_app,
        session_commands: &session_commands,
        client_caps,
        compaction_tracker: CompactionTracker::new(turn_id.as_str()),
        has_session_title,
        cx,
    };

    let completion = wait_for_turn_completion(&mut event_rx, &mut completion_rx, |event| {
        if event_belongs_to_prompt(&event, &accepted_sessions, &turn_id) {
            forwarder.forward_event(&event);
        }
    })
    .await;
    forwarder.flush(&mut event_rx, &accepted_sessions, &turn_id);
    match completion {
        Ok(TurnCompletion::Completed { finish_reason }) => {
            Ok(stop_reason_from_finish_reason(&finish_reason))
        },
        Ok(TurnCompletion::Failed { error }) => {
            tracing::warn!(error, "ACP prompt turn failed");
            Ok(StopReason::Cancelled)
        },
        Ok(TurnCompletion::Dropped) => Ok(StopReason::Cancelled),
        // `TurnScheduler::abort` settles the active turn out-of-band, so the
        // detached completion watcher exits on `FinishOutcome::Stale` and drops
        // `completion_tx` without sending.
        Err(_) => Ok(StopReason::Cancelled),
    }
}

async fn wait_for_turn_completion(
    event_rx: &mut broadcast::Receiver<Arc<Event>>,
    completion_rx: &mut tokio::sync::oneshot::Receiver<TurnCompletion>,
    mut forward: impl FnMut(Arc<Event>),
) -> Result<TurnCompletion, tokio::sync::oneshot::error::RecvError> {
    let mut receive_events = true;
    loop {
        tokio::select! {
            result = event_rx.recv(), if receive_events => {
                match result {
                    Ok(event) => forward(event),
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            skipped,
                            "ACP event receiver lagged; waiting for turn completion"
                        );
                    },
                    Err(broadcast::error::RecvError::Closed) => {
                        receive_events = false;
                    },
                }
            },
            completion = &mut *completion_rx => return completion,
        }
    }
}

struct PromptForwarder<'a> {
    acp_session_id: &'a SessionId,
    server_app: &'a Arc<ServerApp>,
    session_commands: &'a SessionCommandService,
    client_caps: ClientUpdateCapabilities,
    compaction_tracker: CompactionTracker,
    has_session_title: bool,
    cx: &'a ConnectionTo<Client>,
}

impl PromptForwarder<'_> {
    /// Deterministic flush of queued events after completion signal.
    /// Uses `try_recv` to drain without blocking.
    fn flush(
        &mut self,
        event_rx: &mut broadcast::Receiver<Arc<Event>>,
        accepted_sessions: &HashSet<SessionId>,
        turn_id: &astrcode_core::types::TurnId,
    ) {
        while let Ok(event) = event_rx.try_recv() {
            if event_belongs_to_prompt(&event, accepted_sessions, turn_id) {
                self.forward_event(&event);
            }
        }
    }

    fn forward_event(&mut self, event: &Event) {
        for acp_notif in events::to_session_notifications(
            self.acp_session_id.as_str(),
            &event.payload,
            self.client_caps,
            &mut self.compaction_tracker,
        ) {
            let _ = self
                .cx
                .send_notification(AgentNotification::SessionNotification(acp_notif));
        }

        match &event.payload {
            EventPayload::Durable(DurableEventPayload::ToolApprovalRequested {
                call_id,
                tool_name,
                prompt,
                arguments,
                ..
            }) => {
                forward_tool_approval_request(
                    self.acp_session_id,
                    call_id.as_str(),
                    tool_name,
                    prompt,
                    arguments,
                    self.session_commands,
                    self.cx,
                );
            },
            EventPayload::Durable(DurableEventPayload::SessionModelConfigured { selection }) => {
                let options =
                    build_session_config_options_from_override(self.server_app, selection.as_ref());
                if !options.is_empty() {
                    let notif = SessionNotification::new(
                        self.acp_session_id.to_string(),
                        SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options)),
                    );
                    let _ = self
                        .cx
                        .send_notification(AgentNotification::SessionNotification(notif));
                }
            },
            EventPayload::Durable(DurableEventPayload::UserMessage { text, .. }) => {
                let title = if !self.has_session_title && !text.trim().is_empty() {
                    self.has_session_title = true;
                    Some(inline_preview(text.trim(), MAX_SESSION_TITLE_CHARS))
                } else {
                    None
                };
                let updated_at = Some(format_rfc3339(event.timestamp));
                if let Some(notif) = events::session_info_notification(
                    self.acp_session_id.as_str(),
                    title,
                    updated_at,
                ) {
                    let _ = self
                        .cx
                        .send_notification(AgentNotification::SessionNotification(notif));
                }
            },
            _ => {},
        }
    }
}

fn forward_tool_approval_request(
    session_id: &SessionId,
    call_id: &str,
    tool_name: &str,
    prompt: &str,
    arguments: &serde_json::Value,
    session_commands: &SessionCommandService,
    cx: &ConnectionTo<Client>,
) {
    let title = if prompt.trim().is_empty() {
        events::format_tool_title(tool_name, arguments)
    } else {
        format!("{tool_name}: {}", prompt.trim())
    };
    let locations = events::extract_tool_locations(arguments);
    let mut fields = ToolCallUpdateFields::new()
        .title(Some(title))
        .kind(Some(events::infer_tool_kind(tool_name)))
        .status(Some(ToolCallStatus::Pending))
        .raw_input(Some(arguments.clone()));
    if !locations.is_empty() {
        fields = fields.locations(Some(locations));
    }
    let tool_call = ToolCallUpdate::new(ToolCallId::new(call_id), fields);
    let options = vec![
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_ALLOW_ONCE),
            "Allow once",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_ALLOW_ALWAYS),
            "Allow always",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_REJECT_ONCE),
            "Deny once",
            PermissionOptionKind::RejectOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new(APPROVAL_OPTION_REJECT_ALWAYS),
            "Deny always",
            PermissionOptionKind::RejectAlways,
        ),
    ];

    let request = RequestPermissionRequest::new(session_id.to_string(), tool_call, options);
    let session_commands = session_commands.clone();
    let session_id = session_id.clone();
    let call_id = call_id.to_owned();
    let _ = cx.send_request(request).on_receiving_result(move |result| {
        async move {
            match result {
                Ok(response) => {
                    let decision = permission_response_to_decision(&response);
                    if let Err(error) = session_commands
                        .resolve_tool_approval(&session_id, &call_id, decision)
                        .await
                    {
                        tracing::debug!(
                            %session_id,
                            %call_id,
                            %error,
                            "failed to resolve tool approval from ACP client"
                        );
                    }
                },
                Err(error) => {
                    // Client may not implement `session/request_permission`, or approval
                    // may be resolved by another attached UI (e.g. Desktop). Keep the
                    // ACP connection alive.
                    tracing::debug!(
                        %session_id,
                        %call_id,
                        %error,
                        "ACP client did not complete tool permission request"
                    );
                },
            }
            Ok(())
        }
    });
}

fn permission_response_to_decision(response: &RequestPermissionResponse) -> ApprovalDecision {
    match &response.outcome {
        RequestPermissionOutcome::Selected(selected) => match selected.option_id.0.as_ref() {
            APPROVAL_OPTION_ALLOW_ONCE => ApprovalDecision::AllowOnce,
            APPROVAL_OPTION_ALLOW_ALWAYS => ApprovalDecision::AllowAlways,
            APPROVAL_OPTION_REJECT_ALWAYS => ApprovalDecision::DenyAlways,
            _ => ApprovalDecision::DenyOnce,
        },
        RequestPermissionOutcome::Cancelled | _ => ApprovalDecision::DenyOnce,
    }
}

fn event_belongs_to_prompt(
    event: &Event,
    accepted_sessions: &HashSet<SessionId>,
    turn_id: &astrcode_core::types::TurnId,
) -> bool {
    if !accepted_sessions.contains(&event.session_id) {
        return false;
    }

    event
        .turn_id
        .as_ref()
        .is_none_or(|event_turn_id| event_turn_id == turn_id)
}

fn stop_reason_from_finish_reason(finish_reason: &str) -> StopReason {
    match finish_reason {
        "aborted" | "cancelled" | "interrupted" => StopReason::Cancelled,
        "length" | "max_tokens" => StopReason::MaxTokens,
        "refusal" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}

fn prompt_to_user_input(blocks: &[ContentBlock]) -> Result<UserInput, Error> {
    let mut parts = Vec::new();
    let mut attachments = Vec::new();

    for (index, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::Text(tc) => {
                if !tc.text.is_empty() {
                    parts.push(tc.text.clone());
                }
            },
            ContentBlock::ResourceLink(link) => {
                parts.push(resource_link_text(link));
            },
            ContentBlock::Image(image) => {
                let filename = image
                    .uri
                    .as_deref()
                    .and_then(filename_from_uri)
                    .unwrap_or_else(|| {
                        let ext = image_extension_from_mime(&image.mime_type);
                        format!("image-{}.{ext}", index + 1)
                    });
                attachments.push(MessageAttachment::inline(
                    filename,
                    image.data.clone(),
                    image.mime_type.clone(),
                ));
            },
            ContentBlock::Resource(embedded) => match &embedded.resource {
                EmbeddedResourceResource::TextResourceContents(text) => {
                    let filename = filename_from_uri(&text.uri)
                        .unwrap_or_else(|| format!("resource-{}.txt", index + 1));
                    let media_type = text
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "text/plain".to_string());
                    attachments.push(MessageAttachment::inline(
                        filename,
                        text.text.clone(),
                        media_type,
                    ));
                },
                EmbeddedResourceResource::BlobResourceContents(blob) => {
                    let filename = filename_from_uri(&blob.uri)
                        .unwrap_or_else(|| format!("resource-{}.bin", index + 1));
                    let media_type = blob
                        .mime_type
                        .clone()
                        .unwrap_or_else(|| "application/octet-stream".to_string());
                    attachments.push(MessageAttachment::inline(
                        filename,
                        blob.blob.clone(),
                        media_type,
                    ));
                },
                _ => return Err(unsupported_prompt_block("embedded resource")),
            },
            ContentBlock::Audio(_) => {
                return Err(unsupported_prompt_block("audio"));
            },
            _ => return Err(unsupported_prompt_block("unknown")),
        }
    }

    validate_attachments(&attachments)
        .map_err(|error| Error::invalid_params().data(error.to_string()))?;

    let input = UserInput {
        text: parts.join("\n\n"),
        attachments,
    };
    if !input.can_submit() {
        return Err(Error::invalid_params().data("prompt must contain text, images, or resources"));
    }

    Ok(input)
}

fn filename_from_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let candidate = without_query.rsplit(['/', '\\']).next()?.trim();
    (!candidate.is_empty()).then(|| candidate.to_owned())
}

fn image_extension_from_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

fn resource_link_text(link: &agent_client_protocol::v1::schema::ResourceLink) -> String {
    let label = link.title.as_deref().unwrap_or(&link.name);
    let mut text = format!("[Resource: {label}]\nURI: {}", link.uri);

    if let Some(description) = &link.description {
        text.push_str("\nDescription: ");
        text.push_str(description);
    }

    if let Some(mime_type) = &link.mime_type {
        text.push_str("\nMIME: ");
        text.push_str(mime_type);
    }

    text
}

fn unsupported_prompt_block(kind: &str) -> Error {
    Error::invalid_params().data(format!("ACP prompt {kind} blocks are not supported"))
}

fn handler_error_to_acp(error: HandlerError) -> Error {
    match error {
        HandlerError::TurnAlreadyRunning | HandlerError::CompactBlocked => {
            Error::new(40900, error.to_string())
        },
        HandlerError::NoActiveSession => Error::new(40400, error.to_string()),
        HandlerError::SessionNotFound(_) => Error::new(40401, error.to_string()),
        HandlerError::UnknownCommand(_) | HandlerError::InvalidRequest(_) => {
            Error::invalid_params().data(error.to_string())
        },
        HandlerError::NoActiveTurn
        | HandlerError::SessionManager(_)
        | HandlerError::Session(_)
        | HandlerError::Turn(_)
        | HandlerError::Llm(_)
        | HandlerError::Extension(_)
        | HandlerError::ConfigPublication(_)
        | HandlerError::ApprovalUnavailable(_)
        | HandlerError::SessionClose(_) => Error::internal_error().data(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent_client_protocol::v1::schema::{
        AudioContent, ContentBlock, EmbeddedResource, EmbeddedResourceResource, ImageContent,
        ResourceLink, SelectedPermissionOutcome, TextContent, TextResourceContents,
    };
    use astrcode_core::{
        blob::InlineOrBlob,
        event::{
            DurableEvent, DurableEventPayload, Event, LiveEvent, LiveEventPayload, StoredEvent,
        },
        types::{SessionId, TurnId},
    };

    use super::*;

    fn durable_event(
        session_id: SessionId,
        turn_id: Option<TurnId>,
        payload: DurableEventPayload,
    ) -> Event {
        StoredEvent::new(1, DurableEvent::new(session_id, turn_id, payload)).into()
    }

    fn live_event(
        session_id: SessionId,
        turn_id: Option<TurnId>,
        payload: LiveEventPayload,
    ) -> Event {
        LiveEvent::new(session_id, turn_id, payload).into()
    }

    #[test]
    fn prompt_to_user_input_maps_text_resource_links_images_and_embedded_resources() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("look at this")),
            ContentBlock::ResourceLink(
                ResourceLink::new("notes.md", "file:///workspace/notes.md")
                    .title(Some("Notes".to_string()))
                    .description(Some("project notes".to_string())),
            ),
            ContentBlock::Image(
                ImageContent::new("AQID", "image/png").uri(Some("file:///tmp/shot.png".into())),
            ),
            ContentBlock::Resource(EmbeddedResource::new(
                EmbeddedResourceResource::TextResourceContents(
                    TextResourceContents::new("fn main() {}", "file:///workspace/src/main.rs")
                        .mime_type(Some("text/x-rust".into())),
                ),
            )),
        ];

        let input = prompt_to_user_input(&blocks).unwrap();

        assert!(input.text.contains("look at this"));
        assert!(input.text.contains("[Resource: Notes]"));
        assert!(input.text.contains("file:///workspace/notes.md"));
        assert!(input.text.contains("project notes"));
        assert_eq!(input.attachments.len(), 2);
        assert_eq!(input.attachments[0].filename, "shot.png");
        assert_eq!(input.attachments[0].media_type, "image/png");
        assert_eq!(
            input.attachments[0].data,
            InlineOrBlob::Inline("AQID".into())
        );
        assert_eq!(input.attachments[1].filename, "main.rs");
        assert_eq!(input.attachments[1].media_type, "text/x-rust");
        assert_eq!(
            input.attachments[1].data,
            InlineOrBlob::Inline("fn main() {}".into())
        );
    }

    #[test]
    fn prompt_to_user_input_rejects_audio_and_invalid_image_base64() {
        let audio_err =
            prompt_to_user_input(&[ContentBlock::Audio(AudioContent::new("AA==", "audio/wav"))])
                .unwrap_err();
        assert_eq!(audio_err.code, Error::invalid_params().code);

        let bad_img_err = prompt_to_user_input(&[ContentBlock::Image(ImageContent::new(
            "not-valid-base64!!!",
            "image/png",
        ))])
        .unwrap_err();
        assert_eq!(bad_img_err.code, Error::invalid_params().code);
    }

    #[test]
    fn permission_response_maps_selected_options_and_cancellation() {
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_ALLOW_ONCE
                )),
            )),
            ApprovalDecision::AllowOnce
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_ALLOW_ALWAYS
                )),
            )),
            ApprovalDecision::AllowAlways
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_REJECT_ONCE
                )),
            )),
            ApprovalDecision::DenyOnce
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    APPROVAL_OPTION_REJECT_ALWAYS
                )),
            )),
            ApprovalDecision::DenyAlways
        );
        assert_eq!(
            permission_response_to_decision(&RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            )),
            ApprovalDecision::DenyOnce
        );
    }

    #[test]
    fn parse_model_config_target_supports_default_profile_override_and_preference() {
        assert_eq!(
            parse_model_config_target("default").unwrap(),
            SessionModelTarget::InheritDefault
        );
        assert_eq!(
            parse_model_config_target("openai/gpt-5").unwrap(),
            SessionModelTarget::Explicit(SessionModelOverride {
                profile_name: "openai".into(),
                model_id: "gpt-5".into(),
            })
        );
        assert_eq!(
            parse_model_config_target("gpt-5").unwrap(),
            SessionModelTarget::Preference("gpt-5".into())
        );
        assert!(parse_model_config_target("/missing-profile").is_err());
        assert!(parse_model_config_target("   ").is_err());
    }

    #[test]
    fn event_filter_rejects_other_turn_completion_events() {
        let session_id = SessionId::from("session-1");
        let turn_id = TurnId::from("turn-1");
        let other_turn = TurnId::from("turn-2");
        let event = durable_event(
            session_id.clone(),
            Some(other_turn),
            DurableEventPayload::TurnEnded {
                reason: astrcode_core::event::TurnEndReason::Completed {
                    finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                },
            },
        );

        let mut accepted = HashSet::new();
        accepted.insert(session_id);
        assert!(!event_belongs_to_prompt(&event, &accepted, &turn_id));
    }

    #[test]
    fn event_filter_accepts_an_explicitly_registered_child_session() {
        let parent_session = SessionId::from("parent-1");
        let child_session = SessionId::from("child-1");
        let turn_id = TurnId::from("turn-1");

        let mut accepted = HashSet::new();
        accepted.insert(parent_session.clone());

        let parent_event = live_event(
            parent_session,
            Some(turn_id.clone()),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "msg-1".into(),
                delta: astrcode_core::event::AssistantDelta::Text("hello".into()),
            },
        );
        assert!(event_belongs_to_prompt(&parent_event, &accepted, &turn_id));

        let child_event = live_event(
            child_session.clone(),
            Some(turn_id.clone()),
            LiveEventPayload::AssistantMessageDelta {
                message_id: "msg-2".into(),
                delta: astrcode_core::event::AssistantDelta::Text("world".into()),
            },
        );
        assert!(!event_belongs_to_prompt(&child_event, &accepted, &turn_id));

        accepted.insert(child_session);
        assert!(event_belongs_to_prompt(&child_event, &accepted, &turn_id));
    }

    #[test]
    fn event_filter_rejects_unrelated_session_with_none_turn_id() {
        let session_id = SessionId::from("session-1");
        let unrelated_session = SessionId::from("session-2");
        let turn_id = TurnId::from("turn-1");

        let mut accepted = HashSet::new();
        accepted.insert(session_id);

        // Event from unrelated session with None turn_id should be rejected
        let event = durable_event(unrelated_session, None, DurableEventPayload::TurnStarted);
        assert!(!event_belongs_to_prompt(&event, &accepted, &turn_id));
    }

    #[tokio::test]
    async fn event_stream_failures_do_not_complete_the_prompt() {
        let session_id = SessionId::from("session-1");
        let turn_id = TurnId::from("turn-1");
        let (events_tx, mut event_rx) = broadcast::channel(1);
        events_tx
            .send(Arc::new(live_event(
                session_id.clone(),
                Some(turn_id.clone()),
                LiveEventPayload::AgentRunStarted,
            )))
            .unwrap();
        events_tx
            .send(Arc::new(live_event(
                session_id,
                Some(turn_id),
                LiveEventPayload::AgentRunEnded {
                    reason: astrcode_core::event::TurnEndReason::Completed {
                        finish_reason: astrcode_core::event::TurnCompletionReason::Stop,
                    },
                },
            )))
            .unwrap();
        let event_forwarded = Arc::new(tokio::sync::Notify::new());
        let completion_after_event = Arc::clone(&event_forwarded);
        let (completion_tx, mut completion_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            completion_after_event.notified().await;
            let _ = completion_tx.send(TurnCompletion::Completed {
                finish_reason: "stop".into(),
            });
        });

        let forwarded = Arc::new(AtomicUsize::new(0));
        let forwarded_by_callback = Arc::clone(&forwarded);
        let event_forwarded_by_callback = Arc::clone(&event_forwarded);
        let completion = wait_for_turn_completion(&mut event_rx, &mut completion_rx, move |_| {
            forwarded_by_callback.fetch_add(1, Ordering::Relaxed);
            event_forwarded_by_callback.notify_one();
        })
        .await
        .unwrap();
        assert!(matches!(completion, TurnCompletion::Completed { .. }));
        assert_eq!(
            forwarded.load(Ordering::Relaxed),
            1,
            "latest event should be consumed after lag"
        );

        let (closed_tx, mut closed_rx) = broadcast::channel(1);
        drop(closed_tx);
        let (completion_tx, mut completion_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            tokio::task::yield_now().await;
            let _ = completion_tx.send(TurnCompletion::Dropped);
        });

        let completion = wait_for_turn_completion(&mut closed_rx, &mut completion_rx, |_| {})
            .await
            .unwrap();
        assert!(matches!(completion, TurnCompletion::Dropped));
    }
}
