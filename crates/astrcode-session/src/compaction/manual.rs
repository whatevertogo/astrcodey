//! Idle session 的 manual compact 入口。

use std::sync::Arc;

use astrcode_core::compaction::CompactStrategy;

use super::pipeline::{CompactionPipeline, CompactionPipelineOutcome};
use crate::{
    SessionError,
    deferred_tools::{ToolSnapshot, deferred_tool_definitions, provider_visible_tools},
    projection_context::context_snapshot,
    session::Session,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManualCompactionOutcome {
    Compacted { messages_removed: usize },
    Skipped { message: String },
}

/// 压缩空闲 session。调用方必须在整个 await 期间持有 session operation guard。
pub async fn compact_manual_session(
    session: &Session,
    keep_recent_turns: Option<usize>,
) -> Result<ManualCompactionOutcome, SessionError> {
    let runtime_services = session.runtime_services();
    let (runtime_generation, runtime_view) = runtime_services.pin_turn_generation().await?;
    let extension_runner = runtime_view.turn_hooks_arc();
    let (llm, hook_call, pre_hook_messages, tools, deferred_catalog) = {
        let state = session.read_model().await?;
        let (llm, selection) = runtime_generation
            .resolve_session_llm(&state.identity)
            .map_err(SessionError::ModelResolution)?;
        let hook_call = astrcode_core::hooks::RuntimeHookCallContext::new(
            session.id().to_string(),
            state.identity.working_dir.clone(),
            selection,
            session.session_store_dir().await?,
        )
        .with_llm_provider(Arc::clone(&llm));
        let pre_hook_messages = context_snapshot(&state).messages;
        let activated_deferred = state.model_context.activated_deferred_tools.clone();
        let identity = state.identity.clone();
        drop(state);
        let (tool_registry, _) = session
            .tool_registry_snapshot_for_identity(&runtime_view, &identity)
            .await?;
        let snapshots = tool_registry.list_tool_snapshots();
        let visible = provider_visible_tools(&snapshots, &activated_deferred);
        let tools = Arc::from(ToolSnapshot::definitions(&visible));
        let deferred_catalog = Arc::from(deferred_tool_definitions(&snapshots));
        (llm, hook_call, pre_hook_messages, tools, deferred_catalog)
    };

    let outcome = CompactionPipeline {
        session,
        llm,
        context_settings: &runtime_generation.effective().context,
        extension_runner: extension_runner.as_ref(),
        hook_call,
        pre_hook_messages,
        tools,
        deferred_catalog,
        strategy: CompactStrategy::Manual { keep_recent_turns },
        keep_recent_turns_override: None,
        use_llm: true,
        pre_tokens_hint: None,
    }
    .run()
    .await;

    match outcome {
        CompactionPipelineOutcome::Compacted {
            messages_removed, ..
        } => Ok(ManualCompactionOutcome::Compacted { messages_removed }),
        CompactionPipelineOutcome::Skipped { message, .. } => {
            Ok(ManualCompactionOutcome::Skipped { message })
        },
        CompactionPipelineOutcome::Failed { error, .. } => Err(error),
    }
}
