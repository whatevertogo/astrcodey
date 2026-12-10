//! 将工具 schema 编译为各 provider 的 strict JSON Schema 方言。

use astrcode_core::{
    llm::LlmError,
    tool::{ToolDefinition, ToolOrigin},
};
use serde_json::{Map, Value};

use super::{
    traverse::{
        is_object_schema_object, is_union_schema, visit_child_schemas_mut,
        visit_child_schemas_mut_count,
    },
    validate::{
        ANTHROPIC_MAX_OPTIONAL_PARAMETERS, ANTHROPIC_MAX_STRICT_TOOLS,
        ANTHROPIC_MAX_UNION_PARAMETERS, AnthropicSchemaStats,
        collect_anthropic_schema_stats_single,
    },
};

pub(super) fn compile_openai_tool_schema(schema: &mut Value) {
    // OpenAI forbids a root `anyOf`. First-party executors remain authoritative for cross-field
    // invariants (for example edit's single-edit versus batch-edit shape), while the compiled
    // schema still constrains every field name and value type.
    if schema.get("anyOf").is_some_and(is_required_only_root_union)
        && let Some(object) = schema.as_object_mut()
    {
        object.remove("anyOf");
    }
    compile_openai_schema(schema);
}

fn is_required_only_root_union(union: &Value) -> bool {
    union.as_array().is_some_and(|branches| {
        !branches.is_empty()
            && branches.iter().all(|branch| {
                branch.as_object().is_some_and(|object| {
                    object.len() == 1
                        && object.get("required").is_some_and(|required| {
                            required.as_array().is_some_and(|names| {
                                !names.is_empty() && names.iter().all(Value::is_string)
                            })
                        })
                })
            })
    })
}

pub(super) fn prepare_anthropic_tools(
    tools: &[ToolDefinition],
) -> Result<Vec<ToolDefinition>, LlmError> {
    let (prepared, _) = prepare_anthropic_tools_split(tools, &[])?;
    Ok(prepared)
}

pub(super) fn prepare_anthropic_tools_split(
    tools: &[ToolDefinition],
    deferred_tools: &[ToolDefinition],
) -> Result<(Vec<ToolDefinition>, Vec<ToolDefinition>), LlmError> {
    let mut candidates = tools
        .iter()
        .enumerate()
        .filter(|(_, tool)| tool.strict)
        .map(|(index, tool)| (false, index, tool_origin_priority(tool.origin)))
        .chain(
            deferred_tools
                .iter()
                .enumerate()
                .filter(|(_, tool)| tool.strict)
                .map(|(index, tool)| (true, index, tool_origin_priority(tool.origin))),
        )
        .collect::<Vec<_>>();
    candidates.sort_by_key(|&(is_deferred, index, priority)| (is_deferred, priority, index));

    let mut out_tools: Vec<Option<ToolDefinition>> = vec![None; tools.len()];
    let mut out_deferred: Vec<Option<ToolDefinition>> = vec![None; deferred_tools.len()];
    let mut accepted_count = 0usize;
    let mut accepted_stats = AnthropicSchemaStats::default();
    let mut downgraded = Vec::new();
    for (is_deferred, index, _) in candidates {
        let (source, target_slot) = if is_deferred {
            (&deferred_tools[index], &mut out_deferred[index])
        } else {
            (&tools[index], &mut out_tools[index])
        };
        let mut candidate = source.clone();
        compile_anthropic_schema(
            &mut candidate.parameters,
            candidate.origin == ToolOrigin::Bundled,
        );
        let mut candidate_stats = collect_anthropic_schema_stats_single(&candidate)?;
        if accepted_count < ANTHROPIC_MAX_STRICT_TOOLS {
            let combined_optional = accepted_stats
                .optional_parameters
                .saturating_add(candidate_stats.optional_parameters);
            let combined_union = accepted_stats
                .union_parameters
                .saturating_add(candidate_stats.union_parameters);
            let optional_overflow =
                combined_optional.saturating_sub(ANTHROPIC_MAX_OPTIONAL_PARAMETERS);
            let mut revalidated_ok = true;
            if optional_overflow > 0 {
                let promoted_unions =
                    promote_optional_parameters(&mut candidate.parameters, optional_overflow, true);
                let remaining = optional_overflow.saturating_sub(promoted_unions);
                let union_capacity = ANTHROPIC_MAX_UNION_PARAMETERS.saturating_sub(combined_union);
                let promoted_others = promote_optional_parameters(
                    &mut candidate.parameters,
                    remaining.min(union_capacity),
                    false,
                );
                if promoted_unions > 0 || promoted_others > 0 {
                    match collect_anthropic_schema_stats_single(&candidate) {
                        Ok(revalidated) => candidate_stats = revalidated,
                        Err(_) => revalidated_ok = false,
                    }
                }
            }

            if revalidated_ok {
                let next_optional = accepted_stats
                    .optional_parameters
                    .saturating_add(candidate_stats.optional_parameters);
                let next_union = accepted_stats
                    .union_parameters
                    .saturating_add(candidate_stats.union_parameters);
                if next_optional <= ANTHROPIC_MAX_OPTIONAL_PARAMETERS
                    && next_union <= ANTHROPIC_MAX_UNION_PARAMETERS
                {
                    *target_slot = Some(candidate);
                    accepted_count += 1;
                    accepted_stats.optional_parameters = next_optional;
                    accepted_stats.union_parameters = next_union;
                    continue;
                }
            }
        }
        let mut fallback = source.clone();
        fallback.strict = false;
        *target_slot = Some(fallback);
        downgraded.push(source.name.clone());
    }

    if !downgraded.is_empty() {
        tracing::warn!(
            tool_names = ?downgraded,
            "Anthropic strict-tool request limits exceeded; sending overflow tools without \
             provider-side strict mode"
        );
    }
    let prepared_tools = out_tools
        .into_iter()
        .enumerate()
        .map(|(index, slot)| slot.unwrap_or_else(|| tools[index].clone()))
        .collect();
    let prepared_deferred = out_deferred
        .into_iter()
        .enumerate()
        .map(|(index, slot)| slot.unwrap_or_else(|| deferred_tools[index].clone()))
        .collect();
    Ok((prepared_tools, prepared_deferred))
}

