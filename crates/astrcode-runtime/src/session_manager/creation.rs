//! Root session creation and initial model selection.

use astrcode_core::{
    config::SessionModelOverride,
    tool::{CreateRootSessionRequest, SessionToolSelection},
    types::SessionId,
};
use astrcode_session::{Session, SessionCreateParams};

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
        let model_id = model_override
            .as_ref()
            .map(|ov| ov.model_id.clone())
            .unwrap_or_else(|| self.runtime_services.read_effective().llm.model_id.clone());
        let created_working_dir = working_dir.clone();
        let (session, creation, publication) = self
            .create_session_with_guards(&sid, "root session", |runtime, runtime_services| {
                SessionCreateParams {
                    working_dir,
                    model_id,
                    model_override,
                    parent_session_id: None,
                    tool_selection,
                    source_extension,
                    extra_system_prompt,
                    initial_system_prompt: None,
                    runtime,
                    runtime_services,
                }
            })
            .await?;

        self.finalize_session_creation(
            session,
            created_working_dir,
            creation,
            publication,
            "root session",
        )
        .await
    }
}
