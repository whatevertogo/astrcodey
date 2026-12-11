//! Bundled MCP extension.
//!
//! MCP servers are discovered from Astrcode-owned config files and exposed as
//! ordinary bundled extension tools. The extension owns a persistent process
//! pool and initializes servers for the startup workspace with the extension.

use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    sync::{Arc, Mutex},
    time::Duration,
};

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        DiscoveredTool, Extension, ExtensionCapability, ExtensionError, ExtensionManifest,
        ExtensionStartContext, ExtensionStopContext, HookMode, HookResult, LifecycleContext,
        LifecycleEvent, LifecycleHandler, Registrar, ToolContext, ToolDiscovery,
        ToolDiscoveryContext, ToolDiscoveryHandler, ToolHandler, ToolPlanContext,
    },
    tool::{
        ToolDefinition, ToolExecutionPolicy, ToolExecutionResult, ToolOrigin, ToolPlan,
        ToolPromptMetadata, ToolResult, tool_metadata,
    },
};
use serde_json::json;
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    config::{McpConfig, McpServerConfig},
    names::build_tool_name,
    pool::McpProcessPool,
    protocol::{McpTool, render_call_content},
    search::{ToolSearchArgs, search_mcp_tools},
};

mod config;
mod http_client;
mod names;
mod pool;
mod protocol;
mod search;

const EXTENSION_ID: &str = "astrcode-mcp";
const TOOL_SEARCH_TOOL_NAME: &str = "tool_search_tool";
const MCP_DEFERRED_GROUP: &str = "mcp";
/// 少工具阈值惰性：MCP 工具总数不超过该值时直接常驻 `tools[]`，免去 `tool_search_tool`
/// 额外一轮往返与首次激活时的前缀缓存击穿。
const DEFERRED_MCP_THRESHOLD: usize = 5;
const POOL_TIMEOUT: Duration = Duration::from_secs(20);

// ─── Extension entry point ────────────────────────────────────────────────

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(McpExtension {
        shared: Arc::new(McpShared::new(McpProcessPool::new(POOL_TIMEOUT))),
    })
}

struct McpExtension {
    shared: Arc<McpShared>,
}

#[async_trait::async_trait]
impl Extension for McpExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::WorkspaceRead)
            .capability(ExtensionCapability::ProcessSpawn)
            .capability(ExtensionCapability::NetworkClient)
            .build()
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let shared = Arc::clone(&self.shared);
        let startup_working_dir = ctx
            .startup_working_dir()
            .map(|path| path.to_string_lossy().into_owned());
        ctx.tasks().spawn("mcp-warm", async move {
            match startup_working_dir {
                Some(working_dir) => shared.refresh_workspace(&working_dir).await,
                None => shared.refresh_global().await,
            }
        });
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.shared.pool.shutdown().await;
        self.shared.clear().await;
        Ok(())
    }

    async fn health(&self) -> Result<(), ExtensionError> {
        self.shared
            .pool
            .health()
            .await
            .map_err(|error| ExtensionError::Internal(error.to_string()))
    }

    fn register(&self, reg: &mut Registrar) {
        let lifecycle_handler = Arc::new(McpWorkspaceLifecycleHandler {
            shared: Arc::clone(&self.shared),
        });
        reg.on_lifecycle(
            LifecycleEvent::SessionStart,
            HookMode::NonBlocking,
            0,
            lifecycle_handler.clone(),
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionResume,
            HookMode::NonBlocking,
            0,
            lifecycle_handler,
        );
        reg.on_lifecycle(
            LifecycleEvent::SessionShutdown,
            HookMode::Advisory,
            0,
            Arc::new(McpSessionShutdownHandler {
                shared: Arc::clone(&self.shared),
            }),
        );
        reg.tool_discovery(Arc::new(McpToolDiscovery {
            shared: self.shared.clone(),
        }));
    }
}

struct McpWorkspaceLifecycleHandler {
    shared: Arc<McpShared>,
}