fn promote_optional_parameters(
    schema: &mut Value,
    maximum: usize,
    existing_unions_only: bool,
) -> usize {
    if maximum == 0 {
        return 0;
    }
    let Some(object) = schema.as_object_mut() else {
        return 0;
    };
    let promoted = promote_properties_to_required(object, maximum, |_, property_schema| {
        is_union_schema(property_schema) == existing_unions_only
    });
    if promoted == maximum {
        return promoted;
    }

    visit_child_schemas_mut_count(object, maximum - promoted, |child, remaining| {
        promote_optional_parameters(child, remaining, existing_unions_only)
    }) + promoted
}

/// 将对象属性提升进 `required`（对提升的属性做 nullable 包裹），返回提升数量。
///
/// `required` 缺失视为空数组；`properties` 存在时写回提升后的 `required` 数组。
fn promote_properties_to_required(
    object: &mut Map<String, Value>,
    maximum: usize,
    mut should_promote: impl FnMut(&str, &Value) -> bool,
) -> usize {
    // 校验已保证或留待后续拒绝非数组 `required`；此处类型不符时保留原值直接返回。
    let has_required_key = match object.get("required") {
        None => false,
        Some(Value::Array(_)) => true,
        Some(_) => return 0,
    };
    let Some(Value::Object(properties)) = object.get("properties") else {
        return 0;
    };
    if properties.is_empty() {
        if !has_required_key {
            object.insert("required".into(), Value::Array(Vec::new()));
        }
        return 0;
    }

    let existing_required = object
        .get("required")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut to_promote = Vec::new();
    for (name, property_schema) in properties {
        if to_promote.len() == maximum {
            break;
        }
        let already_required = existing_required
            .iter()
            .any(|item| item.as_str() == Some(name.as_str()));
        if !already_required && should_promote(name, property_schema) {
            to_promote.push(name.clone());
        }
    }
    if to_promote.is_empty() {
        if !has_required_key {
            object.insert("required".into(), Value::Array(Vec::new()));
        }
        return 0;
    }

    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        for name in &to_promote {
            if let Some(property_schema) = properties.get_mut(name) {
                make_nullable(property_schema);
            }
        }
    }
    let promoted = to_promote.len();
    let required = object
        .entry("required".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(values) = required {
        values.extend(to_promote.into_iter().map(Value::String));
    }
    promoted
}

