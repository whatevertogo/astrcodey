//! ACP v1 session lifecycle and configuration RPC handlers.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use agent_client_protocol::{
    Client, Error,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CloseSessionRequest, CloseSessionResponse, ConfigOptionUpdate, CurrentModeUpdate,
            DeleteSessionRequest, DeleteSessionResponse, ListSessionsRequest, ListSessionsResponse,
            LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
            ResumeSessionRequest, ResumeSessionResponse, SessionConfigOption,
            SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectOption,
            SessionId as AcpSessionId, SessionInfo, SessionMode, SessionModeState,
            SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
            SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
        },
    },
};
use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    types::SessionId,
};
use astrcode_runtime::{
    HandlerError,
    session_command_contract::{CommandInvocation, SessionCommandEntry},
};

use super::{events, handler_error_to_acp, send_session_notification};
use crate::{bootstrap::RuntimeApp, http::ConversationTimelineReader};

const MODEL_CONFIG_ID: &str = "model";
const MODEL_DEFAULT_VALUE: &str = "default";
const MODE_COMMAND_NAME: &str = "mode";
const MODE_EXTENSION_ID: &str = "astrcode-mode";
const DEFAULT_MODE_ID: &str = "code";
const LIST_SESSIONS_PAGE_SIZE: usize = 100;

/// Session-scoped mode, model config, and slash-command state shared by
/// `session/new`, `session/load`, and `session/resume`.
struct SessionControls {
    commands: Vec<SessionCommandEntry>,
    modes: Option<SessionModeState>,
    config_options: Option<Vec<SessionConfigOption>>,
}

impl SessionControls {
    async fn load(
        server_app: &RuntimeApp,
        session_id: &SessionId,
        working_dir: &str,
        model_override: Option<&SessionModelOverride>,
    ) -> Self {
        let commands = server_app
            .session_commands()
            .command_list_for_working_dir(working_dir, false)
            .await
            .commands;
        let current_mode = if commands.iter().any(|cmd| cmd.name == MODE_COMMAND_NAME) {
            load_persisted_session_mode(server_app, session_id).await
        } else {
            DEFAULT_MODE_ID.to_owned()
        };
        let modes = build_session_mode_state(&commands, &current_mode);
        let config_options = non_empty_options(build_session_config_options_from_override(
            server_app,
            model_override,
        ));
        Self {
            commands,
            modes,
            config_options,
        }
    }

    fn emit_available_commands(&self, cx: &ConnectionTo<Client>, session_id: &str) {
        send_session_notification(
            cx,
            events::available_commands_notification(session_id, &self.commands),
        );
    }
}

pub(super) async fn handle_new_session(
    server_app: &RuntimeApp,
    req: NewSessionRequest,
    responder: Responder<NewSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let working_dir = req.cwd.to_string_lossy().to_string();
    let session_id = match server_app
        .session_commands()
        .create_session(working_dir.clone(), None)
        .await
    {
        Ok(id) => id,
        Err(error) => return responder.respond_with_error(handler_error_to_acp(error)),
    };

    let model_override = server_app
        .runtime()
        .session_manager()
        .read_model(&session_id)
        .await
        .ok()
        .and_then(|model| model.identity.model_override.clone());
    let controls = SessionControls::load(
        server_app,
        &session_id,
        &working_dir,
        model_override.as_ref(),
    )
    .await;
    let acp_sid = AcpSessionId::new(session_id.to_string());
    let response = NewSessionResponse::new(acp_sid.clone())
        .modes(controls.modes.clone())
        .config_options(controls.config_options.clone());
    responder.respond(response)?;
    controls.emit_available_commands(cx, acp_sid.0.as_ref());
    Ok(())
}

