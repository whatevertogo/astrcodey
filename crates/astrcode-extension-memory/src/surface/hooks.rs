//! Hook handlers for Memory v2:
//! - `PromptBuild` (fail-closed lineage + L1/L1.5 system prompt injection)
//! - `BeforeProviderRequest` (provider activity TTL tracking + hiding disallowed memory tools)
//! - `ProviderContribution` (L2 ephemeral `AppendMessages` + durable `acknowledge` usage bump)
//! - `TurnEnd` (dirty tracking + deterministic "别记住" `suppressed_ranges` persistence)
//! - `PostCompact` (async compacted-range extraction with H1 `source_seq` prefix anchor)
//! - `SessionShutdown` (final extraction + volatile state cleanup)
//! - `SessionDeleted` (metadata cleanup; preserves records)
//! - `ProjectDeleted` (Windows-safe SQLite shutdown + project directory removal)

use std::{collections::HashMap, sync::Arc};

use astrcode_extension_sdk::{
    extension::{
        BeforeProviderRequestHandler, ExtensionCall, ExtensionError, HookResult, LifecycleContext,
        LifecycleHandler, PostCompactContext, PostCompactHandler, PreparedProviderContribution,
        PreparedProviderEffect, PromptBuildContext, PromptBuildHandler, PromptContributions,
        ProviderContext, ProviderContributionHandler, ProviderContributionId,
        ProviderRequestEffect, ProviderSettlementContext,
    },
    llm::{LlmMessage, LlmRole},
    wire::session::HostSessionEventsPageRequest,
};

use crate::{
    access::{AccessController, project_key_opt},
    config::{EXTENSION_ID, ExtractMode},
    model::{Scope, TimeRange, new_record_id},
    pipeline::{
        MemoryRuntime,
        extract::{ExtractionJob, latest_user_message_text},
    },
    policy::{
        L1_TOPIC_INDEX_TOKEN_BUDGET, L2FormatItem, combine_profile_text, format_l1_prompt,
        format_l2_recalled_memory_with_context, is_do_not_remember_intent, render_topic_index,
    },
    retrieval::{RecallRequest, recall},
    store::{
        reader::{get_profile, list_active_topic_candidates, list_session_digests},
        writer::WriteCommand,
    },
};

const MEMORY_TOOL_NAMES: &[&str] = &[
    "memory_save",
    "memory_search",
    "memory_forget",
    "history_search",
];

pub(crate) struct MemoryPromptBuildHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl PromptBuildHandler for MemoryPromptBuildHandler {
    async fn handle(&self, ctx: PromptBuildContext) -> Result<PromptContributions, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(PromptContributions::default());
        };

        let binding = state
            .access
            .record_prompt_build_lineage(
                &state.store,
                Some(ctx.host()),
                ctx.session_id().as_str(),
                ctx.working_dir(),
                ctx.source_extension(),
                ctx.parent_session_id().map(|id| id.as_str()),
            )
            .await;

        // Fail-closed (§3.3): never inject into channels or other extension sessions.
        if !AccessController::should_memory_auto_inject(&binding) {
            return Ok(PromptContributions::default());
        }

        let cfg = state.config_snapshot();
        let (owner_profile, mut topic_candidates) = state
            .store
            .read_global(|conn| {
                let prof = get_profile(conn, &Scope::owner())?;
                let cands = list_active_topic_candidates(conn, &Scope::owner())?;
                Ok((prof, cands))
            })
            .await
            .unwrap_or((None, Vec::new()));

        let (project_profile, project_digests, project_topic_candidates) =
            if let Some(ref pk) = binding.project_key {
                if let Ok(Some(handle)) = state.store.open_project_if_exists(pk).await {
                    // Schedule async M6 code-ref verification without blocking PromptBuild.
                    state.schedule_code_ref_check(pk.clone(), ctx.working_dir().to_path_buf());
                    let scope = Scope::project(pk);
                    state
                        .store
                        .read(&handle, move |conn| {
                            let prof = get_profile(conn, &scope)?;
                            let digests = list_session_digests(conn, &scope, 8)?;
                            let cands = list_active_topic_candidates(conn, &scope)?;
                            Ok((prof, digests, cands))
                        })
                        .await
                        .unwrap_or((None, Vec::new(), Vec::new()))
                } else {
                    (None, Vec::new(), Vec::new())
                }
            } else {
                (None, Vec::new(), Vec::new())
            };

        topic_candidates.extend(project_topic_candidates);
        let mut rendered_corpus = String::new();
        if let Some(body) = combine_profile_text(owner_profile.as_ref()) {
            rendered_corpus.push_str(&body);
            rendered_corpus.push('\n');
        }
        if let Some(body) = combine_profile_text(project_profile.as_ref()) {
            rendered_corpus.push_str(&body);
        }
        let topic_index = render_topic_index(
            &topic_candidates,
            &rendered_corpus,
            L1_TOPIC_INDEX_TOKEN_BUDGET,
        );

        let mut contributions = PromptContributions::default();
        if let Some(prompt_block) = format_l1_prompt(
            owner_profile.as_ref(),
            project_profile.as_ref(),
            topic_index.as_deref(),
            &project_digests,
            cfg.l15_project_token_budget,
        ) {
            contributions.system_prompts.push(prompt_block);
        }
        Ok(contributions)
    }
}

pub(crate) struct MemoryBeforeProviderRequestHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl BeforeProviderRequestHandler for MemoryBeforeProviderRequestHandler {
    async fn handle(&self, ctx: ProviderContext) -> Result<ProviderRequestEffect, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(ProviderRequestEffect::Allow);
        };

        // Track provider call timestamp for H1 prompt-cache TTL window (§8.5).
        state.record_provider_activity(ctx.session_id().as_str());

        let tools = ctx.tools();
        if !tools
            .iter()
            .any(|t| MEMORY_TOOL_NAMES.contains(&t.name.as_str()))
        {
            return Ok(ProviderRequestEffect::Allow);
        }

        let binding = state
            .access
            .resolve_session_binding(
                &state.store,
                Some(ctx.host()),
                ctx.session_id().as_str(),
                Some(ctx.working_dir()),
            )
            .await;
        let policy = AccessController::tool_policy(&binding, Some(ctx.working_dir()));

        let needs_filter = tools.iter().any(|t| {
            MEMORY_TOOL_NAMES.contains(&t.name.as_str()) && !policy.is_tool_visible(&t.name)
        });
        if !needs_filter {
            return Ok(ProviderRequestEffect::Allow);
        }

        let filtered = tools
            .iter()
            .filter(|t| {
                !MEMORY_TOOL_NAMES.contains(&t.name.as_str()) || policy.is_tool_visible(&t.name)
            })
            .cloned()
            .collect();
        Ok(ProviderRequestEffect::ReplaceTools { tools: filtered })
    }
}

