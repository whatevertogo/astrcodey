//! Lightweight JSON Schema parsing and validation for `agent` tool `outputSchema`.

use astrcode_extension_sdk::types::utf8_prefix;
use serde_json::Value;

/// Parses an `outputSchema` argument (either a JSON Schema string or inline object) and verifies
/// it represents a valid JSON Schema object.
pub(super) fn parse_output_schema(raw: &Value) -> Result<Value, String> {
    let schema = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text.trim())
            .map_err(|error| format!("outputSchema must be valid JSON: {error}"))?,
        Value::Object(_) => raw.clone(),
        _ => {
            return Err(
                "outputSchema must be a JSON Schema object or JSON-encoded object string"
                    .to_owned(),
            );
        },
    };
    if !schema.is_object() {
        return Err("outputSchema must decode to a JSON object".to_owned());
    }
    validate_schema_definition(&schema, "$")?;
    Ok(schema)
}

fn is_known_json_type(ty: &str) -> bool {
    matches!(
        ty,
        "object" | "array" | "string" | "boolean" | "integer" | "number" | "null"
    )
}

fn validate_schema_definition(schema: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };
    if let Some(expected_type) = obj.get("type") {
        match expected_type {
            Value::String(ty) => {
                if !is_known_json_type(ty) {
                    return Err(format!("{path} has unsupported JSON Schema type `{ty}`"));
                }
            },
            Value::Array(types) => {
                if types.is_empty() {
                    return Err(format!("{path} has empty JSON Schema `type` array"));
                }
                for entry in types {
                    let Some(ty) = entry.as_str() else {
                        return Err(format!("{path} has non-string entry in JSON Schema `type`"));
                    };
                    if !is_known_json_type(ty) {
                        return Err(format!("{path} has unsupported JSON Schema type `{ty}`"));
                    }
                }
            },
            _ => {
                return Err(format!("{path} has invalid JSON Schema `type` constraint"));
            },
        }
    }
    if let Some(Value::Object(properties)) = obj.get("properties") {
        for (key, prop_schema) in properties {
            validate_schema_definition(prop_schema, &format!("{path}.{key}"))?;
        }
    }
    if let Some(additional @ Value::Object(_)) = obj.get("additionalProperties") {
        validate_schema_definition(additional, &format!("{path}.<additionalProperties>"))?;
    }
    if let Some(item_schema) = obj.get("items") {
        validate_schema_definition(item_schema, &format!("{path}[]"))?;
    }
    Ok(())
}

/// Appends crisp structured-output instructions to the subagent task prompt.
pub(super) fn append_output_schema_instructions(prompt: &str, schema: &Value) -> String {
    let pretty = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    format!(
        "{prompt}\n\n---\n\nStructured Output Contract:\nReturn ONLY a single valid JSON value \
         that strictly conforms to the following JSON Schema. Do not wrap the response in prose \
         or commentary.\n```json\n{pretty}\n```"
    )
}

const MAX_REPAIR_RESPONSE_BYTES: usize = 8_192;

/// Builds a targeted single-turn repair prompt when the child's first response fails validation.
pub(super) fn build_repair_prompt(
    previous_response: &str,
    validation_error: &str,
    schema: &Value,
) -> String {
    let pretty = serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string());
    let snippet = utf8_prefix(previous_response.trim(), MAX_REPAIR_RESPONSE_BYTES);
    format!(
        "The previous subagent response did not match the required JSON Schema:\n- Error: \
         {validation_error}\n\nPrevious response:\n```\n{snippet}\n```\n\nConvert or fix the \
         response and return ONLY valid JSON matching this schema:\n```json\n{pretty}\n```"
    )
}

/// Extracts and validates JSON from a subagent response (stripping an outer or prose-wrapped
/// fenced JSON code block if present).
pub(super) fn extract_and_validate_json(
    response_text: &str,
    schema: &Value,
) -> Result<Value, String> {
    let candidate = extract_json_candidate(response_text);
    let parsed: Value = serde_json::from_str(candidate)
        .map_err(|error| format!("response is not valid JSON: {error}"))?;
    validate_value(&parsed, schema, "$")?;
    Ok(parsed)
}

