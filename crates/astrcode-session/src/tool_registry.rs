//! Immutable tool registry snapshots owned by the session layer.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use astrcode_core::tool::{
    ExecutionMode, SessionToolSelection, Tool, ToolDefinition, ToolError, ToolExecutionContext,
    ToolExecutionPolicy, ToolExecutionResult, ToolPlanningContext, ToolPromptMetadata,
    access::ToolPlan,
};
use serde_json::Value;

/// Registered tool plus the metadata cached from its implementation.
#[derive(Clone)]
struct RegisteredTool {
    tool: Arc<dyn Tool>,
    definition: ToolDefinition,
    execution_policy: ToolExecutionPolicy,
    prompt_metadata: Option<ToolPromptMetadata>,
}

/// Registry of tools available to a session runtime.
#[derive(Clone)]
pub(crate) struct ToolRegistry {
    tools: BTreeMap<String, RegisteredTool>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum ToolRegistryError {
    #[error("duplicate tool registered: {0}")]
    DuplicateTool(String),
}

impl ToolRegistry {
    pub(crate) fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    pub(crate) fn register(&mut self, tool: Arc<dyn Tool>) -> Result<(), ToolRegistryError> {
        let definition = tool.definition();
        let execution_policy = tool.execution_policy();
        let name = definition.name.clone();
        let prompt_metadata = tool.prompt_metadata();
        if self.tools.contains_key(&name) {
            return Err(ToolRegistryError::DuplicateTool(name));
        }
        self.tools.insert(
            name,
            RegisteredTool {
                tool,
                definition,
                execution_policy,
                prompt_metadata,
            },
        );
        Ok(())
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    #[cfg(test)]
    pub(crate) fn list_definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .values()
            .map(|entry| entry.definition.clone())
            .collect()
    }

    pub(crate) fn list_tool_snapshots(&self) -> Vec<crate::deferred_tools::ToolSnapshot> {
        self.tools
            .values()
            .map(|entry| crate::deferred_tools::ToolSnapshot {
                definition: entry.definition.clone(),
                prompt_metadata: entry.prompt_metadata.clone(),
            })
            .collect()
    }

    pub(crate) async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolExecutionContext,
    ) -> Result<ToolExecutionResult, ToolError> {
        match self.tools.get(name) {
            Some(entry) => entry.tool.execute(args, ctx).await,
            None => Err(ToolError::NotFound(name.into())),
        }
    }

    /// Normalize provider quirks once, after input transforms and before admission/planning.
    pub(crate) fn normalize_final_arguments(
        &self,
        name: &str,
        args: &mut Value,
    ) -> Result<(), ToolError> {
        let entry = self
            .tools
            .get(name)
            .ok_or_else(|| ToolError::NotFound(name.into()))?;
        normalize_stringified_booleans(
            args,
            &entry.definition.parameters,
            &entry.definition.parameters,
        );
        if entry.definition.strict {
            normalize_strict_arguments(
                args,
                &entry.definition.parameters,
                &entry.definition.parameters,
            );
        }
        Ok(())
    }

    pub(crate) async fn plan(
        &self,
        name: &str,
        args: &Value,
        ctx: &ToolPlanningContext,
    ) -> Result<ToolPlan, ToolError> {
        match self.tools.get(name) {
            Some(entry) => entry.tool.plan(args, ctx).await,
            None => Err(ToolError::NotFound(name.into())),
        }
    }

    pub(crate) fn execution_mode(&self, name: &str) -> ExecutionMode {
        self.tools
            .get(name)
            .map(|entry| entry.execution_policy.mode)
            .unwrap_or(ExecutionMode::Sequential)
    }

    pub(crate) fn find_prompt_metadata(&self, name: &str) -> Option<ToolPromptMetadata> {
        self.tools
            .get(name)
            .and_then(|entry| entry.prompt_metadata.clone())
    }