pub(super) async fn handle_list_sessions(
    server_app: &RuntimeApp,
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

async fn open_existing_session<Resp: agent_client_protocol::JsonRpcResponse>(
    server_app: &RuntimeApp,
    acp_session_id: &AcpSessionId,
    replay_history: bool,
    responder: Responder<Resp>,
    cx: &ConnectionTo<Client>,
    build_response: impl FnOnce(Option<SessionModeState>, Option<Vec<SessionConfigOption>>) -> Resp,
) -> agent_client_protocol::Result<()> {
    let session_id = SessionId::from(acp_session_id.to_string());
    let read_model = match server_app
        .session_commands()
        .resume_session(&session_id)
        .await
    {
        Ok(model) => model,
        Err(error) => return responder.respond_with_error(handler_error_to_acp(error)),
    };

    if replay_history {
        for notification in
            events::replay_read_model_notifications(acp_session_id.0.as_ref(), &read_model)
        {
            send_session_notification(cx, notification);
        }
    }

    let controls = SessionControls::load(
        server_app,
        &session_id,
        &read_model.identity.working_dir,
        read_model.identity.model_override.as_ref(),
    )
    .await;
    let response = build_response(controls.modes.clone(), controls.config_options.clone());
    responder.respond(response)?;
    controls.emit_available_commands(cx, acp_session_id.0.as_ref());
    Ok(())
}

pub(super) async fn handle_load_session(
    server_app: &RuntimeApp,
    req: LoadSessionRequest,
    responder: Responder<LoadSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    open_existing_session(
        server_app,
        &req.session_id,
        true,
        responder,
        cx,
        |modes, config_options| {
            LoadSessionResponse::new()
                .modes(modes)
                .config_options(config_options)
        },
    )
    .await
}

pub(super) async fn handle_resume_session(
    server_app: &RuntimeApp,
    req: ResumeSessionRequest,
    responder: Responder<ResumeSessionResponse>,
    cx: &ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    open_existing_session(
        server_app,
        &req.session_id,
        false,
        responder,
        cx,
        |modes, config_options| {
            ResumeSessionResponse::new()
                .modes(modes)
                .config_options(config_options)
        },
    )
    .await
}

pub(super) async fn handle_close_session(
    server_app: &RuntimeApp,
    req: CloseSessionRequest,
) -> Result<CloseSessionResponse, Error> {
    let session_id = SessionId::from(req.session_id.to_string());
    match server_app
        .session_commands()
        .abort_session(&session_id)
        .await
    {
        Ok(()) | Err(HandlerError::NoActiveTurn | HandlerError::SessionNotFound(_)) => {
            Ok(CloseSessionResponse::new())
        },
        Err(error) => Err(handler_error_to_acp(error)),
    }
}

pub(super) async fn handle_delete_session(
    server_app: &RuntimeApp,
    timeline: Option<&dyn ConversationTimelineReader>,
    req: DeleteSessionRequest,
) -> Result<DeleteSessionResponse, Error> {
    let session_id = SessionId::from(req.session_id.to_string());
    server_app
        .session_commands()
        .delete_session(&session_id)
        .await
        .map_err(handler_error_to_acp)?;
    if let Some(timeline) = timeline {
        timeline.invalidate_session(&session_id).await;
    }
    Ok(DeleteSessionResponse::new())
}

pub(super) async fn handle_set_mode(
    server_app: &RuntimeApp,
    req: SetSessionModeRequest,
    responder: Responder<SetSessionModeResponse>,
    cx: &ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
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
            send_session_notification(
                cx,
                SessionNotification::new(
                    req.session_id.to_string(),
                    SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(req.mode_id)),
                ),
            );
            Ok(())
        },
        Err(error) => responder.respond_with_error(handler_error_to_acp(error)),
    }
}

pub(super) async fn handle_set_config_option(
    server_app: &Arc<RuntimeApp>,
    req: SetSessionConfigOptionRequest,
    responder: Responder<SetSessionConfigOptionResponse>,
    cx: &ConnectionTo<Client>,
) -> agent_client_protocol::Result<()> {
    let acp_sid = req.session_id.to_string();
    let config_options = match apply_model_config_option(server_app, req).await {
        Ok(options) => options,
        Err(error) => return responder.respond_with_error(error),
    };

    responder.respond(SetSessionConfigOptionResponse::new(config_options.clone()))?;
    if !config_options.is_empty() {
        send_session_notification(
            cx,
            SessionNotification::new(
                acp_sid,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(config_options)),
            ),
        );
    }
    Ok(())
}

async fn apply_model_config_option(
    server_app: &RuntimeApp,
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

pub(super) fn build_session_config_options_from_override(
    server_app: &RuntimeApp,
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
    let active = if select_options
        .iter()
        .any(|opt| opt.value.0.as_ref() == current_value)
    {
        current_value
    } else if !current_value.trim_matches('/').is_empty() {
        select_options.insert(
            0,
            SessionConfigSelectOption::new(current_value.clone(), current_value.clone()),
        );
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

fn parse_model_config_target(raw: &str) -> Result<SessionModelTarget, Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::invalid_params().data("model value must not be empty"));
    }
    if trimmed == MODEL_DEFAULT_VALUE {
        return Ok(SessionModelTarget::InheritDefault);
    }
    if trimmed.contains('/') {
        let Some((profile_name, model_id)) =
            astrcode_core::config::parse_profile_model_spec(trimmed)
        else {
            return Err(Error::invalid_params().data(format!("invalid model selector '{raw}'")));
        };
        return Ok(SessionModelTarget::Explicit(SessionModelOverride {
            profile_name: profile_name.to_owned(),
            model_id: model_id.to_owned(),
        }));
    }
    Ok(SessionModelTarget::Preference(trimmed.to_owned()))
}

async fn load_persisted_session_mode(server_app: &RuntimeApp, session_id: &SessionId) -> String {
    let Ok(Some(store_dir)) = server_app
        .runtime()
        .event_store()
        .session_store_dir(session_id)
        .await
    else {
        return DEFAULT_MODE_ID.to_owned();
    };
    let state_path =
        astrcode_core::config::defaults::extension_data_dir(&store_dir, MODE_EXTENSION_ID)
            .join("mode")
            .join("mode-state.json");
    let Ok(raw) = tokio::fs::read_to_string(&state_path).await else {
        return DEFAULT_MODE_ID.to_owned();
    };
    #[derive(serde::Deserialize)]
    struct PersistedModeState {
        current_mode: String,
    }
    serde_json::from_str::<PersistedModeState>(&raw)
        .ok()
        .map(|state| state.current_mode.trim().to_owned())
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| DEFAULT_MODE_ID.to_owned())
}

fn build_session_mode_state(
    commands: &[SessionCommandEntry],
    current_mode_id: &str,
) -> Option<SessionModeState> {
    commands
        .iter()
        .any(|cmd| cmd.name == MODE_COMMAND_NAME)
        .then(|| {
            let active_mode = if current_mode_id.trim().is_empty() {
                DEFAULT_MODE_ID.to_owned()
            } else {
                current_mode_id.trim().to_owned()
            };
            SessionModeState::new(
                active_mode,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
