//! Cache-aligned session prefix assembly for extension LLM calls (`HostLlmChatRequest.sessionPrefix`).

use std::sync::{Arc, Weak};

use astrcode_core::{llm::provider_visible_messages, types::SessionId};
use astrcode_extensions::{PreparedSessionPrefix, SessionPrefixError, SessionPrefixResolver};
use astrcode_session::{
    SessionRuntimeServices, hydrate_messages_for_store, resolve_session_tools_for_provider,
};
use astrcode_storage::{SessionStore, StorageError};

use crate::child_session::completed_fork_prefix;

pub(crate) struct RuntimeSessionPrefixResolver {
    event_store: Arc<dyn SessionStore>,
    /// Weak reference breaks the `ExtensionRunner -> HostRouter -> SessionPrefixResolver ->
    /// SessionRuntimeServices -> ExtensionRunner` Arc cycle on shutdown.
    runtime_services: Weak<SessionRuntimeServices>,
}

impl RuntimeSessionPrefixResolver {
    pub(crate) fn new(
        event_store: Arc<dyn SessionStore>,
        runtime_services: Weak<SessionRuntimeServices>,
    ) -> Self {
        Self {
            event_store,
            runtime_services,
        }
    }
}

#[async_trait::async_trait]
impl SessionPrefixResolver for RuntimeSessionPrefixResolver {
    async fn resolve_session_prefix(
        &self,
        session_id: &SessionId,
        cursor: Option<&str>,
    ) -> Result<PreparedSessionPrefix, SessionPrefixError> {
        let model = match cursor.map(str::trim).filter(|c| !c.is_empty()) {
            Some(raw_cursor) => {
                let target_seq: u64 = raw_cursor
                    .parse()
                    .map_err(|_| SessionPrefixError::InvalidCursor(raw_cursor.to_owned()))?;
                let events = self
                    .event_store
                    .replay_events_active_or_recycled(session_id)
                    .await
                    .map_err(map_storage_err)?;
                let truncated: Vec<_> = events
                    .into_iter()
                    .filter(|event| event.seq <= target_seq)
                    .collect();
                Arc::new(
                    astrcode_session_projection::replay(session_id.clone(), &truncated)
                        .map_err(|error| SessionPrefixError::Internal(error.to_string()))?,
                )
            },
            None => self
                .event_store
                .session_read_model_active_or_recycled(session_id)
                .await
                .map_err(map_storage_err)?,
        };

        let runtime_services = self
            .runtime_services
            .upgrade()
            .ok_or_else(|| SessionPrefixError::Internal("runtime services unavailable".into()))?;
        let (provider, model_label) = resolve_provider(&runtime_services, &model.identity)?;

        let fork_messages = completed_fork_prefix(&model.model_context.messages);
        let visible = provider_visible_messages(
            fork_messages
                .into_iter()
                .map(|message| message.message)
                .collect(),
        );
        let system_messages =
            astrcode_context::prompt_engine::system_messages_from_prompt(&model.system_prompt.text);
        let mut raw_messages = Vec::with_capacity(visible.len() + system_messages.len());
        raw_messages.extend(system_messages.into_iter().map(Arc::new));
        raw_messages.extend(visible.into_iter().map(Arc::new));

        let hydrated =
            hydrate_messages_for_store(self.event_store.as_ref(), session_id, raw_messages)
                .await
                .map_err(|error| SessionPrefixError::Internal(error.to_string()))?;

        let (tools, deferred_tools) = resolve_session_tools_for_provider(
            self.event_store.as_ref(),
            &runtime_services,
            &model.identity,
            &model.model_context.activated_deferred_tools,
            &hydrated,
            provider.supports_native_deferred_tools(),
        )
        .await
        .map_err(|error| SessionPrefixError::Internal(error.to_string()))?;

        let durable_prefix_len = hydrated.len();
        Ok(PreparedSessionPrefix {
            provider,
            model_label,
            messages: hydrated,
            tools,
            deferred_tools,
            durable_prefix_len,
        })
    }
}

fn resolve_provider(
    runtime_services: &SessionRuntimeServices,
    identity: &astrcode_session_projection::SessionIdentity,
) -> Result<(Arc<dyn astrcode_core::llm::LlmProvider>, String), SessionPrefixError> {
    if let Some(override_ref) = &identity.model_override {
        let (provider, selection) = runtime_services
            .live_model_resolver()
            .resolve(&override_ref.profile_name, &override_ref.model_id)
            .map_err(SessionPrefixError::Internal)?;
        return Ok((provider, selection.model));
    }
    let provider = runtime_services.live_llm();
    let label = if identity.model_id.is_empty() {
        runtime_services.read_effective().llm.model_id.clone()
    } else {
        identity.model_id.clone()
    };
    Ok((provider, label))
}

fn map_storage_err(error: StorageError) -> SessionPrefixError {
    match error {
        StorageError::NotFound(id) => SessionPrefixError::NotFound(id.into_string()),
        other => SessionPrefixError::Internal(other.to_string()),
    }
}
