//! First-party LSP code intelligence extension authored purely against `astrcode-extension-sdk`.

mod client;
mod framing;
mod servers;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, RwLock},
};

use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest},
    extension::{
        Extension, ExtensionCapability, ExtensionConfig, ExtensionError, ExtensionManifest,
        ExtensionStartContext, HookMode, HookResult, LifecycleContext, LifecycleEvent,
        LifecycleHandler, Registrar, ToolContext, ToolHandler, ToolPlanContext,
    },
    hostpaths::resolve_path,
    tool::{
        HostResource, ResourceAccess, ToolDefinition, ToolExecutionPolicy, ToolExecutionResult,
        ToolOrigin, ToolPlan, ToolPromptMetadata, ToolPromptTag, ToolResult,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    client::LspServerPool,
    servers::{ServerSpec, path_to_file_uri, resolve_server, uri_to_display_path},
};

const EXTENSION_ID: &str = "astrcode-lsp";
const TOOL_NAME: &str = "lsp";
const MAX_RETURNED_ITEMS: usize = 100;
const MAX_DOCUMENT_SYMBOL_DEPTH: usize = 32;

/// Returns the bundled LSP extension instance.
pub fn extension() -> Arc<dyn Extension> {
    Arc::new(LspExtension::default())
}

/// Validates a candidate configuration without constructing extension runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    LspExtension::parse_config(config).map(|_| ())
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct LspConfig {
    servers: BTreeMap<String, ServerSpec>,
}

#[derive(Default)]
struct LspExtension {
    overrides: Arc<RwLock<BTreeMap<String, ServerSpec>>>,
    pool: Arc<LspServerPool>,
}

impl LspExtension {
    fn parse_config(config: &ExtensionConfig) -> Result<LspConfig, ExtensionError> {
        let parsed = config.deserialize_or_default::<LspConfig>()?;
        for (lang, spec) in &parsed.servers {
            if lang.trim().is_empty() {
                return Err(ExtensionError::invalid_input(
                    "LSP server language key cannot be empty",
                    Some("use a language id such as 'rust', 'typescript', or 'python'".into()),
                ));
            }
            if spec.command.trim().is_empty() {
                return Err(ExtensionError::invalid_input(
                    format!("LSP server `{lang}` command cannot be empty"),
                    Some("provide an executable name or absolute path".into()),
                ));
            }
        }
        Ok(parsed)
    }
}

#[async_trait::async_trait]
impl Extension for LspExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::WorkspaceRead)
            .capability(ExtensionCapability::ProcessSpawn)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.tool(
            ExtensionToolDefinition::from_definition(tool_definition())
                .with_execution_policy(ToolExecutionPolicy::PARALLEL)
                .with_prompt(tool_prompt()),
            Arc::new(LspToolHandler {
                pool: Arc::clone(&self.pool),
                overrides: Arc::clone(&self.overrides),
            }),
        );
        registrar.on_lifecycle(
            LifecycleEvent::SessionShutdown,
            HookMode::Advisory,
            0,
            Arc::new(LspCleanupHandler {
                pool: Arc::clone(&self.pool),
            }),
        );
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn start(&self, context: ExtensionStartContext) -> Result<(), ExtensionError> {
        let parsed = Self::parse_config(context.config())?;
        {
            let mut guard = self
                .overrides
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = parsed.servers;
        }
        // Invalidate cached LSP server entries so reloaded server specs take effect immediately.
        self.pool.invalidate_all();
        Ok(())
    }
}

struct LspCleanupHandler {
    pool: Arc<LspServerPool>,
}

