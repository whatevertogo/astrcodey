//! 各 HTTP 路由按职责分组的子模块。

use astrcode_core::config::Config;
use astrcode_protocol::events::ClientNotification;
use astrcode_runtime::config_manager::{ConfigUpdateError, PreparedConfigError};
use axum::response::Response;

use super::{HttpState, bad_request_response, internal_error_response};

pub(in crate::http) mod channels_config;
pub(in crate::http) mod config;
pub(in crate::http) mod event_consumers;
pub(in crate::http) mod extensions;
pub(in crate::http) mod filesystem;
pub(in crate::http) mod lifecycle;
pub(in crate::http) mod models;
pub(in crate::http) mod sessions;
pub(in crate::http) mod ui_kit;

pub(in crate::http) struct ConfigRequestError {
    pub(in crate::http) code: &'static str,
    pub(in crate::http) message: String,
}

impl ConfigRequestError {
    pub(in crate::http) fn new(code: &'static str, message: impl ToString) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

pub(in crate::http) struct ConfigUpdateHttpError(Box<Response>);

impl ConfigUpdateHttpError {
    pub(in crate::http) fn into_response(self) -> Response {
        *self.0
    }
}

pub(in crate::http) fn config_update_error_response<E>(
    error: ConfigUpdateError<E>,
    store_error_code: &'static str,
    mutation_response: impl FnOnce(E) -> Response,
) -> Response {
    match error {
        ConfigUpdateError::Mutation(error) => mutation_response(error),
        ConfigUpdateError::Resolve(error) => bad_request_response("invalid_config", error),
        ConfigUpdateError::Provider(error) => bad_request_response("invalid_provider", error),
        ConfigUpdateError::ExtensionValidation(error) => {
            bad_request_response("invalid_extension_config", error)
        },
        ConfigUpdateError::ExtensionCandidate(error) => {
            internal_error_response("extension_candidate_failed", error)
        },
        ConfigUpdateError::Store(error) => internal_error_response(store_error_code, error),
        ConfigUpdateError::Transaction(error) => {
            internal_error_response("config_publication_failed", error)
        },
    }
}

fn infallible_mutation_response(infallible: std::convert::Infallible) -> Response {
    match infallible {}
}

pub(in crate::http) fn prepared_config_error_response(
    error: PreparedConfigError,
    store_error_code: &'static str,
) -> Response {
    config_update_error_response(error, store_error_code, infallible_mutation_response)
}

pub(in crate::http) async fn update_config<T>(
    state: &HttpState,
    update: impl FnOnce(&mut Config) -> Result<T, ConfigRequestError>,
) -> Result<T, ConfigUpdateHttpError> {
    let result = state
        .app
        .runtime()
        .config_manager()
        .update_and_save(update)
        .await
        .map_err(|error| {
            ConfigUpdateHttpError(Box::new(config_update_error_response(
                error,
                "save_failed",
                |error| bad_request_response(error.code, error.message),
            )))
        })?;
    Ok(result)
}

async fn reload_extension_registry(state: &HttpState) -> Vec<String> {
    let errors = state.app.runtime().reload_extensions().await;
    state
        .app
        .event_bus()
        .send_notification(ClientNotification::ExtensionRegistryChanged);
    for error in &errors {
        tracing::warn!("extension reload error: {error}");
    }
    errors
}