#[async_trait::async_trait]
impl LifecycleHandler for McpWorkspaceLifecycleHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let working_dir = ctx.working_dir().to_string_lossy();
        self.shared
            .note_session_active(ctx.session_id().as_str(), &working_dir);
        self.shared.refresh_workspace(&working_dir).await;
        Ok(HookResult::Allow)
    }
}

struct McpSessionShutdownHandler {
    shared: Arc<McpShared>,
}

#[async_trait::async_trait]
impl LifecycleHandler for McpSessionShutdownHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        let working_dir = ctx.working_dir().to_string_lossy();
        self.shared
            .evict_session(ctx.session_id().as_str(), &working_dir)
            .await;
        Ok(HookResult::Allow)
    }
}

// ─── Shared Cache ───────────────────────────────────────────────────────

/// MCP discovery result cache + process pool, shared between tool discovery
/// and tool execution.
///
/// Cache is keyed by working_dir. Startup/session hooks prefill entries; tool
/// discovery synchronously fills only a cache miss.
struct McpShared {
    cache: Mutex<HashMap<String, Arc<McpCacheEntry>>>,
    active_sessions: Mutex<HashMap<String, HashSet<String>>>,
    refresh_locks: AsyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    pool: McpProcessPool,
}

struct McpCacheEntry {
    config_fingerprint: u64,
    discovery_failed: bool,
    servers: Vec<McpServerConfig>,
    /// normalized tool name -> (server config, original tool name)
    tool_lookup: HashMap<String, (McpServerConfig, String)>,
    /// search candidates for tool_search_tool
    candidates: Vec<ToolDefinition>,
    diagnostics: Vec<String>,
}

