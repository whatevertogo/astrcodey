//! Session prompt 与工具表快照装配服务。

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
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
            parent_session_id.is_some(),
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
        let is_subagent = identity.parent.is_some();
        let tool_selection =
            resolve_effective_tool_selection(self.runtime.store().as_ref(), self.id(), identity)
                .await?;
        let (prompt, tool_snapshot) = build_stable_system_prompt(
            runtime_view,
            hook_call,
            extra_system_prompt,
            is_subagent,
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

/// 在 runtime 稳定窗口内解析工具表快照并构建 system prompt；runtime 变更时重试。
async fn build_stable_system_prompt(
    runtime_view: &TurnExtensionView,
    hook_call: RuntimeHookCallContext,
    resolved_extra: Option<&str>,
    is_subagent: bool,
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
            is_subagent,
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
    is_subagent: bool,
    tool_registry: &ToolRegistry,
) -> Result<(String, String, Vec<PathBuf>), SessionError> {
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

    let prompt_ctx = HookInput::new(hook_call, PromptBuildPayload::new(tools.clone()));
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

    let (prompt_files, git_context) = tokio::join!(
        load_prompt_files(&working_dir, !is_subagent),
        load_git_workspace_context(&working_dir),
    );
    let current_date = jiff::Timestamp::now()
        .to_string()
        .split('T')
        .next()
        .map(str::to_owned);
    let loaded_rule_paths = prompt_files.loaded_rule_paths;
    let prompt_input = SystemPromptInput {
        working_dir,
        os: std::env::consts::OS.into(),
        shell: resolve_shell().name,
        current_date,
        git_context,
        gh_cli_available: is_gh_cli_available(),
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

async fn load_git_workspace_context(working_dir: &str) -> Option<GitWorkspaceContext> {
    let dir = PathBuf::from(working_dir);
    tokio::task::spawn_blocking(move || read_git_workspace_context(&dir))
        .await
        .ok()
        .flatten()
}

fn read_git_workspace_context(working_dir: &Path) -> Option<GitWorkspaceContext> {
    // Skip subprocess overhead completely outside Git repositories.
    if !working_dir.ancestors().any(|dir| dir.join(".git").exists()) {
        return None;
    }
    let branch = run_git_trimmed(working_dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let is_dirty = run_git_trimmed(
        working_dir,
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .is_some_and(|output| !output.is_empty());
    let recent_commits = run_git_trimmed(
        working_dir,
        &["log", "-n", "3", "--oneline", "--no-decorate"],
    )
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

fn run_git_trimmed(working_dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(working_dir)
        .args(args)
        .stdin(std::process::Stdio::null());
    // Prevent console window popups when spawned from the Windows GUI HTTP server process.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Some(text)
}

fn is_gh_cli_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let names: &[&str] = if cfg!(windows) {
            &["gh.exe", "gh"]
        } else {
            &["gh"]
        };
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path)
                .any(|dir| names.iter().any(|name| dir.join(name).is_file()))
        })
    })
}