    pub(crate) fn validate_discovered_tools(
        &self,
        source_tool: &str,
        gate: Option<&str>,
        tool_names: &[String],
    ) -> Result<(), String> {
        if tool_names.is_empty() {
            return Ok(());
        }
        let Some(gate) = gate else {
            return Err(format!(
                "tool `{source_tool}` returned discovered tools without declaring a discovery gate"
            ));
        };

        let mut seen = HashSet::new();
        for name in tool_names {
            let group = self
                .find_prompt_metadata(name)
                .and_then(|metadata| metadata.deferred_discovery_group);
            if group.as_deref() != Some(gate) {
                return Err(format!(
                    "tool `{source_tool}` cannot activate unknown or unauthorized deferred tool \
                     `{name}`"
                ));
            }
            if !seen.insert(name) {
                return Err(format!(
                    "tool `{source_tool}` returned duplicate deferred tool `{name}`"
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn filtered(&self, selection: &SessionToolSelection) -> Self {
        let tools = match selection {
            SessionToolSelection::All { except } => {
                let excluded = except.iter().map(String::as_str).collect::<HashSet<_>>();
                self.tools
                    .iter()
                    .filter(|(name, _)| !excluded.contains(name.as_str()))
                    .map(|(name, tool)| (name.clone(), tool.clone()))
                    .collect()
            },
            SessionToolSelection::Only { names } => names
                .iter()
                .filter_map(|name| self.tools.get_key_value(name))
                .map(|(name, tool)| (name.clone(), tool.clone()))
                .collect(),
        };
        Self { tools }
    }
}

fn schema_type_includes_boolean(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(kind)) => kind == "boolean",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "boolean"),
        _ => false,
    }
}

fn normalize_stringified_booleans(arguments: &mut Value, schema: &Value, root_schema: &Value) {
    let schema = resolve_local_schema(schema, root_schema).unwrap_or(schema);
    match arguments {
        Value::String(raw) if schema_type_includes_boolean(schema) => {
            let normalized = match raw.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
            if let Some(normalized) = normalized {
                *arguments = Value::Bool(normalized);
            }
        },
        Value::Object(values) => {
            if let Some(properties) = schema["properties"].as_object() {
                for (name, value) in values {
                    if let Some(field_schema) = properties.get(name) {
                        normalize_stringified_booleans(value, field_schema, root_schema);
                    }
                }
            }
        },
        Value::Array(values) => match &schema["items"] {
            Value::Array(item_schemas) => {
                for (value, item_schema) in values.iter_mut().zip(item_schemas) {
                    normalize_stringified_booleans(value, item_schema, root_schema);
                }
            },
            Value::Object(_) => {
                for value in values {
                    normalize_stringified_booleans(value, &schema["items"], root_schema);
                }
            },
            _ => {},
        },
        _ => {},
    }
}

fn normalize_strict_arguments(value: &mut Value, schema: &Value, root_schema: &Value) {
    // 属性 schema 常以局部 $ref 指向根 schema 中的定义；解析失败（外部引用或指针
    // 缺失）时回退到原 schema——只影响 null 归一化的覆盖范围，不改变参数本身。
    let schema = match resolve_local_schema(schema, root_schema) {
        Some(resolved) => resolved,
        None => {
            if schema.get("$ref").is_some() {
                tracing::warn!(
                    reference = %schema["$ref"],
                    "failed to resolve local $ref in strict tool schema; falling back to raw schema"
                );
            }
            schema
        },
    };
    match (value, schema) {
        (Value::Object(arguments), Value::Object(schema)) => {
            // strict 工具通常拒绝 schema 未允许的 null；主流 provider 对省略的可选参数
            // 常输出显式 null。仅当属性非必填（不在 required 内）且 schema 不允许 null
            // 时移除该 null，其余情况保留原值并递归归一化。
            let required = schema
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>();
            let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
                return;
            };
            let names = arguments.keys().cloned().collect::<Vec<_>>();
            for name in names {
                let Some(property_schema) = properties.get(&name) else {
                    continue;
                };
                let remove_provider_null = arguments.get(&name).is_some_and(|argument| {
                    argument.is_null()
                        && !required.contains(name.as_str())
                        && !schema_allows_null(property_schema, root_schema, &mut Vec::new())
                });
                if remove_provider_null {
                    arguments.remove(&name);
                } else if let Some(argument) = arguments.get_mut(&name) {
                    normalize_strict_arguments(argument, property_schema, root_schema);
                }
            }
        },
        (Value::Array(arguments), Value::Object(schema)) => match schema.get("items") {
            Some(Value::Array(item_schemas)) => {
                for (argument, item_schema) in arguments.iter_mut().zip(item_schemas) {
                    normalize_strict_arguments(argument, item_schema, root_schema);
                }
            },
            Some(item_schema) => {
                for argument in arguments {
                    normalize_strict_arguments(argument, item_schema, root_schema);
                }
            },
            None => {},
        },
        _ => {},
    }
}

fn resolve_local_schema<'a>(mut schema: &'a Value, root_schema: &'a Value) -> Option<&'a Value> {
    let mut visited = Vec::new();
    let mut resolved_any = false;
    while let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        if visited.contains(&reference) {
            return None;
        }
        visited.push(reference);
        let pointer = reference.strip_prefix('#')?;
        schema = root_schema.pointer(pointer)?;
        resolved_any = true;
    }
    resolved_any.then_some(schema)
}