impl McpShared {
    fn new(pool: McpProcessPool) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            active_sessions: Mutex::new(HashMap::new()),
            refresh_locks: AsyncMutex::new(HashMap::new()),
            pool,
        }
    }

    fn note_session_active(&self, session_id: &str, working_dir: &str) {
        self.active_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(working_dir.to_owned())
            .or_default()
            .insert(session_id.to_owned());
    }

    async fn evict_session(&self, session_id: &str, working_dir: &str) {
        let should_evict = {
            let mut active = self
                .active_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(sessions) = active.get_mut(working_dir) {
                sessions.remove(session_id);
                if sessions.is_empty() {
                    active.remove(working_dir);
                    true
                } else {
                    false
                }
            } else {
                true
            }
        };
        if !should_evict {
            return;
        }
        let remaining_servers = {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.remove(working_dir);
            cache
                .values()
                .flat_map(|entry| entry.servers.iter().cloned())
                .collect::<Vec<_>>()
        };
        self.refresh_locks.lock().await.remove(working_dir);
        self.pool.retain_servers(&remaining_servers).await;
    }

    fn get_entry(&self, working_dir: &str) -> Option<Arc<McpCacheEntry>> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(working_dir)
            .cloned()
    }

    fn store(&self, working_dir: &str, entry: McpCacheEntry) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(working_dir.to_string(), Arc::new(entry));
    }

    async fn clear(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.active_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.refresh_locks.lock().await.clear();
    }

    async fn refresh_global(&self) {
        let config = config::load_global_only_async().await;
        self.refresh_if_stale("", || config).await;
    }

    async fn refresh_workspace(&self, working_dir: &str) {
        let config = config::load_config_async(working_dir).await;
        self.refresh_if_stale(working_dir, || config).await;
    }

    async fn refresh_if_stale<F>(&self, working_dir: &str, load_config: F)
    where
        F: FnOnce() -> McpConfig + Send,
    {
        // 当前磁盘读取成本可接受；若 tool discovery 频繁触达此路径，再加 mtime 缓存。
        let config = load_config();
        let previous = self.get_entry(working_dir);
        if previous.as_ref().is_some_and(|entry| {
            entry.config_fingerprint == config.fingerprint && !entry.discovery_failed
        }) {
            return;
        }
        let refresh_lock = {
            let mut refresh_locks = self.refresh_locks.lock().await;
            refresh_locks
                .entry(working_dir.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _refresh = refresh_lock.lock().await;
        let current = self.get_entry(working_dir);
        let refreshed_while_waiting =
            previous.as_ref().map(Arc::as_ptr) != current.as_ref().map(Arc::as_ptr);
        if current.as_ref().is_some_and(|entry| {
            entry.config_fingerprint == config.fingerprint
                && (!entry.discovery_failed || refreshed_while_waiting)
        }) {
            return;
        }
        self.refresh(working_dir, config).await;
    }

    async fn refresh(&self, working_dir: &str, config: McpConfig) {
        let discovered = discover_from_pool(&self.pool, &config).await;
        let active_servers = self.active_servers_after_refresh(working_dir, &discovered.servers);
        self.pool.retain_servers(&active_servers).await;
        self.store(working_dir, discovered);
    }

    fn active_servers_after_refresh(
        &self,
        working_dir: &str,
        refreshed_servers: &[McpServerConfig],
    ) -> Vec<McpServerConfig> {
        let mut servers = refreshed_servers.to_vec();
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for (cached_working_dir, entry) in cache.iter() {
            if cached_working_dir != working_dir {
                servers.extend(entry.servers.iter().cloned());
            }
        }
        servers
    }
}

// ─── Discovery ──────────────────────────────────────────────────────────

struct McpToolDiscovery {
    shared: Arc<McpShared>,
}

#[async_trait::async_trait]
impl ToolDiscoveryHandler for McpToolDiscovery {
    async fn discover(&self, ctx: ToolDiscoveryContext) -> Result<ToolDiscovery, ExtensionError> {
        let working_dir = ctx.working_dir().to_string_lossy();
        self.shared.refresh_workspace(&working_dir).await;
        Ok(match self.shared.get_entry(&working_dir) {
            Some(entry) => self.build_discovered_tools(&entry),
            None => Vec::new(),
        }
        .into())
    }
}

impl McpToolDiscovery {
    fn build_discovered_tools(&self, entry: &McpCacheEntry) -> Vec<DiscoveredTool> {
        warn_diagnostics(&entry.diagnostics);
        if entry.candidates.is_empty() {
            return Vec::new();
        }

        let handler = Arc::new(McpToolHandler {
            shared: self.shared.clone(),
        });
        if entry.candidates.len() <= DEFERRED_MCP_THRESHOLD {
            return entry
                .candidates
                .iter()
                .map(|candidate| {
                    DiscoveredTool::new(candidate.clone(), handler.clone() as Arc<dyn ToolHandler>)
                })
                .collect();
        }
        let mut result = vec![
            DiscoveredTool::new(
                tool_search_tool_definition(),
                handler.clone() as Arc<dyn ToolHandler>,
            )
            .with_execution_policy(ToolExecutionPolicy::PARALLEL)
            .prompt_metadata(tool_search_metadata()),
        ];
        for candidate in &entry.candidates {
            result.push(
                DiscoveredTool::new(candidate.clone(), handler.clone() as Arc<dyn ToolHandler>)
                    .prompt_metadata(mcp_concrete_tool_metadata()),
            );
        }
        result
    }
}

// ─── Tool Handler ───────────────────────────────────────────────────────

struct McpToolHandler {
    shared: Arc<McpShared>,
}

#[async_trait::async_trait]
impl ToolHandler for McpToolHandler {
    async fn plan(&self, ctx: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        if ctx.tool_name() == TOOL_SEARCH_TOOL_NAME {
            let args: ToolSearchArgs = ctx.arguments()?;
            if args.query.trim().is_empty() {
                return Err(ExtensionError::invalid_input(
                    "invalid tool_search_tool input: query must not be empty",
                    Some("provide a search query or select:mcp__server__tool list".into()),
                ));
            }
            return Ok(ToolPlan::default());
        }
        // MCP tools can reach arbitrary resources declared by an external server. Until MCP
        // descriptors expose a trustworthy resource contract, approval must remain conservative.
        Ok(ToolPlan::opaque())
    }

    async fn execute(&self, ctx: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let tool_name = ctx.tool_name();
        let working_dir = ctx.working_dir().to_string_lossy().into_owned();
        if tool_name == TOOL_SEARCH_TOOL_NAME {
            return Ok(self.handle_tool_search(ctx.arguments()?, &working_dir));
        }

        let entry = self.shared.get_entry(&working_dir);
        let Some(cached) = entry.as_ref().and_then(|e| e.tool_lookup.get(tool_name)) else {
            return Err(ExtensionError::NotFound(tool_name.into()));
        };

        let (server, original_tool) = cached;
        match self
            .shared
            .pool
            .call_tool(server, original_tool, ctx.raw_arguments().clone())
            .await
        {
            Ok(result) => Ok(call_result(&server.name, original_tool, result).into()),
            Err(error) => Ok(ToolResult::error(format!(
                "failed to call MCP tool '{original_tool}': {error}"
            ))
            .with_metadata(tool_metadata([
                ("server", json!(server.name)),
                ("tool", json!(original_tool)),
            ]))
            .into()),
        }
    }
}

impl McpToolHandler {
    fn handle_tool_search(&self, args: ToolSearchArgs, working_dir: &str) -> ToolExecutionResult {
        if args.query.trim().is_empty() {
            return ToolResult::error("invalid tool_search_tool input: query must not be empty")
                .into();
        }

        let entry = self.shared.get_entry(working_dir);
        let (candidates, diagnostics) = entry.as_ref().map_or((&[][..], &[][..]), |entry| {
            (entry.candidates.as_slice(), entry.diagnostics.as_slice())
        });
        warn_diagnostics(diagnostics);
        let output = search_mcp_tools(candidates, args);
        let tool_names = output
            .matches
            .iter()
            .map(|candidate| candidate.name.clone())
            .collect();
        let mut metadata = BTreeMap::new();
        if !diagnostics.is_empty() {
            metadata.insert("diagnostics".into(), json!(diagnostics));
        }
        ToolExecutionResult::completed_with_discovered_tools(
            ToolResult::text(search::render_search_output(&output), false, metadata),
            tool_names,
        )
    }
}

fn tool_search_metadata() -> ToolPromptMetadata {
    // 发现指引已收敛在 `tool_search_tool` 工具定义与 `[Tool Summary]` 目录中，
    // 不再向 system prompt 重复追加 `Caveats` 或 `AdditionalInstructions`。
    ToolPromptMetadata::default().deferred_discovery_gate(MCP_DEFERRED_GROUP)
}

fn mcp_concrete_tool_metadata() -> ToolPromptMetadata {
    ToolPromptMetadata::default().deferred_discovery_group(MCP_DEFERRED_GROUP)
}

// ─── Pool-based discovery ───────────────────────────────────────────────

async fn discover_from_pool(pool: &McpProcessPool, config: &McpConfig) -> McpCacheEntry {
    let mut diagnostics = config.diagnostics.clone();
    let mut discovery_failed = false;

    let results = futures_util::future::join_all(
        config
            .servers
            .iter()
            .map(|server| async move { (server, pool.list_tools(server).await) }),
    )
    .await;
    let mut tool_lookup = HashMap::new();
    let mut candidates = Vec::new();
    for (server, list_result) in results {
        let server_name = &server.name;
        match list_result {
            Ok(tools) => {
                for tool in tools {
                    let Some(definition) = tool_definition(server_name, &tool) else {
                        let diagnostic = format!(
                            "skip MCP tool with empty normalized name: server={}, tool={}",
                            server_name, tool.name
                        );
                        tracing::warn!("{diagnostic}");
                        diagnostics.push(diagnostic);
                        continue;
                    };
                    if let Entry::Vacant(entry) = tool_lookup.entry(definition.name.clone()) {
                        entry.insert((server.clone(), tool.name));
                        candidates.push(definition);
                    } else {
                        let diagnostic = format!(
                            "skip duplicate MCP tool name after normalization: {}",
                            definition.name
                        );
                        tracing::warn!("{diagnostic}");
                        diagnostics.push(diagnostic);
                    }
                }
            },
            Err(error) => {
                discovery_failed = true;
                let diagnostic = format!("discover MCP tools from server {server_name}: {error}");
                tracing::warn!("{diagnostic}");
                diagnostics.push(diagnostic);
            },
        }
    }

    // 固定按工具名排序，消除不同 MCP server 返回顺序漂移对 prompt cache 前缀的扰动。
    candidates.sort_by(|left, right| left.name.cmp(&right.name));

    McpCacheEntry {
        candidates,
        servers: config.servers.clone(),
        tool_lookup,
        diagnostics,
        config_fingerprint: config.fingerprint,
        discovery_failed,
    }
}

fn tool_definition(server_name: &str, tool: &McpTool) -> Option<ToolDefinition> {
    Some(ToolDefinition {
        name: build_tool_name(server_name, &tool.name)?,
        description: match tool
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            Some(description) => format!("MCP tool from server '{server_name}': {description}"),
            None => format!("MCP tool from server '{server_name}'."),
        },
        parameters: tool
            .input_schema
            .clone()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
        strict: false,
        origin: ToolOrigin::Bundled,
    })
}