fn tool_origin_priority(origin: ToolOrigin) -> u8 {
    match origin {
        ToolOrigin::Bundled => 0,
        ToolOrigin::Extension => 1,
    }
}

fn compile_openai_schema(schema: &mut Value) {
    visit_child_schemas_mut(schema, compile_openai_schema);

    let Some(object) = schema.as_object_mut() else {
        return;
    };
    // `required` 类型损坏时保留原值，由 validate_openai_tool 以类型化错误拒绝。
    if object
        .get("required")
        .is_some_and(|value| !value.is_array())
    {
        return;
    }
    promote_properties_to_required(object, usize::MAX, |_, _| true);
    if is_object_schema_object(object) {
        object.insert("additionalProperties".into(), Value::Bool(false));
    }
}

fn compile_anthropic_schema(schema: &mut Value, elide_validation_constraints: bool) {
    visit_child_schemas_mut(schema, |child| {
        compile_anthropic_schema(child, elide_validation_constraints);
    });

    let Some(object) = schema.as_object_mut() else {
        return;
    };
    if elide_validation_constraints {
        for keyword in [
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
            "minLength",
            "maxLength",
            "maxItems",
            "uniqueItems",
        ] {
            object.remove(keyword);
        }
        if object
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| minimum > 1)
        {
            object.remove("minItems");
        }
    }
    if is_object_schema_object(object) {
        object.insert("additionalProperties".into(), Value::Bool(false));
    }
}

fn make_nullable(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        wrap_nullable(schema);
        return;
    };

    if object.contains_key("const") {
        wrap_nullable(schema);
        return;
    }
    if let Some(Value::Array(values)) = object.get_mut("enum")
        && !values.iter().any(Value::is_null)
    {
        values.push(Value::Null);
    }
    if let Some(schema_type) = object.get_mut("type") {
        match schema_type {
            Value::String(kind) if kind != "null" => {
                *schema_type = Value::Array(vec![
                    Value::String(kind.clone()),
                    Value::String("null".into()),
                ]);
            },
            Value::Array(kinds) if !kinds.iter().any(|kind| kind.as_str() == Some("null")) => {
                kinds.push(Value::String("null".into()));
            },
            _ => {},
        }
        return;
    }
    if let Some(Value::Array(branches)) = object.get_mut("anyOf") {
        if !branches.iter().any(is_null_schema) {
            branches.push(serde_json::json!({"type": "null"}));
        }
        return;
    }

    wrap_nullable(schema);
}

/// 将 schema 包裹为 `anyOf: [原值, {"type": "null"}]`。
fn wrap_nullable(schema: &mut Value) {
    let original = std::mem::take(schema);
    *schema = serde_json::json!({"anyOf": [original, {"type": "null"}]});
}