#[async_trait::async_trait]
impl LifecycleHandler for LspCleanupHandler {
    async fn handle(&self, ctx: LifecycleContext) -> Result<HookResult, ExtensionError> {
        self.pool.forget_session(ctx.session_id().as_str());
        Ok(HookResult::Allow)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum LspOperation {
    Definition,
    References,
    Hover,
    DocumentSymbol,
    WorkspaceSymbol,
    Diagnostics,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LspArgs {
    operation: LspOperation,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<usize>,
    #[serde(default)]
    character: Option<usize>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default = "default_true")]
    include_declaration: bool,
}

const fn default_true() -> bool {
    true
}

struct LspToolHandler {
    pool: Arc<LspServerPool>,
    overrides: Arc<RwLock<BTreeMap<String, ServerSpec>>>,
}

#[async_trait::async_trait]
impl ToolHandler for LspToolHandler {
    async fn plan(&self, context: ToolPlanContext) -> Result<ToolPlan, ExtensionError> {
        let args: LspArgs = context.arguments()?;
        validate_args(&args)?;
        let mut accesses = vec![ResourceAccess::Host(HostResource::Process)];
        if let Some(path) = args
            .path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            accesses.push(ResourceAccess::read_file(resolve_path(
                context.working_dir(),
                Path::new(path),
            )));
        }
        Ok(ToolPlan::new(accesses))
    }

    async fn execute(&self, context: ToolContext) -> Result<ToolExecutionResult, ExtensionError> {
        let args: LspArgs = context.arguments()?;
        validate_args(&args)?;

        let overrides = self
            .overrides
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let server = match resolve_server(
            args.path.as_deref().map(Path::new),
            args.language.as_deref(),
            &overrides,
        ) {
            Ok(server) => server,
            Err(message) => {
                return Ok(ToolResult::error(message)
                    .with_metadata(BTreeMap::from([(
                        "operation".into(),
                        json!(operation_name(args.operation)),
                    )]))
                    .into());
            },
        };

        let workspace_root = context.working_dir();
        let content = match args.operation {
            LspOperation::Definition => {
                let (path, uri, position) = required_position(&args, workspace_root)?;
                let value = self
                    .pool
                    .request(
                        &context,
                        &server,
                        Some(path),
                        "textDocument/definition",
                        json!({ "textDocument": { "uri": uri }, "position": position }),
                    )
                    .await?;
                format_locations("Definitions", &value, workspace_root)
            },
            LspOperation::References => {
                let (path, uri, position) = required_position(&args, workspace_root)?;
                let value = self
                    .pool
                    .request(
                        &context,
                        &server,
                        Some(path),
                        "textDocument/references",
                        json!({
                            "textDocument": { "uri": uri },
                            "position": position,
                            "context": { "includeDeclaration": args.include_declaration },
                        }),
                    )
                    .await?;
                format_locations("References", &value, workspace_root)
            },
            LspOperation::Hover => {
                let (path, uri, position) = required_position(&args, workspace_root)?;
                let value = self
                    .pool
                    .request(
                        &context,
                        &server,
                        Some(path),
                        "textDocument/hover",
                        json!({ "textDocument": { "uri": uri }, "position": position }),
                    )
                    .await?;
                format_hover(&value)
            },
            LspOperation::DocumentSymbol => {
                let path = required_path(&args)?;
                let uri = path_to_file_uri(&resolve_path(workspace_root, Path::new(path)));
                let value = self
                    .pool
                    .request(
                        &context,
                        &server,
                        Some(path),
                        "textDocument/documentSymbol",
                        json!({ "textDocument": { "uri": uri } }),
                    )
                    .await?;
                format_document_symbols(path, &value)
            },
            LspOperation::WorkspaceSymbol => {
                let query = args.query.as_deref().unwrap_or("").trim();
                let target_path = args
                    .path
                    .as_deref()
                    .map(str::trim)
                    .filter(|path| !path.is_empty());
                let value = self
                    .pool
                    .request(
                        &context,
                        &server,
                        target_path,
                        "workspace/symbol",
                        json!({ "query": query }),
                    )
                    .await?;
                format_workspace_symbols(query, &value, workspace_root)
            },
            LspOperation::Diagnostics => {
                let path = required_path(&args)?;
                let items = self.pool.diagnostics(&context, &server, path).await?;
                format_diagnostics(path, &items)
            },
        };

        Ok(ToolResult::success(content)
            .with_metadata(BTreeMap::from([
                ("operation".into(), json!(operation_name(args.operation))),
                ("language".into(), json!(server.language_id)),
                ("server".into(), json!(server.command)),
            ]))
            .into())
    }
}