fn tool_search_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: TOOL_SEARCH_TOOL_NAME.into(),
        description: "Search and load deferred external MCP tools into the active tool list (does \
                      not execute them).\n- Use `select:mcp__server__tool` (comma-separated) for \
                      exact picks from [External MCP Tools], or keywords / `+required` terms.\n- \
                      Call loaded `mcp__...` tools directly using their schema; do not repeat \
                      identical queries or use for local coding tools."
            .into(),
        parameters: json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Exact `select:name1,name2`, partial tool name, or keywords (`+term` required)."
                },
                "maxResults": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": search::MAX_RESULTS_LIMIT,
                    "default": search::DEFAULT_MAX_RESULTS,
                    "description": "Max tools to load."
                }
            },
            "required": ["query"]
        }),
        strict: true,
        origin: ToolOrigin::Bundled,
    }
}

fn call_result(server: &str, tool: &str, result: crate::protocol::CallToolResult) -> ToolResult {
    let content = render_call_content(&result);
    let mut metadata = tool_metadata([("server", json!(server)), ("tool", json!(tool))]);
    if let Some(structured) = result.structured_content {
        metadata.insert("structuredContent".into(), structured);
    }
    if let Some(meta) = result.meta {
        metadata.insert("mcpMeta".into(), meta);
    }
    ToolResult::text(content, result.is_error, metadata)
}

