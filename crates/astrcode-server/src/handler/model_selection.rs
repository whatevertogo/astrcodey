//! 交互式模型选择流程。

use std::sync::Arc;

use astrcode_core::{
    config::{SessionModelOverride, SessionModelTarget},
    types::SessionId,
};
use astrcode_protocol::{
    commands::UiResponseValue,
    events::{ClientNotification, UiRequestKind},
};
use astrcode_runtime::{
    config_manager::{ConfigManager, ConfigUpdateError},
    session_command_service::SessionCommandService,
};

use super::HandlerError;

const TARGET_REQUEST_ID: &str = "model.target";
const MODEL_REQUEST_ID: &str = "model.model";
const CURRENT_SESSION_OPTION: &str = "Current session";
const GLOBAL_DEFAULT_OPTION: &str = "Global default";
const FOLLOW_GLOBAL_DEFAULT_OPTION: &str = "Follow global default";

/// 模型选择目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::handler) enum ModelTarget {
    CurrentSession,
    GlobalDefault,
}

/// 当前等待客户端响应的步骤。
#[derive(Debug, Clone)]
pub(in crate::handler) enum ModelSelectionStep {
    Target {
        session_id: Option<SessionId>,
    },
    Model {
        target: ModelTarget,
        session_id: Option<SessionId>,
    },
}

impl ModelSelectionStep {
    pub(in crate::handler) fn request_id(&self) -> &'static str {
        match self {
            Self::Target { .. } => TARGET_REQUEST_ID,
            Self::Model { .. } => MODEL_REQUEST_ID,
        }
    }
}

pub(in crate::handler) struct ModelSelectionTransition {
    pub next_step: Option<ModelSelectionStep>,
    pub notification: ClientNotification,
}

pub(in crate::handler) struct ModelSelectionController {
    flow: ModelSelectionFlow,
    pending: Option<ModelSelectionStep>,
}

impl ModelSelectionController {
    pub(super) fn new(
        config_manager: Arc<ConfigManager>,
        session_commands: SessionCommandService,
    ) -> Self {
        Self {
            flow: ModelSelectionFlow::new(config_manager, session_commands),
            pending: None,
        }
    }

    pub(super) fn start(&mut self, session_id: Option<SessionId>) -> ClientNotification {
        self.pending = Some(ModelSelectionStep::Target { session_id });
        ModelSelectionFlow::target_request()
    }

    pub(super) async fn handle_response(
        &mut self,
        request_id: String,
        value: UiResponseValue,
    ) -> Result<ClientNotification, HandlerError> {
        let Some(step) = self.pending.take() else {
            return Err(HandlerError::InvalidRequest(format!(
                "No pending UI request: {request_id}"
            )));
        };

        if step.request_id() != request_id {
            self.pending = Some(step);
            return Err(HandlerError::InvalidRequest(format!(
                "Unexpected UI response request ID: {request_id}"
            )));
        }

        let transition = self.flow.advance(step, value).await?;
        self.pending = transition.next_step;
        Ok(transition.notification)
    }
}

struct ModelSelectionFlow {
    config_manager: Arc<ConfigManager>,
    session_commands: SessionCommandService,
}

impl ModelSelectionFlow {
    fn new(config_manager: Arc<ConfigManager>, session_commands: SessionCommandService) -> Self {
        Self {
            config_manager,
            session_commands,
        }
    }

    fn target_request() -> ClientNotification {
        select_request(
            TARGET_REQUEST_ID,
            "Select which scope to configure:",
            vec![CURRENT_SESSION_OPTION.into(), GLOBAL_DEFAULT_OPTION.into()],
        )
    }