fn validate_args(args: &LspArgs) -> Result<(), ExtensionError> {
    match args.operation {
        LspOperation::Definition | LspOperation::References | LspOperation::Hover => {
            if args.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                return Err(ExtensionError::invalid_input(
                    "path is required for definition, references, and hover",
                    Some("pass the workspace-relative source file path".into()),
                ));
            }
            if args.line.is_none_or(|line| line == 0) || args.character.is_none_or(|ch| ch == 0) {
                return Err(ExtensionError::invalid_input(
                    "line and character (1-based, >= 1) are required for definition, references, \
                     and hover",
                    Some("pass 1-based line and character matching `read` output".into()),
                ));
            }
        },
        LspOperation::DocumentSymbol | LspOperation::Diagnostics => {
            if args.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
                return Err(ExtensionError::invalid_input(
                    "path is required for documentSymbol and diagnostics",
                    Some("pass the workspace-relative source file path".into()),
                ));
            }
        },
        LspOperation::WorkspaceSymbol => {
            if args.query.as_deref().is_none_or(|q| q.trim().is_empty()) {
                return Err(ExtensionError::invalid_input(
                    "query is required for workspaceSymbol",
                    Some("pass a symbol name fragment to search across the workspace".into()),
                ));
            }
            let has_path = args.path.as_deref().is_some_and(|p| !p.trim().is_empty());
            let has_language = args
                .language
                .as_deref()
                .is_some_and(|lang| !lang.trim().is_empty());
            if !has_path && !has_language {
                return Err(ExtensionError::invalid_input(
                    "workspaceSymbol requires either `language` (e.g. 'rust', 'typescript') or a \
                     representative `path` to select the language server",
                    Some("pass language='rust' or a file path in the target language".into()),
                ));
            }
        },
    }
    Ok(())
}

fn required_path(args: &LspArgs) -> Result<&str, ExtensionError> {
    args.path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            ExtensionError::invalid_input(
                "path is required",
                Some("pass a workspace file path".into()),
            )
        })
}

fn required_position<'a>(
    args: &'a LspArgs,
    workspace_root: &Path,
) -> Result<(&'a str, String, Value), ExtensionError> {
    let path = required_path(args)?;
    let line = args.line.ok_or_else(|| {
        ExtensionError::invalid_input("line is required", Some("pass 1-based line".into()))
    })?;
    let character = args.character.ok_or_else(|| {
        ExtensionError::invalid_input(
            "character is required",
            Some("pass 1-based character".into()),
        )
    })?;
    let uri = path_to_file_uri(&resolve_path(workspace_root, Path::new(path)));
    Ok((
        path,
        uri,
        json!({
            "line": line.saturating_sub(1),
            "character": character.saturating_sub(1),
        }),
    ))
}

const fn operation_name(op: LspOperation) -> &'static str {
    match op {
        LspOperation::Definition => "definition",
        LspOperation::References => "references",
        LspOperation::Hover => "hover",
        LspOperation::DocumentSymbol => "documentSymbol",
        LspOperation::WorkspaceSymbol => "workspaceSymbol",
        LspOperation::Diagnostics => "diagnostics",
    }
}

fn format_locations(heading: &str, value: &Value, workspace_root: &Path) -> String {
    let items: Vec<&Value> = match value {
        Value::Null => Vec::new(),
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    };
    if items.is_empty() {
        return format!("{heading}: (none found)");
    }
    let mut lines = Vec::new();
    for item in items.iter().take(MAX_RETURNED_ITEMS) {
        // Supports both Location ({ uri, range }) and LocationLink ({ targetUri,
        // targetSelectionRange }).
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"));
        let (line, col) = start_line_col_1based(range);
        let display = uri_to_display_path(uri, workspace_root);
        lines.push(format!("- {display}:{line}:{col}"));
    }
    if items.len() > MAX_RETURNED_ITEMS {
        lines.push(format!(
            "... ({} more omitted)",
            items.len() - MAX_RETURNED_ITEMS
        ));
    }
    format!("{heading} ({}):\n{}", items.len(), lines.join("\n"))
}

