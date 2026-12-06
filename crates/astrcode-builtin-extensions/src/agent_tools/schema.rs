//! Lightweight JSON Schema parsing and validation for `agent` tool `outputSchema`.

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
    Ok(schema)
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
    let snippet = truncate_utf8(previous_response.trim(), MAX_REPAIR_RESPONSE_BYTES);
    format!(
        "The previous subagent response did not match the required JSON Schema:\n- Error: \
         {validation_error}\n\nPrevious response:\n```\n{snippet}\n```\n\nConvert or fix the \
         response and return ONLY valid JSON matching this schema:\n```json\n{pretty}\n```"
    )
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Extracts and validates JSON from a subagent response (stripping an outer ```json fence if
/// present).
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
    if let Some(rest) = trimmed.strip_prefix("```")
        && let Some(body) = rest.strip_suffix("```")
    {
        let body = body.trim_start();
        if let Some(newline_idx) = body.find('\n') {
            let first_line = body[..newline_idx].trim();
            if first_line.is_empty()
                || first_line.eq_ignore_ascii_case("json")
                || first_line.eq_ignore_ascii_case("jsonc")
            {
                return body[newline_idx + 1..].trim();
            }
        }
        return body.trim();
    }
    trimmed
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
        if let Some(Value::Object(properties)) = obj.get("properties") {
            for (key, prop_value) in map {
                if let Some(prop_schema) = properties.get(key) {
                    validate_value(prop_value, prop_schema, &format!("{path}.{key}"))?;
                } else if obj.get("additionalProperties") == Some(&Value::Bool(false)) {
                    return Err(format!("unexpected property {path}.{key}"));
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

fn validate_type(value: &Value, expected: &Value, path: &str) -> Result<(), String> {
    let matches_one = |ty: &str| match ty {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "null" => value.is_null(),
        _ => true,
    };

    match expected {
        Value::String(ty) => {
            if matches_one(ty) {
                Ok(())
            } else {
                Err(format!("{path} must be of type {ty}"))
            }
        },
        Value::Array(types) => {
            if types.iter().filter_map(Value::as_str).any(matches_one) {
                Ok(())
            } else {
                Err(format!("{path} does not match any allowed type"))
            }
        },
        _ => Ok(()),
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
}
