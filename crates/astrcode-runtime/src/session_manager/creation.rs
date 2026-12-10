//! Root session creation and initial model selection.

use std::sync::Arc;

use astrcode_core::{
    config::SessionModelOverride,
    tool::{CreateRootSessionRequest, SessionToolSelection},
    types::SessionId,
};
use astrcode_session::{Session, SessionCreateParams, SessionError};

use super::{SessionManager, SessionManagerError};

fn resolve_root_model_override(
    preference: Option<String>,
    runtime_services: &astrcode_session::SessionRuntimeServices,
) -> Result<Option<SessionModelOverride>, SessionManagerError> {
    let Some(preference) = preference
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && value != "inherit")
    else {
        return Ok(None);
    };
    runtime_services
        .resolve_model_preference(&preference)
        .map(Some)
        .map_err(SessionManagerError::InvalidRequest)
}

impl SessionManager {
    #[cfg(any(test, feature = "testing"))]
    pub async fn create(&self, working_dir: &str) -> Result<Session, SessionManagerError> {
        self.create_with_tool_selection(working_dir, None).await
    }

    pub(crate) async fn create_with_tool_selection(
        &self,
        working_dir: &str,
        tool_selection: Option<&SessionToolSelection>,
    ) -> Result<Session, SessionManagerError> {
        self.create_root_with_options(working_dir, tool_selection, None, None, None)
            .await
    }

    /// 创建扩展持有的顶层会话(宿主入口:`SessionOperations::create_root_session`)。
    pub(crate) async fn create_for_extension(
        &self,
        request: CreateRootSessionRequest,
    ) -> Result<Session, SessionManagerError> {
        let model_override =
            resolve_root_model_override(request.model_preference, &self.runtime_services)?;
        self.create_root_with_options(
            &request.working_dir,
            request.tool_selection.as_ref(),
            request.source_extension,
            model_override,
            request.system_prompt,
        )
        .await
    }

    async fn create_root_with_options(
        &self,
        working_dir: &str,
        tool_selection: Option<&SessionToolSelection>,
        source_extension: Option<String>,
        model_override: Option<SessionModelOverride>,
        extra_system_prompt: Option<String>,
    ) -> Result<Session, SessionManagerError> {
        let working_dir = working_dir.to_owned();
        let tool_selection = tool_selection.cloned();
        let sid = astrcode_core::types::new_session_id();
        self.run_creation_transaction(sid, "root session", move |manager, sid| async move {
            manager
                .create_root_transaction(
                    sid,
                    working_dir,
                    tool_selection,
                    source_extension,
                    model_override,
                    extra_system_prompt,
                )
                .await
        })
        .await
    }

    async fn create_root_transaction(
        &self,
        sid: SessionId,
        working_dir: String,
        tool_selection: Option<SessionToolSelection>,
        source_extension: Option<String>,
        model_override: Option<SessionModelOverride>,
        extra_system_prompt: Option<String>,
    ) -> Result<Session, SessionManagerError> {
        let runtime = self.runtime_for(&sid);
        let creation = runtime.begin_creation();
        let publication = self
            .event_sink
            .defer_publication(sid.clone())
            .map_err(SessionError::from)?;
        let model_id = model_override
            .as_ref()
            .map(|ov| ov.model_id.clone())
            .unwrap_or_else(|| self.runtime_services.read_effective().llm.model_id.clone());
        let session = match Session::create_with_params(SessionCreateParams {
            working_dir,
            model_id,
            model_override,
            parent_session_id: None,
            tool_selection,
            source_extension,
            extra_system_prompt,
            initial_system_prompt: None,
            runtime,
            runtime_services: Arc::clone(&self.runtime_services),
        })
        .await
        {
            Ok(session) => session,
            Err(error) => {
                if matches!(&error, SessionError::EventPublish(_)) {
                    if let Err(compensation_error) = self.discard_failed_creation(&sid).await {
                        tracing::warn!(
                            session_id = %sid,
                            error = %error,
                            compensation_error = %compensation_error,
                            "failed to fully compensate root session creation"
                        );
                    }
                } else {
                    self.runtime_services.session_resources().cleanup(&sid);
                }
                return Err(error.into());
            },
        };

        self.finalize_session_creation(session, creation, publication, "root session")
            .await
    }
}