    async fn advance(
        &self,
        step: ModelSelectionStep,
        response: UiResponseValue,
    ) -> Result<ModelSelectionTransition, HandlerError> {
        match step {
            ModelSelectionStep::Target { session_id } => {
                let target = parse_target(response)?;
                if target == ModelTarget::CurrentSession && session_id.is_none() {
                    return Err(HandlerError::InvalidRequest(
                        "No active session for session-scoped model selection".into(),
                    ));
                }
                Ok(ModelSelectionTransition {
                    next_step: Some(ModelSelectionStep::Model { target, session_id }),
                    notification: self.model_request(target)?,
                })
            },
            ModelSelectionStep::Model { target, session_id } => {
                let selected = selected_value(response);
                let content = match target {
                    ModelTarget::CurrentSession => {
                        let sid = session_id.ok_or_else(|| {
                            HandlerError::InvalidRequest(
                                "No active session for session-scoped model selection".into(),
                            )
                        })?;
                        if selected == FOLLOW_GLOBAL_DEFAULT_OPTION {
                            let info = self
                                .session_commands
                                .configure_session_model(&sid, SessionModelTarget::InheritDefault)
                                .await?;
                            format!(
                                "Current session model set to follow global default ({}/{}). It \
                                 will work for next turn.",
                                info.profile_name, info.model_id
                            )
                        } else {
                            let (profile, model) = parse_model_option(&selected)?;
                            let info = self
                                .session_commands
                                .configure_session_model(
                                    &sid,
                                    SessionModelTarget::Explicit(SessionModelOverride {
                                        profile_name: profile,
                                        model_id: model,
                                    }),
                                )
                                .await?;
                            format!(
                                "Current session model set to {}/{}. It will work for next turn.",
                                info.profile_name, info.model_id
                            )
                        }
                    },
                    ModelTarget::GlobalDefault => {
                        let (profile, model) = parse_model_option(&selected)?;
                        self.apply_global_default(&profile, &model).await?;
                        format!(
                            "Global default model set to {}/{}. It will work for next turn.",
                            profile, model
                        )
                    },
                };
                Ok(ModelSelectionTransition {
                    next_step: None,
                    notification: ClientNotification::ExtensionCommandResult {
                        command_name: "model".into(),
                        content,
                        is_error: false,
                    },
                })
            },
        }
    }

    async fn apply_global_default(&self, profile: &str, model: &str) -> Result<(), HandlerError> {
        self.config_manager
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

    fn model_request(&self, target: ModelTarget) -> Result<ClientNotification, HandlerError> {
        let config = self.config_manager.raw_config_snapshot();
        let models: Vec<String> = config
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
        let mut options = models;
        if let Some(position) = options.iter().position(|model| model == &active) {
            options.remove(position);
            options.insert(0, active);
        }
        if target == ModelTarget::CurrentSession {
            options.insert(0, FOLLOW_GLOBAL_DEFAULT_OPTION.into());
        }

        let prompt = match target {
            ModelTarget::CurrentSession => "Select a model for the current session:",
            ModelTarget::GlobalDefault => "Select a model for the global default:",
        };
        Ok(select_request(MODEL_REQUEST_ID, prompt, options))
    }
}

fn parse_model_option(selected: &str) -> Result<(String, String), HandlerError> {
    let Some((profile, model)) = selected.split_once('/') else {
        return Err(HandlerError::InvalidRequest(format!(
            "Invalid model selection: {selected}"
        )));
    };
    if profile.is_empty() || model.is_empty() {
        return Err(HandlerError::InvalidRequest(format!(
            "Invalid model selection: {selected}"
        )));
    }
    Ok((profile.to_string(), model.to_string()))
}

fn parse_target(response: UiResponseValue) -> Result<ModelTarget, HandlerError> {
    match selected_value(response).as_str() {
        CURRENT_SESSION_OPTION => Ok(ModelTarget::CurrentSession),
        GLOBAL_DEFAULT_OPTION => Ok(ModelTarget::GlobalDefault),
        selected => Err(HandlerError::InvalidRequest(format!(
            "Invalid model target selection: {selected}"
        ))),
    }
}

fn selected_value(response: UiResponseValue) -> String {
    let UiResponseValue::Select { selected } = response;
    selected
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

fn select_request(
    request_id: &str,
    message: impl Into<String>,
    options: Vec<String>,
) -> ClientNotification {
    ClientNotification::UiRequest {
        request_id: request_id.into(),
        kind: UiRequestKind::Select,
        message: message.into(),
        options: Some(options),
        timeout_secs: 300,
    }
}