pub(crate) struct MemoryProviderContributionHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl ProviderContributionHandler for MemoryProviderContributionHandler {
    async fn prepare(
        &self,
        ctx: ProviderContext,
    ) -> Result<Option<PreparedProviderContribution>, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(None);
        };
        let cfg = state.config_snapshot();
        if !cfg.l2_auto_recall {
            return Ok(None);
        }

        // Only recall on the user-message step (avoid injecting on tool-loop follow-up steps, §7).
        if !ctx
            .shared_messages()
            .last()
            .is_some_and(|m| m.role == LlmRole::User)
        {
            return Ok(None);
        }

        let binding = state
            .access
            .resolve_session_binding(
                &state.store,
                Some(ctx.host()),
                ctx.session_id().as_str(),
                Some(ctx.working_dir()),
            )
            .await;
        if !AccessController::should_memory_auto_inject(&binding) {
            return Ok(None);
        }

        let Some(query) = latest_user_message_text(ctx.shared_messages()) else {
            return Ok(None);
        };

        let mut scopes = vec![Scope::owner()];
        if let Some(ref pk) = binding.project_key {
            scopes.push(Scope::project(pk));
        }

        let exclude_ids = state.already_injected_l2_ids(ctx.session_id().as_str());
        let emb = state.active_embedding();
        let outcome = match recall(
            &state.store,
            emb.as_ref(),
            &cfg,
            &RecallRequest {
                scopes: scopes.clone(),
                query,
                time_range: TimeRange::default(),
                topic_filter: None,
                kind_filter: None,
                include_history: false,
                token_budget: Some(cfg.l2_token_budget),
                max_items: 8,
                exclude_record_ids: exclude_ids,
                apply_gate: true,
                skip_if_empty_tokens: true,
            },
        )
        .await
        {
            Ok(out) => out,
            Err(error) => {
                tracing::debug!(%error, "L2 auto-recall failed; continuing without recall");
                return Ok(None);
            },
        };

        if outcome.hits.is_empty() {
            return Ok(None);
        }

        // Deduplicate against text already present in L1 owner/project profiles (§7).
        let profile_corpus = load_l1_profile_corpus(&state, binding.project_key.as_deref()).await;
        let filtered_hits: Vec<L2FormatItem> = outcome
            .hits
            .into_iter()
            .filter(|h| {
                let c = h.record.content.trim();
                !c.is_empty() && !profile_corpus.contains(c)
            })
            .map(|h| L2FormatItem {
                record: h.record,
                recently_superseded_predecessor: h.recently_superseded_predecessor,
            })
            .collect();

        let Some(block) = format_l2_recalled_memory_with_context(
            &filtered_hits,
            &outcome.expanded_episodes,
            cfg.enable_timeline_ordering,
        ) else {
            return Ok(None);
        };

        let contribution_id = new_record_id();
        let staged: Vec<(Scope, String)> = filtered_hits
            .iter()
            .map(|item| (item.record.scope.clone(), item.record.id.clone()))
            .collect();
        state.stage_l2_contribution(ctx.session_id().as_str(), &contribution_id, staged);

        tracing::debug!(
            session_id = %ctx.session_id(),
            candidates = outcome.debug.len(),
            injected = filtered_hits.len(),
            episodes = outcome.expanded_episodes.len(),
            "prepared L2 ephemeral memory contribution"
        );

        // Must use `AppendMessages` (NEVER `ReplaceMessages`) to preserve ConversationPrefix cache (§7).
        Ok(Some(PreparedProviderContribution::new(
            ProviderContributionId::new(contribution_id),
            PreparedProviderEffect::AppendMessages(vec![LlmMessage::user(block)]),
        )))
    }

    async fn acknowledge(&self, ctx: ProviderSettlementContext) -> Result<(), ExtensionError> {
        if let Some(state) = self.runtime.state_opt() {
            state
                .acknowledge_l2_contribution(
                    ctx.session_id().as_str(),
                    ctx.contribution_id().as_str(),
                )
                .await;
        }
        Ok(())
    }
}

pub(crate) struct MemoryTurnEndHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemoryTurnEndHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(HookResult::Allow);
        };
        let binding = state
            .access
            .resolve_session_binding(
                &state.store,
                Some(ctx.host()),
                ctx.session_id().as_str(),
                Some(ctx.working_dir()),
            )
            .await;
        let record_suppression = AccessController::should_record_do_not_remember(&binding);
        let auto_extract = AccessController::should_memory_auto_extract(&binding);
        if !record_suppression && !auto_extract {
            return Ok(HookResult::Allow);
        }

        // Structural "这段别记" suppression (§8.2): unified across coding root sessions AND
        // channels Owner DM root sessions so `suppressed_ranges` is recorded once in memory.
        if record_suppression
            && let Some(exchange) = ctx.last_exchange()
            && is_do_not_remember_intent(&exchange.user_message)
            && let Some((seq_from, seq_to)) = resolve_turn_event_range(
                ctx.host(),
                ctx.session_id().as_str(),
                exchange.user_message_id.as_ref().map(|m| m.as_str()),
                exchange.assistant_message_id.as_ref().map(|m| m.as_str()),
            )
            .await
        {
            let sid = ctx.session_id().to_string();
            let _ = state
                .store
                .global()
                .writer()
                .send_and_wait(|reply| WriteCommand::AddSuppressedRange {
                    session_id: sid,
                    seq_from,
                    seq_to,
                    reason: "do_not_remember_intent".into(),
                    reply,
                })
                .await;
            tracing::info!(
                session_id = %ctx.session_id(),
                seq_from,
                seq_to,
                "recorded suppressed_range for do-not-remember turn"
            );
        }

        if auto_extract {
            state.mark_session_dirty(ctx.session_id().as_str(), binding.project_key);
        }
        Ok(HookResult::Allow)
    }
}