fn warn_diagnostics(diagnostics: &[String]) {
    for diagnostic in diagnostics {
        tracing::warn!("{diagnostic}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clear_drops_cache_and_refresh_locks() {
        let shared = McpShared::new(McpProcessPool::new(Duration::from_secs(1)));
        let working_dir = "/workspace";

        shared.store(
            working_dir,
            McpCacheEntry {
                config_fingerprint: 1,
                discovery_failed: false,
                servers: Vec::new(),
                tool_lookup: HashMap::new(),
                candidates: Vec::new(),
                diagnostics: Vec::new(),
            },
        );
        shared
            .refresh_locks
            .lock()
            .await
            .insert(working_dir.into(), Arc::new(AsyncMutex::new(())));

        shared.clear().await;

        assert!(shared.get_entry(working_dir).is_none());
        assert!(shared.refresh_locks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn session_shutdown_evicts_workspace_cache_after_last_session() {
        let shared = McpShared::new(McpProcessPool::new(Duration::from_secs(1)));
        let working_dir = "/workspace";
        shared.note_session_active("s1", working_dir);
        shared.note_session_active("s2", working_dir);
        shared.store(
            working_dir,
            McpCacheEntry {
                config_fingerprint: 1,
                discovery_failed: false,
                servers: Vec::new(),
                tool_lookup: HashMap::new(),
                candidates: Vec::new(),
                diagnostics: Vec::new(),
            },
        );
        shared
            .refresh_locks
            .lock()
            .await
            .insert(working_dir.into(), Arc::new(AsyncMutex::new(())));

        shared.evict_session("s1", working_dir).await;
        assert!(shared.get_entry(working_dir).is_some());

        shared.evict_session("s2", working_dir).await;
        assert!(shared.get_entry(working_dir).is_none());
        assert!(shared.refresh_locks.lock().await.is_empty());
    }

    #[test]
    fn converts_mcp_tool_to_bundled_tool_definition() {
        let def = tool_definition(
            "File System",
            &McpTool {
                name: "Read File".into(),
                description: Some("Read a file".into()),
                input_schema: Some(json!({"type": "object"})),
            },
        )
        .unwrap();

        assert_eq!(def.name, "mcp__file_system__read_file");
        assert_eq!(def.origin, ToolOrigin::Bundled);
        assert_eq!(def.parameters, json!({"type": "object"}));
    }

    #[test]
    fn discovery_tool_definition_and_metadata_avoid_system_prompt_duplication() {
        let definition = tool_search_tool_definition();
        assert_eq!(definition.name, TOOL_SEARCH_TOOL_NAME);
        assert_eq!(definition.origin, ToolOrigin::Bundled);
        assert!(definition.strict);
        assert!(
            definition.parameters["properties"]
                .get("maxResults")
                .is_some()
        );
        assert!(
            definition.parameters["properties"]
                .get("max_results")
                .is_none()
        );
        assert!(definition.description.contains("select:mcp__server__tool"));
        assert!(
            serde_json::from_value::<ToolSearchArgs>(json!({"query": "git", "maxResults": 3}))
                .is_ok()
        );
        assert!(
            serde_json::from_value::<ToolSearchArgs>(json!({"query": "git", "unknownField": 1}))
                .is_err()
        );

        let metadata = tool_search_metadata();
        assert!(!metadata.should_render_detailed_guide());
        assert_eq!(
            metadata.deferred_discovery_gate.as_deref(),
            Some(MCP_DEFERRED_GROUP)
        );
    }

    #[test]
    fn small_mcp_catalog_stays_resident_and_large_catalog_defers_behind_search_gate() {
        let discovery = McpToolDiscovery {
            shared: Arc::new(McpShared::new(McpProcessPool::new(Duration::from_secs(1)))),
        };
        let make_entry = |count: usize| McpCacheEntry {
            config_fingerprint: 1,
            discovery_failed: false,
            servers: Vec::new(),
            tool_lookup: HashMap::new(),
            candidates: (0..count)
                .map(|idx| {
                    tool_definition(
                        "demo",
                        &McpTool {
                            name: format!("tool_{idx}"),
                            description: Some(format!("Action {idx}")),
                            input_schema: None,
                        },
                    )
                    .unwrap()
                })
                .collect(),
            diagnostics: Vec::new(),
        };

        let resident = discovery.build_discovered_tools(&make_entry(DEFERRED_MCP_THRESHOLD));
        assert_eq!(resident.len(), DEFERRED_MCP_THRESHOLD);
        assert!(
            resident
                .iter()
                .all(|tool| tool.definition().name != TOOL_SEARCH_TOOL_NAME
                    && tool.prompt().is_none())
        );

        let deferred = discovery.build_discovered_tools(&make_entry(DEFERRED_MCP_THRESHOLD + 1));
        assert_eq!(deferred.len(), DEFERRED_MCP_THRESHOLD + 2);
        assert_eq!(deferred[0].definition().name, TOOL_SEARCH_TOOL_NAME);
        assert!(deferred[1..].iter().all(|tool| {
            tool.prompt()
                .and_then(|meta| meta.deferred_discovery_group.as_deref())
                == Some(MCP_DEFERRED_GROUP)
        }));
    }
}