fn extract_json_candidate(text: &str) -> &str {
    let trimmed = text.trim();
    if serde_json::from_str::<Value>(trimmed).is_ok() {
        return trimmed;
    }
    if let Some(inner) = strip_outer_code_fence(trimmed) {
        return inner;
    }
    if let Some(inner) = find_fenced_json_block(trimmed) {
        return inner;
    }
    trimmed
}

fn strip_outer_code_fence(trimmed: &str) -> Option<&str> {
    let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let after_open = &trimmed[ticks..];
    let close_pattern = &trimmed[..ticks];
    let body = after_open.strip_suffix(close_pattern)?;
    let body = body.trim_start();
    if let Some(newline_idx) = body.find('\n') {
        let first_line = body[..newline_idx].trim();
        if first_line.is_empty()
            || first_line.eq_ignore_ascii_case("json")
            || first_line.eq_ignore_ascii_case("jsonc")
        {
            return Some(body[newline_idx + 1..].trim());
        }
    }
    Some(body.trim())
}

fn find_fenced_json_block(text: &str) -> Option<&str> {
    let mut offset = 0usize;
    let mut fallback: Option<&str> = None;

    while offset < text.len() {
        let rest = &text[offset..];
        let line_len = rest.find('\n').map_or(rest.len(), |idx| idx + 1);
        let line = &rest[..line_len];
        let trimmed = line.trim_start();
        let ticks = trimmed.bytes().take_while(|&b| b == b'`').count();
        offset += line_len;

        if ticks < 3 {
            continue;
        }
        let lang = trimmed[ticks..].trim();
        let is_json_lang = lang.is_empty()
            || lang.eq_ignore_ascii_case("json")
            || lang.eq_ignore_ascii_case("jsonc");
        if !is_json_lang {
            continue;
        }

        let body_start = offset;
        let mut scan = body_start;
        while scan < text.len() {
            let block_rest = &text[scan..];
            let block_line_len = block_rest
                .find('\n')
                .map_or(block_rest.len(), |idx| idx + 1);
            let block_line = &block_rest[..block_line_len];
            let block_trimmed = block_line.trim();
            let close_ticks = block_trimmed.bytes().take_while(|&b| b == b'`').count();
            if close_ticks >= ticks && block_trimmed[close_ticks..].is_empty() {
                let candidate = text[body_start..scan].trim();
                offset = scan + block_line_len;
                if serde_json::from_str::<Value>(candidate).is_ok() {
                    return Some(candidate);
                }
                if fallback.is_none() && !candidate.is_empty() {
                    fallback = Some(candidate);
                }
                break;
            }
            scan += block_line_len;
        }
    }
    fallback
}

