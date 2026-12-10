//! Provider-specific validation for strict tool schemas.
//!
//! Strict tool use is opt-in at both the tool and provider-profile levels. This module validates
//! only declarations that will actually be sent, so legacy profiles keep their previous behavior.
//!
//! 实现按职责拆分：`compile`(schema 编译为各 provider strict 方言)、`validate`(限额/合规
//! 校验)、`traverse`(schema 遍历原语)。

mod compile;
mod traverse;
mod validate;

use std::borrow::Cow;

use astrcode_core::{llm::LlmError, tool::ToolDefinition};
use compile::{compile_openai_tool_schema, prepare_anthropic_tools, prepare_anthropic_tools_split};
use validate::validate_strict_tools;

#[derive(Debug, Clone, Copy)]
pub enum StrictToolProvider {
    OpenAi,
    Anthropic,
}

/// Compile first-party tool schemas to the strict JSON Schema dialect used by the provider.
///
/// Tool definitions keep their natural runtime contract: optional Rust fields remain optional and
/// validation constraints remain available to the executor. Provider strict dialects differ,
/// though. OpenAI requires every object property to appear in `required`, while Anthropic permits
/// optional properties but rejects several validation-only keywords. Compiling at this boundary
/// avoids duplicating provider-specific schemas in every tool implementation.
pub fn prepare_strict_tools<'a>(
    tools: &'a [ToolDefinition],
    supports_strict_tool_use: bool,
    provider: StrictToolProvider,
) -> Result<Cow<'a, [ToolDefinition]>, LlmError> {
    if !supports_strict_tool_use || !tools.iter().any(|tool| tool.strict) {
        return Ok(Cow::Borrowed(tools));
    }

    let mut owned = tools.to_vec();
    match provider {
        StrictToolProvider::OpenAi => {
            for tool in owned.iter_mut().filter(|tool| tool.strict) {
                compile_openai_tool_schema(&mut tool.parameters);
            }
            validate_strict_tools(&owned, true, StrictToolProvider::OpenAi)?;
        },
        StrictToolProvider::Anthropic => {
            prepare_anthropic_tools(&mut owned)?;
        },
    }
    Ok(Cow::Owned(owned))
}

pub(crate) type PreparedToolPair<'a> = (Cow<'a, [ToolDefinition]>, Cow<'a, [ToolDefinition]>);

/// Compile eager and deferred Anthropic tools against a single shared per-request strict budget.
pub(crate) fn prepare_anthropic_strict_tools_split<'a>(
    tools: &'a [ToolDefinition],
    deferred_tools: &'a [ToolDefinition],
    supports_strict_tool_use: bool,
) -> Result<PreparedToolPair<'a>, LlmError> {
    if !supports_strict_tool_use
        || (!tools.iter().any(|tool| tool.strict) && !deferred_tools.iter().any(|tool| tool.strict))
    {
        return Ok((Cow::Borrowed(tools), Cow::Borrowed(deferred_tools)));
    }
    if deferred_tools.is_empty() {
        let prepared = prepare_strict_tools(tools, true, StrictToolProvider::Anthropic)?;
        return Ok((prepared, Cow::Borrowed(deferred_tools)));
    }

    let mut owned_tools = tools.to_vec();
    let mut owned_deferred = deferred_tools.to_vec();
    prepare_anthropic_tools_split(&mut owned_tools, &mut owned_deferred)?;
    Ok((Cow::Owned(owned_tools), Cow::Owned(owned_deferred)))
}

#[cfg(test)]
fn tool(name: &str, parameters: serde_json::Value) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters,
        strict: true,
        origin: astrcode_core::tool::ToolOrigin::Bundled,
    }
}
