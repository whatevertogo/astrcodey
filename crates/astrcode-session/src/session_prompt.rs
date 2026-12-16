//! Session prompt 与工具表快照装配服务。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use astrcode_context::prompt_engine::{
    ExtensionPromptBlock, ExtensionSection, GitWorkspaceContext, PromptEngine, SystemPromptInput,
    load_prompt_files,
};
use astrcode_core::{
    config::ModelSelection,
    event::{DurableEventPayload, SystemPromptSource, system_prompt_fingerprint},
    hooks::{HookInput, PromptBuildPayload, RuntimeHookCallContext},
    runtime_ports::{
        PromptContributor, RuntimePortError, ToolCatalogMode, ToolCatalogProvider,
        ToolCatalogScope, TurnExtensionView,
    },
    shell::resolve_shell,
    tool::{SessionToolSelection, ToolPromptMetadata},
    types::*,
};
use astrcode_session_projection::SessionIdentity;

use crate::{
    runtime_stability::{RuntimeStabilityBudget, retry_runtime_snapshot},
    session::Session,
    session_error::SessionError,
    session_lifecycle::resolve_effective_tool_selection,
    tool_registry::ToolRegistry,
};

fn normalize_extra_system_prompt(extra_system_prompt: Option<&str>) -> Option<String> {
    extra_system_prompt.and_then(|prompt| {
        let trimmed = prompt.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

pub(crate) struct PreparedSystemPrompt {
    pub(crate) text: String,
    pub(crate) fingerprint: String,
    pub(crate) resolved_extra: Option<String>,
    pub(crate) loaded_rule_paths: Vec<PathBuf>,
}

pub(crate) struct PreparedRuntimeSnapshot {
    pub(crate) registry: Arc<ToolRegistry>,
    pub(crate) prompt: PreparedSystemPrompt,
    pub(crate) tool_selection: Option<SessionToolSelection>,
}

struct ResolvedToolRegistrySnapshot {
    registry: Arc<ToolRegistry>,
    catalog_revision: u64,
}

impl Session {
    pub(crate) async fn tool_registry_snapshot_for_identity(
        &self,
        runtime_view: &TurnExtensionView,
        identity: &SessionIdentity,
    ) -> Result<(Arc<ToolRegistry>, Option<SessionToolSelection>), SessionError> {
        let tool_selection =
            resolve_effective_tool_selection(self.runtime.store().as_ref(), self.id(), identity)
                .await?;
        let mut stability = RuntimeStabilityBudget::new();
        let scope = ToolCatalogScope {
            working_dir: identity.working_dir.clone(),
            mode: ToolCatalogMode::WithDiscovery,
        };
        let snapshot = resolve_tool_registry_snapshot(
            runtime_view,
            scope,
            tool_selection.as_ref(),
            &mut stability,
        )
        .await?;
        Ok((snapshot.registry, tool_selection))
    }

    pub(crate) async fn prepare_initial_system_prompt(
        &self,
        working_dir: &str,
        model_id: &str,
        parent_session_id: Option<&SessionId>,
        tool_selection: Option<&SessionToolSelection>,
        source_extension: Option<&str>,
        extra_system_prompt: Option<&str>,
    ) -> Result<astrcode_core::event::PersistedSystemPrompt, SessionError> {
        let runtime_view = self.runtime_services.pin_extension_view().await?;
        let planned_store_dir = self
            .runtime
            .store()
            .planned_session_store_dir(self.id(), working_dir, parent_session_id, source_extension)
            .await?;
        let resolved_extra = normalize_extra_system_prompt(extra_system_prompt);
        let hook_call = RuntimeHookCallContext::new(
            self.id().to_string(),
            working_dir,
            ModelSelection::simple(model_id),
            planned_store_dir,
        );
        let (prompt, _tool_snapshot) = build_stable_system_prompt(
            &runtime_view,
            hook_call,
            resolved_extra.as_deref(),
            source_extension,
            parent_session_id,
            tool_selection,
            ToolCatalogMode::RegisteredOnly,
        )
        .await?;
        self.runtime
            .seed_loaded_rule_files(prompt.loaded_rule_paths);
        Ok(astrcode_core::event::PersistedSystemPrompt {
            text: prompt.text,
            fingerprint: prompt.fingerprint,
            extra_system_prompt: prompt.resolved_extra,
            source: SystemPromptSource::Native,
        })
    }

    pub(crate) async fn prepare_runtime_snapshot(
        &self,
        runtime_view: &TurnExtensionView,
        identity: &SessionIdentity,
        extra_system_prompt: Option<&str>,
        hook_call: RuntimeHookCallContext,
    ) -> Result<PreparedRuntimeSnapshot, SessionError> {
        let tool_selection =
            resolve_effective_tool_selection(self.runtime.store().as_ref(), self.id(), identity)
                .await?;
        let (prompt, tool_snapshot) = build_stable_system_prompt(
            runtime_view,
            hook_call,
            extra_system_prompt,
            identity.source_extension.as_deref(),
            identity.parent.as_ref().map(|parent| &parent.session_id),
            tool_selection.as_ref(),
            ToolCatalogMode::WithDiscovery,
        )
        .await?;
        self.runtime
            .seed_loaded_rule_files(prompt.loaded_rule_paths.iter().cloned());
        Ok(PreparedRuntimeSnapshot {
            registry: tool_snapshot.registry,
            prompt,
            tool_selection,
        })
    }

    pub(crate) async fn persist_system_prompt(
        &self,
        prepared: PreparedSystemPrompt,
        stored_fingerprint: Option<&str>,
    ) -> Result<bool, SessionError> {
        if stored_fingerprint == Some(prepared.fingerprint.as_str()) {
            return Ok(false);
        }

        self.emit_durable(
            None,
            DurableEventPayload::SystemPromptConfigured(
                astrcode_core::event::PersistedSystemPrompt {
                    text: prepared.text,
                    fingerprint: prepared.fingerprint,
                    extra_system_prompt: prepared.resolved_extra,
                    source: SystemPromptSource::Native,
                },
            ),
        )
        .await?;
        Ok(true)
    }
}

async fn resolve_tool_registry_snapshot(
    runtime_view: &TurnExtensionView,
    scope: ToolCatalogScope,
    tool_selection: Option<&SessionToolSelection>,
    stability: &mut RuntimeStabilityBudget,
) -> Result<ResolvedToolRegistrySnapshot, SessionError> {
    loop {
        let (registry, revision) =
            build_base_tool_registry(runtime_view.tool_catalog(), &scope).await?;
        let catalog_revision = runtime_view.tool_catalog().revision();
        if revision == catalog_revision {
            let registry = tool_selection
                .map(|selection| registry.filtered(selection))
                .unwrap_or(registry);
            return Ok(ResolvedToolRegistrySnapshot {
                registry: Arc::new(registry),
                catalog_revision,
            });
        }
        retry_runtime_snapshot(stability).await?;
    }
}

/// 解析指定会话用于 provider 请求的 `(eager_tools, deferred_tools)`，与 turn 执行路径完全对齐。
pub async fn resolve_session_tools_for_provider(
    store: &dyn astrcode_storage::SessionStore,
    runtime_services: &crate::SessionRuntimeServices,
    identity: &SessionIdentity,
    activated_deferred_tools: &[String],
    messages: &[Arc<astrcode_core::llm::LlmMessage>],
    supports_native_deferred: bool,
) -> Result<
    (
        Arc<[astrcode_core::tool::ToolDefinition]>,
        Arc<[astrcode_core::tool::ToolDefinition]>,
    ),
    SessionError,
> {
    let runtime_view = runtime_services.pin_extension_view().await?;
    let tool_selection =
        resolve_effective_tool_selection(store, &identity.session_id, identity).await?;
    let mut stability = RuntimeStabilityBudget::new();
    let scope = ToolCatalogScope {
        working_dir: identity.working_dir.clone(),
        mode: ToolCatalogMode::WithDiscovery,
    };
    let snapshot = resolve_tool_registry_snapshot(
        &runtime_view,
        scope,
        tool_selection.as_ref(),
        &mut stability,
    )
    .await?;
    let all_tools = snapshot.registry.list_tool_snapshots();
    let visible: Arc<[astrcode_core::tool::ToolDefinition]> =
        crate::deferred_tools::ToolSnapshot::definitions(
            &crate::deferred_tools::provider_visible_tools(&all_tools, activated_deferred_tools),
        )
        .into();
    let deferred_catalog: Arc<[astrcode_core::tool::ToolDefinition]> =
        crate::deferred_tools::deferred_tool_definitions(&all_tools).into();
    if supports_native_deferred {
        Ok(crate::deferred_tools::split_native_deferred_tools(
            &visible,
            &deferred_catalog,
            messages,
        ))
    } else {
        Ok((visible, Arc::from([])))
    }
}

/// 在 runtime 稳定窗口内解析工具表快照并构建 system prompt；runtime 变更时重试。
async fn build_stable_system_prompt(
    runtime_view: &TurnExtensionView,
    hook_call: RuntimeHookCallContext,
    resolved_extra: Option<&str>,
    source_extension: Option<&str>,
    parent_session_id: Option<&SessionId>,
    tool_selection: Option<&SessionToolSelection>,
    catalog_mode: ToolCatalogMode,
) -> Result<(PreparedSystemPrompt, ResolvedToolRegistrySnapshot), SessionError> {
    let scope = ToolCatalogScope {
        working_dir: hook_call.working_dir().to_string_lossy().into_owned(),
        mode: catalog_mode,
    };
    let mut stability = RuntimeStabilityBudget::new();
    loop {
        let tool_snapshot = resolve_tool_registry_snapshot(
            runtime_view,
            scope.clone(),
            tool_selection,
            &mut stability,
        )
        .await?;
        let (text, fingerprint, loaded_rule_paths) = build_system_prompt(
            runtime_view.prompt_contributor(),
            hook_call.clone(),
            resolved_extra,
            source_extension,
            parent_session_id,
            tool_snapshot.registry.as_ref(),
        )
        .await?;
        if runtime_view.tool_catalog().revision() == tool_snapshot.catalog_revision {
            return Ok((
                PreparedSystemPrompt {
                    text,
                    fingerprint,
                    resolved_extra: resolved_extra.map(str::to_owned),
                    loaded_rule_paths,
                },
                tool_snapshot,
            ));
        }
        retry_runtime_snapshot(&mut stability).await?;
    }
}

async fn build_base_tool_registry(
    tool_catalog: &dyn ToolCatalogProvider,
    scope: &ToolCatalogScope,
) -> Result<(ToolRegistry, u64), RuntimePortError> {
    let mut tool_registry = ToolRegistry::new();
    let catalog = tool_catalog.tool_catalog(scope).await?;
    for diagnostic in &catalog.diagnostics {
        tracing::warn!(
            working_dir = scope.working_dir,
            source = diagnostic.source,
            message = diagnostic.message,
            "tool catalog diagnostic"
        );
    }
    for tool in catalog.tools {
        tool_registry
            .register(tool)
            .map_err(|error| RuntimePortError::Internal(error.to_string()))?;
    }
    Ok((tool_registry, catalog.revision))
}

async fn build_system_prompt(
    prompt_contributor: &dyn PromptContributor,
    hook_call: RuntimeHookCallContext,
    resolved_extra: Option<&str>,
    source_extension: Option<&str>,
    parent_session_id: Option<&SessionId>,
    tool_registry: &ToolRegistry,
) -> Result<(String, String, Vec<PathBuf>), SessionError> {
    let is_subagent = parent_session_id.is_some();
    let working_dir = hook_call.working_dir().to_string_lossy().into_owned();
    let snapshots = tool_registry.list_tool_snapshots();
    let mut tools = Vec::with_capacity(snapshots.len());
    let mut tool_prompt_metadata: HashMap<String, ToolPromptMetadata> = HashMap::new();
    for snapshot in snapshots {
        if let Some(metadata) = snapshot.prompt_metadata {
            tool_prompt_metadata.insert(snapshot.definition.name.clone(), metadata);
        }
        tools.push(snapshot.definition);
    }

    let prompt_ctx = HookInput::new(
        hook_call,
        PromptBuildPayload::new(tools.clone())
            .with_source_extension(source_extension.map(str::to_owned))
            .with_parent_session_id(parent_session_id.cloned()),
    );
    let contributions = prompt_contributor
        .collect_prompt_contributions(prompt_ctx)
        .await?;

    let mut extension_blocks = Vec::new();
    let sections = [
        (
            contributions.system_prompts,
            ExtensionSection::PlatformInstructions,
        ),
        (
            contributions.additional_instructions,
            ExtensionSection::AdditionalInstructions,
        ),
        (contributions.skills, ExtensionSection::Skills),
        (contributions.agents, ExtensionSection::Agents),
    ];
    for (contents, section) in sections {
        extension_blocks.extend(
            contents
                .into_iter()
                .map(|content| ExtensionPromptBlock { section, content }),
        );
    }

    let (prompt_files, git_context, gh_cli_available) = tokio::join!(
        load_prompt_files(&working_dir, !is_subagent),
        load_git_workspace_context(&working_dir),
        is_gh_cli_available(),
    );
    let loaded_rule_paths = prompt_files.loaded_rule_paths;
    let prompt_input = SystemPromptInput {
        working_dir,
        os: std::env::consts::OS.into(),
        shell: resolve_shell().name,
        git_context,
        gh_cli_available,
        identity: prompt_files.identity,
        user_rules: prompt_files.user_rules,
        project_rules: prompt_files.project_rules,
        tools: &tools,
        tool_prompt_metadata,
        extension_blocks,
        extra_instructions: resolved_extra.map(str::to_owned),
    };

    let system_prompt = PromptEngine.assemble(&prompt_input);
    let fingerprint = system_prompt_fingerprint(&system_prompt);
    Ok((system_prompt, fingerprint, loaded_rule_paths))
}

/// 单个 `git` 环境探测子进程的超时上限，避免在大型或网络文件系统仓库中无限期阻塞会话初始化。
const GIT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

async fn load_git_workspace_context(working_dir: &str) -> Option<GitWorkspaceContext> {
    let dir = Path::new(working_dir);
    if !has_git_ancestor(dir).await {
        return None;
    }
    let branch = run_git_trimmed(dir, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
    let (status_output, log_output) = tokio::join!(
        run_git_trimmed(dir, &["status", "--porcelain", "--untracked-files=no"]),
        run_git_trimmed(dir, &["log", "-n", "3", "--oneline", "--no-decorate"]),
    );
    let is_dirty = status_output.is_some_and(|output| !output.is_empty());
    let recent_commits = log_output
        .map(|output| {
            output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(|line| line.chars().take(120).collect::<String>())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(GitWorkspaceContext {
        branch: Some(branch),
        is_dirty,
        recent_commits,
    })
}

async fn has_git_ancestor(working_dir: &Path) -> bool {
    for ancestor in working_dir.ancestors() {
        if tokio::fs::try_exists(ancestor.join(".git"))
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

async fn run_git_trimmed(working_dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("-C")
        .arg(working_dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // Prevent console window popups when spawned from the Windows GUI HTTP server process.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = match tokio::time::timeout(GIT_PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return None,
        Err(_) => {
            tracing::warn!(
                working_dir = %working_dir.display(),
                ?args,
                timeout_ms = GIT_PROBE_TIMEOUT.as_millis(),
                "git workspace probe timed out; skipping git prompt context"
            );
            return None;
        },
    };
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Some(text)
}

async fn is_gh_cli_available() -> bool {
    static AVAILABLE: tokio::sync::OnceCell<bool> = tokio::sync::OnceCell::const_new();
    *AVAILABLE
        .get_or_init(|| async {
            tokio::task::spawn_blocking(probe_gh_cli_on_path)
                .await
                .unwrap_or(false)
        })
        .await
}

fn probe_gh_cli_on_path() -> bool {
    let names: &[&str] = if cfg!(windows) {
        &["gh.exe", "gh"]
    } else {
        &["gh"]
    };
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| names.iter().any(|name| dir.join(name).is_file()))
    })
}