fn validate_value(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    let Some(obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(expected_type) = obj.get("type") {
        validate_type(value, expected_type, path)?;
    }

    if let Some(Value::Array(allowed)) = obj.get("enum")
        && !allowed.iter().any(|candidate| candidate == value)
    {
        return Err(format!("{path} must be one of the allowed enum values"));
    }

    if let Some(expected_const) = obj.get("const")
        && value != expected_const
    {
        return Err(format!("{path} must equal {expected_const}"));
    }

    if let Value::Object(map) = value {
        if let Some(Value::Array(required)) = obj.get("required") {
            for req in required {
                if let Some(key) = req.as_str()
                    && !map.contains_key(key)
                {
                    return Err(format!("missing required property {path}.{key}"));
                }
            }
        }
        let properties = obj.get("properties").and_then(Value::as_object);
        let additional = obj.get("additionalProperties");
        for (key, prop_value) in map {
            if let Some(prop_schema) = properties.and_then(|props| props.get(key)) {
                validate_value(prop_value, prop_schema, &format!("{path}.{key}"))?;
            } else {
                match additional {
                    Some(Value::Bool(false)) => {
                        return Err(format!("unexpected property {path}.{key}"));
                    },
                    Some(additional_schema @ Value::Object(_)) => {
                        validate_value(prop_value, additional_schema, &format!("{path}.{key}"))?;
                    },
                    _ => {},
                }
            }
        }
    }

    if let Value::Array(items) = value
        && let Some(item_schema) = obj.get("items")
    {
        for (index, item) in items.iter().enumerate() {
            validate_value(item, item_schema, &format!("{path}[{index}]"))?;
        }
    }

    Ok(())
}

fn matches_json_type(value: &Value, ty: &str) -> Result<bool, String> {
    match ty {
        "object" => Ok(value.is_object()),
        "array" => Ok(value.is_array()),
        "string" => Ok(value.is_string()),
        "boolean" => Ok(value.is_boolean()),
        "integer" => Ok(value.is_i64() || value.is_u64()),
        "number" => Ok(value.is_number()),
        "null" => Ok(value.is_null()),
        other => Err(format!("unsupported JSON Schema type `{other}`")),
    }
}

fn validate_type(value: &Value, expected: &Value, path: &str) -> Result<(), String> {
    match expected {
        Value::String(ty) => {
            if matches_json_type(value, ty).map_err(|err| format!("{path}: {err}"))? {
                Ok(())
            } else {
                Err(format!("{path} must be of type {ty}"))
            }
        },
        Value::Array(types) => {
            if types.is_empty() {
                return Err(format!("{path} has empty JSON Schema `type` array"));
            }
            let mut matched = false;
            for entry in types {
                let Some(ty) = entry.as_str() else {
                    return Err(format!("{path} has non-string entry in JSON Schema `type`"));
                };
                if matches_json_type(value, ty).map_err(|err| format!("{path}: {err}"))? {
                    matched = true;
                }
            }
            if matched {
                Ok(())
            } else {
                Err(format!("{path} does not match any allowed type"))
            }
        },
        _ => Err(format!("{path} has invalid JSON Schema `type` constraint")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn validates_fenced_json_against_nested_schema() {
        let schema = parse_output_schema(&json!(
            r#"{"type":"object","required":["status","findings"],"properties":{"status":{"type":"string","enum":["ok","fail"]},"findings":{"type":"array","items":{"type":"string"}}},"additionalProperties":false}"#
        ))
        .expect("parse schema");

        let ok = extract_and_validate_json(
            "```json\n{\"status\":\"ok\",\"findings\":[\"none\"]}\n```",
            &schema,
        )
        .expect("valid output");
        assert_eq!(ok["status"], "ok");

        let missing = extract_and_validate_json(r#"{"status":"ok"}"#, &schema)
            .expect_err("missing findings should fail");
        assert!(missing.contains("$.findings"));

        let bad_enum = extract_and_validate_json(r#"{"status":"unknown","findings":[]}"#, &schema)
            .expect_err("invalid enum should fail");
        assert!(bad_enum.contains("enum"));

        let extra_key =
            extract_and_validate_json(r#"{"status":"ok","findings":[],"extra":true}"#, &schema)
                .expect_err("additional property should fail");
        assert!(extra_key.contains("$.extra"));
    }

    #[test]
    fn enforces_additional_properties_without_properties_unknown_types_and_prose_fences() {
        // additionalProperties: false without `properties` must reject any key.
        let empty_obj_schema =
            parse_output_schema(&json!({"type": "object", "additionalProperties": false})).unwrap();
        assert!(extract_and_validate_json("{}", &empty_obj_schema).is_ok());
        assert!(
            extract_and_validate_json(r#"{"unexpected": 1}"#, &empty_obj_schema)
                .unwrap_err()
                .contains("$.unexpected")
        );

        // Unknown schema type must be rejected during both parse and validation.
        assert!(parse_output_schema(&json!({"type": "str"})).is_err());
        assert!(parse_output_schema(&json!({"type": ["string", "bogus"]})).is_err());
        assert!(
            extract_and_validate_json("123", &json!({"type": "bogus"}))
                .unwrap_err()
                .contains("unsupported JSON Schema type")
        );

        // Prose-wrapped ```json code fence must be extracted cleanly.
        let schema = parse_output_schema(&json!({
            "type": "object",
            "required": ["ok"],
            "properties": { "ok": { "type": "boolean" } },
            "additionalProperties": false
        }))
        .unwrap();
        let prose = "Here is the structured summary:\n\n```json\n{\"ok\": true}\n```\n\nDone.";
        let parsed = extract_and_validate_json(prose, &schema).unwrap();
        assert_eq!(parsed["ok"], true);
    }
}