pub(crate) struct MemoryPostCompactHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl PostCompactHandler for MemoryPostCompactHandler {
    async fn handle(&self, ctx: PostCompactContext) -> Result<(), ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(());
        };
        let cfg = state.config_snapshot();
        if !cfg.auto_extract || cfg.extract_mode == ExtractMode::Manual {
            return Ok(());
        }
        let binding = state
            .access
            .resolve_session_binding(
                &state.store,
                Some(ctx.host()),
                ctx.session_id().as_str(),
                Some(ctx.working_dir()),
            )
            .await;
        if !AccessController::should_memory_auto_extract(&binding) {
            return Ok(());
        }

        // In `daily` mode (default), only record the session as pending for the next daily
        // consolidation batch instead of issuing an immediate background LLM call.
        if cfg.extract_mode == ExtractMode::Daily {
            state.mark_session_dirty(ctx.session_id().as_str(), binding.project_key);
            return Ok(());
        }

        let source_seq = match ctx.host().session_inspect() {
            Ok(inspect) => inspect
                .read_model(ctx.session_id().as_str())
                .await
                .ok()
                .and_then(|out| out.read_model.compactions.last().map(|c| c.source_seq)),
            Err(_) => None,
        };

        let mut target_scopes = vec![Scope::owner()];
        if let Some(pk) = binding.project_key {
            target_scopes.push(Scope::project(pk));
        }

        // Enqueue asynchronously so compaction is never blocked (§8.1).
        state.enqueue_extraction(ExtractionJob {
            session_id: ctx.session_id().to_string(),
            target_scopes,
            seq_from: None,
            seq_to: source_seq,
            filter_message_ids: None,
            prefix_cursor: source_seq,
            speakers: HashMap::new(),
            custom_instructions: None,
            surface: None,
            caller_extension_id: EXTENSION_ID.to_owned(),
            trigger: "post_compact".to_owned(),
            prefix_cache_warm: true,
        });
        Ok(())
    }
}

pub(crate) struct MemorySessionShutdownHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemorySessionShutdownHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(HookResult::Allow);
        };
        let cfg = state.config_snapshot();
        let sid = ctx.session_id().as_str();
        let binding = state
            .access
            .resolve_session_binding(&state.store, Some(ctx.host()), sid, Some(ctx.working_dir()))
            .await;

        if cfg.auto_extract && AccessController::should_memory_auto_extract(&binding) {
            match cfg.extract_mode {
                ExtractMode::Daily => {
                    // Keep the session queued in `pending_daily_sessions` for the daily batch.
                    state.mark_session_dirty(sid, binding.project_key.clone());
                },
                ExtractMode::Idle => {
                    let mut target_scopes = vec![Scope::owner()];
                    if let Some(pk) = binding.project_key.clone() {
                        target_scopes.push(Scope::project(pk));
                    }
                    let warm = state.is_prefix_cache_warm(sid, cfg.prefix_cache_ttl_secs);
                    state.enqueue_extraction(ExtractionJob {
                        session_id: sid.to_owned(),
                        target_scopes,
                        seq_from: None,
                        seq_to: None,
                        filter_message_ids: None,
                        prefix_cursor: None,
                        speakers: HashMap::new(),
                        custom_instructions: None,
                        surface: None,
                        caller_extension_id: EXTENSION_ID.to_owned(),
                        trigger: "session_shutdown".to_owned(),
                        prefix_cache_warm: warm,
                    });
                },
                ExtractMode::Manual => {},
            }
        }

        state.clear_session_runtime_state(sid);
        Ok(HookResult::Allow)
    }
}