fn format_hover(value: &Value) -> String {
    if value.is_null() {
        return "Hover: (no symbol information at this position)".to_owned();
    }
    let Some(contents) = value.get("contents") else {
        return "Hover: (empty response)".to_owned();
    };
    let rendered = render_markup_contents(contents);
    if rendered.trim().is_empty() {
        "Hover: (empty response)".to_owned()
    } else {
        rendered
    }
}

fn render_markup_contents(contents: &Value) -> String {
    match contents {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            if let Some(value) = map.get("value").and_then(Value::as_str) {
                if let Some(lang) = map.get("language").and_then(Value::as_str) {
                    format!("```{lang}\n{value}\n```")
                } else {
                    value.to_owned()
                }
            } else {
                String::new()
            }
        },
        Value::Array(items) => items
            .iter()
            .map(render_markup_contents)
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn format_document_symbols(path: &str, value: &Value) -> String {
    let Some(items) = value.as_array() else {
        return format!("Document symbols for {path}: (none)");
    };
    if items.is_empty() {
        return format!("Document symbols for {path}: (none)");
    }
    let mut lines = Vec::new();
    collect_document_symbols(items, 0, &mut lines);
    if lines.len() > MAX_RETURNED_ITEMS {
        let omitted = lines.len() - MAX_RETURNED_ITEMS;
        lines.truncate(MAX_RETURNED_ITEMS);
        lines.push(format!("... ({omitted} more symbols omitted)"));
    }
    format!("Document symbols for {path}:\n{}", lines.join("\n"))
}

fn collect_document_symbols(items: &[Value], depth: usize, out: &mut Vec<String>) {
    if depth >= MAX_DOCUMENT_SYMBOL_DEPTH {
        return;
    }
    let indent = "  ".repeat(depth);
    for item in items {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let kind = symbol_kind_label(item.get("kind").and_then(Value::as_u64));
        let range = item
            .get("selectionRange")
            .or_else(|| item.get("range"))
            .or_else(|| item.get("location").and_then(|loc| loc.get("range")));
        let (line, _) = start_line_col_1based(range);
        out.push(format!("{indent}- [{kind}] {name} (line {line})"));
        if let Some(children) = item.get("children").and_then(Value::as_array) {
            collect_document_symbols(children, depth + 1, out);
        }
    }
}

fn format_workspace_symbols(query: &str, value: &Value, workspace_root: &Path) -> String {
    let Some(items) = value.as_array() else {
        return format!("Workspace symbols for {query:?}: (none)");
    };
    if items.is_empty() {
        return format!("Workspace symbols for {query:?}: (none)");
    }
    let mut lines = Vec::new();
    for item in items.iter().take(MAX_RETURNED_ITEMS) {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>");
        let kind = symbol_kind_label(item.get("kind").and_then(Value::as_u64));
        let location = item.get("location");
        let uri = location
            .and_then(|loc| loc.get("uri"))
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let (line, col) = start_line_col_1based(location.and_then(|loc| loc.get("range")));
        let display = uri_to_display_path(uri, workspace_root);
        lines.push(format!("- [{kind}] {name} — {display}:{line}:{col}"));
    }
    if items.len() > MAX_RETURNED_ITEMS {
        lines.push(format!(
            "... ({} more omitted)",
            items.len() - MAX_RETURNED_ITEMS
        ));
    }
    format!(
        "Workspace symbols for {query:?} ({}):\n{}",
        items.len(),
        lines.join("\n")
    )
}

fn format_diagnostics(path: &str, items: &[Value]) -> String {
    if items.is_empty() {
        return format!("Diagnostics for {path}: clean (0 issues)");
    }
    let mut lines = Vec::new();
    for item in items.iter().take(MAX_RETURNED_ITEMS) {
        let severity = match item.get("severity").and_then(Value::as_u64) {
            Some(1) => "error",
            Some(2) => "warning",
            Some(3) => "info",
            Some(4) => "hint",
            _ => "diagnostic",
        };
        let (line, col) = start_line_col_1based(item.get("range"));
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("(no message)")
            .trim();
        let source = item
            .get("source")
            .and_then(Value::as_str)
            .map(|src| format!(" [{src}]"))
            .unwrap_or_default();
        lines.push(format!(
            "- {severity} {path}:{line}:{col}{source}: {message}"
        ));
    }
    if items.len() > MAX_RETURNED_ITEMS {
        lines.push(format!(
            "... ({} more diagnostics omitted)",
            items.len() - MAX_RETURNED_ITEMS
        ));
    }
    format!(
        "Diagnostics for {path} ({} issue{}):\n{}",
        items.len(),
        if items.len() == 1 { "" } else { "s" },
        lines.join("\n")
    )
}

fn start_line_col_1based(range: Option<&Value>) -> (usize, usize) {
    let start = range.and_then(|r| r.get("start"));
    let line = start
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .map_or(1, |n| (n as usize).saturating_add(1));
    let col = start
        .and_then(|s| s.get("character"))
        .and_then(Value::as_u64)
        .map_or(1, |n| (n as usize).saturating_add(1));
    (line, col)
}

const fn symbol_kind_label(kind: Option<u64>) -> &'static str {
    match kind {
        Some(1) => "file",
        Some(2) => "module",
        Some(3) => "namespace",
        Some(4) => "package",
        Some(5) => "class",
        Some(6) => "method",
        Some(7) => "property",
        Some(8) => "field",
        Some(9) => "constructor",
        Some(10) => "enum",
        Some(11) => "interface",
        Some(12) => "function",
        Some(13) => "variable",
        Some(14) => "constant",
        Some(22) => "enum_member",
        Some(23) => "struct",
        Some(25) => "operator",
        Some(26) => "type_param",
        _ => "symbol",
    }
}