fn schema_allows_null(schema: &Value, root_schema: &Value, visited_refs: &mut Vec<String>) -> bool {
    if schema.is_null()
        || schema.get("const").is_some_and(Value::is_null)
        || schema
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(Value::is_null))
    {
        return true;
    }
    if schema
        .get("type")
        .is_some_and(|schema_type| match schema_type {
            Value::String(kind) => kind == "null",
            Value::Array(kinds) => kinds.iter().any(|kind| kind == "null"),
            _ => false,
        })
    {
        return true;
    }
    if ["anyOf", "oneOf"].iter().any(|keyword| {
        schema
            .get(keyword)
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                branches
                    .iter()
                    .any(|branch| schema_allows_null(branch, root_schema, visited_refs))
            })
    }) {
        return true;
    }

    let Some(reference) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .filter(|reference| !visited_refs.iter().any(|visited| visited == reference))
    else {
        return false;
    };
    visited_refs.push(reference.to_string());
    resolve_local_schema(schema, root_schema)
        .is_some_and(|resolved| schema_allows_null(resolved, root_schema, visited_refs))
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NamedTool(&'static str, ExecutionMode);
    struct DeferredTool(&'static str, &'static str);

    #[async_trait::async_trait]
    impl Tool for NamedTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.0.to_string(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: astrcode_core::tool::ToolOrigin::Extension,
            }
        }

        fn execution_policy(&self) -> ToolExecutionPolicy {
            ToolExecutionPolicy {
                mode: self.1,
                ..ToolExecutionPolicy::SEQUENTIAL
            }
        }

        async fn plan(
            &self,
            _arguments: &serde_json::Value,
            _ctx: &ToolPlanningContext,
        ) -> Result<ToolPlan, ToolError> {
            Ok(ToolPlan::default())
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolExecutionResult, ToolError> {
            unreachable!("registry tests do not execute tools")
        }
    }

    #[async_trait::async_trait]
    impl Tool for DeferredTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.0.into(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
                strict: false,
                origin: astrcode_core::tool::ToolOrigin::Extension,
            }
        }

        fn prompt_metadata(&self) -> Option<ToolPromptMetadata> {
            Some(ToolPromptMetadata::default().deferred_discovery_group(self.1))
        }

        async fn plan(
            &self,
            _arguments: &serde_json::Value,
            _ctx: &ToolPlanningContext,
        ) -> Result<ToolPlan, ToolError> {
            Ok(ToolPlan::default())
        }

        async fn execute(
            &self,
            _arguments: serde_json::Value,
            _ctx: &ToolExecutionContext,
        ) -> Result<ToolExecutionResult, ToolError> {
            unreachable!("registry tests do not execute tools")
        }
    }

    #[test]
    fn list_definitions_is_sorted_by_tool_name() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool("zeta", ExecutionMode::Sequential)))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("alpha", ExecutionMode::Sequential)))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("middle", ExecutionMode::Sequential)))
            .unwrap();

        let names = registry
            .list_definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<_>>();

        assert_eq!(names, ["alpha", "middle", "zeta"]);
    }

    #[test]
    fn duplicate_tool_registration_is_rejected_without_replacing_the_original() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool("shared", ExecutionMode::Parallel)))
            .unwrap();

        let error = registry
            .register(Arc::new(NamedTool("shared", ExecutionMode::Sequential)))
            .unwrap_err();

        assert_eq!(error, ToolRegistryError::DuplicateTool("shared".to_owned()));
        assert_eq!(registry.execution_mode("shared"), ExecutionMode::Parallel);
    }

    #[test]
    fn discovered_tools_must_be_unique_known_members_of_the_declared_gate() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(DeferredTool("mcp_a", "mcp")))
            .unwrap();
        registry
            .register(Arc::new(DeferredTool("other_a", "other")))
            .unwrap();

        let cases = [
            (Some("mcp"), vec!["mcp_a".into()], true),
            (None, vec!["mcp_a".into()], false),
            (Some("mcp"), vec!["missing".into()], false),
            (Some("mcp"), vec!["other_a".into()], false),
            (Some("mcp"), vec!["mcp_a".into(), "mcp_a".into()], false),
        ];
        for (gate, names, expected) in cases {
            assert_eq!(
                registry
                    .validate_discovered_tools("discover", gate, &names)
                    .is_ok(),
                expected,
                "gate={gate:?}, names={names:?}"
            );
        }
    }

    #[test]
    fn session_tool_selection_derives_filtered_registry() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool("read", ExecutionMode::Parallel)))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("shell", ExecutionMode::Sequential)))
            .unwrap();

        let without_shell = registry.filtered(&SessionToolSelection::All {
            except: vec!["shell".into()],
        });
        let without_shell_defs = without_shell.list_definitions();
        assert!(!without_shell_defs.iter().any(|d| d.name == "shell"));
        assert!(without_shell_defs.iter().any(|d| d.name == "read"));

        let only_shell = registry.filtered(&SessionToolSelection::Only {
            names: vec!["missing".into(), "shell".into(), "shell".into()],
        });
        let only_shell_defs = only_shell.list_definitions();
        assert!(!only_shell_defs.iter().any(|d| d.name == "read"));
        assert!(only_shell_defs.iter().any(|d| d.name == "shell"));
    }

    #[test]
    fn final_argument_normalization_handles_provider_booleans_and_optional_nulls() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "required": {"type": "string"},
                "optional": {"type": "string"},
                "nullable": {"type": ["string", "null"]},
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "flag": {"type": "boolean"}
                        }
                    }
                }
            },
            "required": ["required"]
        });
        let mut arguments = serde_json::json!({
            "required": "value",
            "optional": null,
            "nullable": null,
            "items": [{"flag": "TRUE"}, {"flag": null}]
        });

        normalize_stringified_booleans(&mut arguments, &schema, &schema);
        normalize_strict_arguments(&mut arguments, &schema, &schema);

        assert_eq!(
            arguments,
            serde_json::json!({
                "required": "value",
                "nullable": null,
                "items": [{"flag": true}, {}]
            })
        );
    }
}