fn is_null_schema(schema: &Value) -> bool {
    schema
        .get("type")
        .is_some_and(|schema_type| match schema_type {
            Value::String(kind) => kind == "null",
            Value::Array(kinds) => kinds.iter().any(|kind| kind == "null"),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use astrcode_core::tool::ToolOrigin;
    use serde_json::json;

    use super::{
        super::{StrictToolProvider, prepare_strict_tools, tool},
        *,
    };

    #[test]
    fn compiles_natural_optional_schema_for_each_strict_dialect() {
        let natural_schema = json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "minLength": 1},
                "mode": {"type": "string", "enum": ["fast", "thorough"]},
                "options": {
                    "type": "object",
                    "properties": {
                        "limit": {"type": "integer", "minimum": 1}
                    }
                }
            },
            "required": ["query"]
        });

        let openai_input = [tool("search", natural_schema.clone())];
        let openai_tools = prepare_strict_tools(&openai_input, true, StrictToolProvider::OpenAi)
            .expect("natural schema should compile for OpenAI");
        let openai = &openai_tools[0].parameters;
        assert_eq!(openai["required"], json!(["query", "mode", "options"]));
        assert_eq!(
            openai["properties"]["mode"]["enum"],
            json!(["fast", "thorough", null])
        );
        assert_eq!(
            openai["properties"]["options"]["type"],
            json!(["object", "null"])
        );
        assert_eq!(
            openai["properties"]["options"]["required"],
            json!(["limit"])
        );
        assert_eq!(
            openai["properties"]["options"]["properties"]["limit"]["type"],
            json!(["integer", "null"])
        );
        assert_eq!(openai["additionalProperties"], false);
        assert_eq!(
            openai["properties"]["options"]["additionalProperties"],
            false
        );

        let anthropic_input = [tool("search", natural_schema)];
        let anthropic_tools =
            prepare_strict_tools(&anthropic_input, true, StrictToolProvider::Anthropic)
                .expect("natural schema should compile for Anthropic");
        let anthropic = &anthropic_tools[0].parameters;
        assert_eq!(anthropic["required"], json!(["query"]));
        assert!(anthropic["properties"]["options"]["type"].is_string());
        assert!(anthropic["properties"]["query"].get("minLength").is_none());
        assert!(
            anthropic["properties"]["options"]["properties"]["limit"]
                .get("minimum")
                .is_none()
        );
        assert_eq!(anthropic["additionalProperties"], false);
        assert_eq!(
            anthropic["properties"]["options"]["additionalProperties"],
            false
        );

        let mut capped_tools = (0..=ANTHROPIC_MAX_STRICT_TOOLS)
            .map(|index| {
                tool(
                    &format!("tool{index}"),
                    json!({"type": "object", "properties": {}}),
                )
            })
            .collect::<Vec<_>>();
        capped_tools[0].origin = ToolOrigin::Extension;
        let capped_tools = prepare_strict_tools(&capped_tools, true, StrictToolProvider::Anthropic)
            .expect("Anthropic overflow should degrade deterministically");
        assert!(!capped_tools[0].strict);
        assert!(capped_tools[1..].iter().all(|definition| definition.strict));

        let structural_union = [tool(
            "structuralUnion",
            json!({
                "type": "object",
                "properties": {"value": {}},
                "anyOf": [
                    {"properties": {"value": {"type": "string"}}},
                    {"properties": {"value": {"type": "integer"}}}
                ]
            }),
        )];
        assert!(
            prepare_strict_tools(&structural_union, true, StrictToolProvider::OpenAi)
                .expect_err("structural root unions must not be silently weakened")
                .to_string()
                .contains("$/anyOf")
        );

        let mut external_constraint = [tool(
            "externalConstraint",
            json!({
                "type": "object",
                "properties": {"count": {"type": "integer", "minimum": 1}}
            }),
        )];
        external_constraint[0].origin = ToolOrigin::Extension;
        assert!(
            prepare_strict_tools(&external_constraint, true, StrictToolProvider::Anthropic)
                .expect_err("third-party constraints must not be silently removed")
                .to_string()
                .contains("$/properties/count/minimum")
        );
    }

    #[test]
    fn anthropic_post_promotion_ref_breakage_downgrades_instead_of_aborting() {
        // First tool uses all 24 optional parameter slots so the second tool overflows and
        // triggers optional-parameter promotion.
        let mut filler_props = serde_json::Map::new();
        for i in 0..ANTHROPIC_MAX_OPTIONAL_PARAMETERS {
            filler_props.insert(format!("opt_{i}"), json!({"type": "string"}));
        }
        let filler = tool(
            "filler",
            json!({
                "type": "object",
                "properties": filler_props,
                "required": [],
                "additionalProperties": false
            }),
        );

        // Second tool has an optional `allOf` property whose inner path is targeted by a local
        // `$ref`. Promoting it wraps it in `anyOf`, shifting `allOf` under `anyOf/0` and breaking
        // `#/properties/cfg/allOf/0/properties/host`, which must downgrade this tool to non-strict
        // rather than aborting the whole request.
        let overflowing_with_ref = tool(
            "overflow_ref",
            json!({
                "type": "object",
                "properties": {
                    "cfg": {
                        "allOf": [{
                            "type": "object",
                            "properties": { "host": { "type": "string" } },
                            "required": ["host"],
                            "additionalProperties": false
                        }]
                    },
                    "mirror": { "$ref": "#/properties/cfg/allOf/0/properties/host" }
                },
                "required": ["mirror"],
                "additionalProperties": false
            }),
        );

        let input = [filler, overflowing_with_ref.clone()];
        let prepared = prepare_strict_tools(&input, true, StrictToolProvider::Anthropic)
            .expect("post-promotion validation failure must downgrade instead of failing");
        assert!(prepared[0].strict);
        assert!(!prepared[1].strict);
        assert_eq!(prepared[1].parameters, overflowing_with_ref.parameters);
    }
}