fn tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: TOOL_NAME.into(),
        description: concat!(
            "Semantic code intelligence via Language Server Protocol (definition, references, \
             hover, documentSymbol, workspaceSymbol, diagnostics).\n\n",
            "When NOT to use:\n- Plain text or regex search → `grep`\n- File discovery → \
             `glob`\n\n",
            "Tips:\n- `line` and `character` are 1-based (matching `read` output).\n",
            "- Prefer `lsp` over `grep` when tracing exact symbol definitions, cross-file \
             references, inferred types, or compiler diagnostics in supported languages \
             (Rust/TS/JS/Python/Go/C++).\n",
            "- If no language server binary is installed for a language, falls back cleanly with \
             an error; use `grep`/`read` instead."
        )
        .into(),
        strict: true,
        origin: ToolOrigin::Bundled,
        parameters: json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["definition", "references", "hover", "documentSymbol", "workspaceSymbol", "diagnostics"],
                    "description": "LSP query operation to run."
                },
                "path": {
                    "type": "string",
                    "description": "Workspace-relative source file path (required for all operations except workspaceSymbol when language is given)."
                },
                "line": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based line number (required for definition, references, hover)."
                },
                "character": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "1-based column/character offset (required for definition, references, hover)."
                },
                "query": {
                    "type": "string",
                    "description": "Symbol query string (required for workspaceSymbol)."
                },
                "language": {
                    "type": "string",
                    "description": "Optional explicit language id (e.g. 'rust', 'typescript', 'python', 'go', 'cpp')."
                },
                "includeDeclaration": {
                    "type": "boolean",
                    "description": "Whether references should include the declaration site (default true)."
                }
            },
            "required": ["operation"],
            "additionalProperties": false
        }),
    }
}