pub(crate) struct MemorySessionDeletedHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemorySessionDeletedHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        if let Some(state) = self.runtime.state_opt() {
            let sid = ctx.session_id().to_string();
            state.clear_session_runtime_state(&sid);
            state.remove_pending_daily_session(&sid);
            let _ = state
                .store
                .global()
                .writer()
                .send_and_wait(|reply| WriteCommand::DeleteSessionMetadata {
                    session_id: sid,
                    reply,
                })
                .await;
        }
        Ok(HookResult::Allow)
    }
}

pub(crate) struct MemoryProjectDeletedHandler {
    pub runtime: Arc<MemoryRuntime>,
}

#[async_trait::async_trait]
impl LifecycleHandler for MemoryProjectDeletedHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let Some(state) = self.runtime.state_opt() else {
            return Ok(HookResult::Allow);
        };
        let project_key = ctx
            .metadata()
            .and_then(|m| m.get("projectKey").and_then(|v| v.as_str()))
            .map(str::to_owned)
            .or_else(|| project_key_opt(ctx.working_dir()));

        if let Some(key) = project_key
            && let Err(error) = state.store.delete_project_memory(&key).await
        {
            tracing::warn!(project_key = %key, %error, "failed to delete project memory on ProjectDeleted");
        }
        Ok(HookResult::Allow)
    }
}

async fn load_l1_profile_corpus(
    state: &crate::pipeline::MemoryState,
    project_key: Option<&str>,
) -> String {
    let mut corpus = String::new();
    if let Ok(Some(owner)) = state
        .store
        .read_global(|conn| get_profile(conn, &Scope::owner()))
        .await
        && let Some(text) = combine_profile_text(Some(&owner))
    {
        corpus.push_str(&text);
        corpus.push('\n');
    }
    if let Some(pk) = project_key
        && let Ok(Some(handle)) = state.store.open_project_if_exists(pk).await
    {
        let scope = Scope::project(pk);
        if let Ok(Some(proj)) = state
            .store
            .read(&handle, move |conn| get_profile(conn, &scope))
            .await
            && let Some(text) = combine_profile_text(Some(&proj))
        {
            corpus.push_str(&text);
        }
    }
    corpus
}

async fn resolve_turn_event_range(
    host: &astrcode_extension_sdk::host::ExtensionHost,
    session_id: &str,
    user_message_id: Option<&str>,
    assistant_message_id: Option<&str>,
) -> Option<(u64, u64)> {
    let inspect = host.session_inspect().ok()?;
    let rm = inspect.read_model(session_id).await.ok()?.read_model;
    let latest_seq = rm.latest_seq.unwrap_or(0);
    if latest_seq == 0 {
        return None;
    }

    let mut min_seq: Option<u64> = None;
    let mut max_seq: Option<u64> = None;

    for m in &rm.messages {
        let mid = m.message_id.as_deref();
        if (user_message_id.is_some() && mid == user_message_id)
            || (assistant_message_id.is_some() && mid == assistant_message_id)
        {
            min_seq = Some(min_seq.map_or(m.updated_seq, |cur| cur.min(m.updated_seq)));
            max_seq = Some(max_seq.map_or(m.updated_seq, |cur| cur.max(m.updated_seq)));
        }
    }

    if let (Some(from), Some(to)) = (min_seq, max_seq) {
        return Some((from, to.max(latest_seq)));
    }

    // Fallback: scan the tail of events_page for the user_message_id.
    let start_cursor = latest_seq.saturating_sub(40);
    if let Ok(page) = inspect
        .events_page(HostSessionEventsPageRequest {
            session_id: session_id.to_owned(),
            cursor: (start_cursor > 0).then(|| start_cursor.to_string()),
            limit: 60,
        })
        .await
    {
        for ev in &page.events {
            let mid = ev.payload.get("message_id").and_then(|v| v.as_str());
            if user_message_id.is_some() && mid == user_message_id {
                return Some((ev.seq, latest_seq));
            }
        }
    }
    Some((latest_seq.saturating_sub(2), latest_seq))
}