fn tool_prompt() -> ToolPromptMetadata {
    ToolPromptMetadata::new(
        "Use `lsp` for exact semantic navigation (go-to-definition, find-references, hover types, \
         document/workspace symbols, and file diagnostics) when a language server is available.",
    )
    .prompt_tag(ToolPromptTag::Filesystem)
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::internal::extension_config;

    use super::*;

    #[test]
    fn registration_exposes_strict_parallel_lsp_tool() {
        let ext = extension();
        let manifest = ext.manifest();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (manifest, registrations) = registrar.finish(manifest).expect("valid registration");

        assert_eq!(manifest.id(), EXTENSION_ID);
        assert_eq!(
            manifest.capabilities(),
            [
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::ProcessSpawn,
            ]
        );
        let tools = registrations.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].definition().name, TOOL_NAME);
        assert!(tools[0].definition().strict);
    }

    #[test]
    fn config_validation_accepts_server_overrides_and_rejects_empty_command() {
        validate_config(&extension_config(
            EXTENSION_ID,
            json!({
                "servers": {
                    "rust": { "command": "rust-analyzer", "args": [], "extensions": ["rs"] }
                }
            }),
        ))
        .expect("valid lsp config");

        validate_config(&extension_config(
            EXTENSION_ID,
            json!({
                "servers": {
                    "rust": { "command": "   " }
                }
            }),
        ))
        .expect_err("blank server command must fail");
    }

    #[test]
    fn formatters_render_one_based_locations_hover_symbols_and_diagnostics() {
        let ws = Path::new("/repo");
        let loc = json!([{
            "uri": "file:///repo/src/lib.rs",
            "range": { "start": { "line": 9, "character": 4 }, "end": { "line": 9, "character": 10 } }
        }]);
        assert!(format_locations("Definitions", &loc, ws).contains("src/lib.rs:10:5"));

        let hover = json!({
            "contents": { "kind": "markdown", "value": "```rust\nfn foo() -> usize\n```" }
        });
        assert!(format_hover(&hover).contains("fn foo() -> usize"));

        let symbols = json!([{
            "name": "Server",
            "kind": 23,
            "selectionRange": { "start": { "line": 4, "character": 11 } },
            "children": [{
                "name": "start",
                "kind": 6,
                "selectionRange": { "start": { "line": 10, "character": 8 } }
            }]
        }]);
        let sym_out = format_document_symbols("src/lib.rs", &symbols);
        assert!(sym_out.contains("[struct] Server (line 5)"));
        assert!(sym_out.contains("  - [method] start (line 11)"));

        let diags = vec![json!({
            "severity": 1,
            "source": "rustc",
            "message": "mismatched types",
            "range": { "start": { "line": 2, "character": 7 } }
        })];
        let diag_out = format_diagnostics("src/lib.rs", &diags);
        assert!(diag_out.contains("error src/lib.rs:3:8 [rustc]: mismatched types"));
    }

    #[test]
    fn document_symbols_recursion_is_capped_and_workspace_symbol_rejects_blank_path() {
        let mut node = json!({
            "name": "leaf",
            "kind": 12,
            "selectionRange": { "start": { "line": 0, "character": 0 } }
        });
        for depth in (0..MAX_DOCUMENT_SYMBOL_DEPTH + 10).rev() {
            node = json!({
                "name": format!("level_{depth}"),
                "kind": 2,
                "selectionRange": { "start": { "line": depth, "character": 0 } },
                "children": [node]
            });
        }
        let mut lines = Vec::new();
        collect_document_symbols(&[node], 0, &mut lines);
        assert_eq!(lines.len(), MAX_DOCUMENT_SYMBOL_DEPTH);
        assert!(lines.last().unwrap().contains("level_31"));

        let blank_ws_args: LspArgs = serde_json::from_value(json!({
            "operation": "workspaceSymbol",
            "query": "Server",
            "path": "   "
        }))
        .unwrap();
        assert!(validate_args(&blank_ws_args).is_err());
    }
}
