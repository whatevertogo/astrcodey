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

use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{Arc, OnceLock, RwLock, Weak},
};

use astrcode_core::{llm::LlmError, tool::ToolDefinition};
use compile::{compile_openai_tool_schema, prepare_anthropic_tools, prepare_anthropic_tools_split};
use validate::validate_openai_tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrictToolProvider {
    OpenAi,
    Anthropic,
}

type SingleCacheKey = (usize, usize, StrictToolProvider);
type SplitCacheKey = (usize, usize, usize, usize);

struct CachedSingleTools {
    source: Weak<[ToolDefinition]>,
    compiled: Arc<[ToolDefinition]>,
}

struct CachedSplitTools {
    source_eager: Weak<[ToolDefinition]>,
    source_deferred: Weak<[ToolDefinition]>,
    compiled_eager: Arc<[ToolDefinition]>,
    compiled_deferred: Arc<[ToolDefinition]>,
}

fn single_strict_cache() -> &'static RwLock<HashMap<SingleCacheKey, CachedSingleTools>> {
    static CACHE: OnceLock<RwLock<HashMap<SingleCacheKey, CachedSingleTools>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn split_strict_cache() -> &'static RwLock<HashMap<SplitCacheKey, CachedSplitTools>> {
    static CACHE: OnceLock<RwLock<HashMap<SplitCacheKey, CachedSplitTools>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn slice_arc_addr(tools: &Arc<[ToolDefinition]>) -> usize {
    Arc::as_ptr(tools).cast::<ToolDefinition>() as usize
}

/// Cached variant of [`prepare_strict_tools`] keyed by `Arc<[ToolDefinition]>` identity.
///
/// Entries hold a `Weak` reference to the source slice so dropped tool catalogs cannot be reused
/// at the same address and are pruned automatically on subsequent inserts without an arbitrary cap.
pub(crate) fn prepare_strict_tools_arc(
    tools: &Arc<[ToolDefinition]>,
    supports_strict_tool_use: bool,
    provider: StrictToolProvider,
) -> Result<Arc<[ToolDefinition]>, LlmError> {
    if !supports_strict_tool_use || !tools.iter().any(|tool| tool.strict) {
        return Ok(Arc::clone(tools));
    }

    let key = (slice_arc_addr(tools), tools.len(), provider);
    if let Some(hit) = single_strict_cache()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .filter(|entry| {
            entry
                .source
                .upgrade()
                .is_some_and(|src| Arc::ptr_eq(&src, tools))
        })
        .map(|entry| Arc::clone(&entry.compiled))
    {
        return Ok(hit);
    }

    let compiled: Arc<[ToolDefinition]> = match prepare_strict_tools(tools, true, provider)? {
        Cow::Borrowed(_) => Arc::clone(tools),
        Cow::Owned(owned) => Arc::from(owned),
    };
    let mut guard = single_strict_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, entry| entry.source.strong_count() > 0);
    guard.insert(
        key,
        CachedSingleTools {
            source: Arc::downgrade(tools),
            compiled: Arc::clone(&compiled),
        },
    );
    Ok(compiled)
}

pub(crate) type PreparedArcToolPair = (Arc<[ToolDefinition]>, Arc<[ToolDefinition]>);

/// Cached variant of [`prepare_anthropic_strict_tools_split`] keyed by source `Arc` identities.
pub(crate) fn prepare_anthropic_strict_tools_split_arc(
    tools: &Arc<[ToolDefinition]>,
    deferred_tools: &Arc<[ToolDefinition]>,
    supports_strict_tool_use: bool,
) -> Result<PreparedArcToolPair, LlmError> {
    if !supports_strict_tool_use
        || (!tools.iter().any(|tool| tool.strict) && !deferred_tools.iter().any(|tool| tool.strict))
    {
        return Ok((Arc::clone(tools), Arc::clone(deferred_tools)));
    }
    if deferred_tools.is_empty() {
        let prepared = prepare_strict_tools_arc(tools, true, StrictToolProvider::Anthropic)?;
        return Ok((prepared, Arc::clone(deferred_tools)));
    }

    let key = (
        slice_arc_addr(tools),
        tools.len(),
        slice_arc_addr(deferred_tools),
        deferred_tools.len(),
    );
    if let Some(hit) = split_strict_cache()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .filter(|entry| {
            entry
                .source_eager
                .upgrade()
                .is_some_and(|src| Arc::ptr_eq(&src, tools))
                && entry
                    .source_deferred
                    .upgrade()
                    .is_some_and(|src| Arc::ptr_eq(&src, deferred_tools))
        })
        .map(|entry| {
            (
                Arc::clone(&entry.compiled_eager),
                Arc::clone(&entry.compiled_deferred),
            )
        })
    {
        return Ok(hit);
    }

    let (owned_eager, owned_deferred) = prepare_anthropic_tools_split(tools, deferred_tools)?;
    let compiled_eager: Arc<[ToolDefinition]> = Arc::from(owned_eager);
    let compiled_deferred: Arc<[ToolDefinition]> = Arc::from(owned_deferred);
    let mut guard = split_strict_cache()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|_, entry| {
        entry.source_eager.strong_count() > 0 && entry.source_deferred.strong_count() > 0
    });
    guard.insert(
        key,
        CachedSplitTools {
            source_eager: Arc::downgrade(tools),
            source_deferred: Arc::downgrade(deferred_tools),
            compiled_eager: Arc::clone(&compiled_eager),
            compiled_deferred: Arc::clone(&compiled_deferred),
        },
    );
    Ok((compiled_eager, compiled_deferred))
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

    let owned = match provider {
        StrictToolProvider::OpenAi => {
            let mut owned = tools.to_vec();
            for tool in owned.iter_mut().filter(|tool| tool.strict) {
                compile_openai_tool_schema(&mut tool.parameters);
                validate_openai_tool(tool)?;
            }
            owned
        },
        StrictToolProvider::Anthropic => prepare_anthropic_tools(tools)?,
    };
    Ok(Cow::Owned(owned))
}

#[cfg(test)]
pub(crate) type PreparedToolPair<'a> = (Cow<'a, [ToolDefinition]>, Cow<'a, [ToolDefinition]>);

/// Compile eager and deferred Anthropic tools against a single shared per-request strict budget.
#[cfg(test)]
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

    let (owned_tools, owned_deferred) = prepare_anthropic_tools_split(tools, deferred_tools)?;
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

#[cfg(test)]
mod bench_tests {
    use std::{hint::black_box, sync::Arc, time::Instant};

    use super::*;

    fn sample_strict_catalog(count: usize) -> Arc<[ToolDefinition]> {
        (0..count)
            .map(|i| {
                tool(
                    &format!("workspace_tool_{i:02}"),
                    serde_json::json!({
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "minLength": 1, "maxLength": 4096 },
                            "offset": { "type": "integer", "minimum": 0, "maximum": 1000000 },
                            "limit": { "type": "integer", "minimum": 1, "maximum": 5000 },
                            "options": {
                                "type": "object",
                                "properties": {
                                    "recursive": { "type": "boolean" },
                                    "pattern": { "type": "string", "minLength": 1 },
                                    "tags": {
                                        "type": "array",
                                        "items": { "type": "string" },
                                        "minItems": 0,
                                        "maxItems": 32
                                    }
                                },
                                "required": ["recursive"]
                            }
                        },
                        "required": ["path"]
                    }),
                )
            })
            .collect::<Vec<_>>()
            .into()
    }

    fn median_us(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    fn assert_tools_eq(left: &[ToolDefinition], right: &[ToolDefinition]) {
        assert_eq!(left.len(), right.len());
        for (l, r) in left.iter().zip(right.iter()) {
            assert_eq!(l.name, r.name);
            assert_eq!(l.description, r.description);
            assert_eq!(l.strict, r.strict);
            assert_eq!(l.parameters, r.parameters);
        }
    }

    #[test]
    fn strict_tools_arc_cache_hits_on_same_arc_and_prunes_dropped_entries() {
        let tools = sample_strict_catalog(4);
        let deferred = sample_strict_catalog(2);

        let first = prepare_strict_tools_arc(&tools, true, StrictToolProvider::OpenAi).unwrap();
        let second = prepare_strict_tools_arc(&tools, true, StrictToolProvider::OpenAi).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let expected = prepare_strict_tools(&tools, true, StrictToolProvider::OpenAi).unwrap();
        assert_tools_eq(first.as_ref(), expected.as_ref());

        let (split_a1, split_b1) =
            prepare_anthropic_strict_tools_split_arc(&tools, &deferred, true).unwrap();
        let (split_a2, split_b2) =
            prepare_anthropic_strict_tools_split_arc(&tools, &deferred, true).unwrap();
        assert!(Arc::ptr_eq(&split_a1, &split_a2));
        assert!(Arc::ptr_eq(&split_b1, &split_b2));
        let (exp_a, exp_b) = prepare_anthropic_strict_tools_split(&tools, &deferred, true).unwrap();
        assert_tools_eq(split_a1.as_ref(), exp_a.as_ref());
        assert_tools_eq(split_b1.as_ref(), exp_b.as_ref());

        // Dropping an ephemeral catalog causes its Weak entry to be pruned on the next miss.
        let ephemeral = sample_strict_catalog(1);
        let ephemeral_key = (
            slice_arc_addr(&ephemeral),
            ephemeral.len(),
            StrictToolProvider::Anthropic,
        );
        let _ = prepare_strict_tools_arc(&ephemeral, true, StrictToolProvider::Anthropic).unwrap();
        assert!(
            single_strict_cache()
                .read()
                .unwrap()
                .contains_key(&ephemeral_key)
        );
        drop(ephemeral);
        let trigger = sample_strict_catalog(2);
        let _ = prepare_strict_tools_arc(&trigger, true, StrictToolProvider::Anthropic).unwrap();
        assert!(
            !single_strict_cache()
                .read()
                .unwrap()
                .contains_key(&ephemeral_key)
        );
    }

    #[test]
    #[ignore = "release performance benchmark; run with --release -- --ignored --nocapture"]
    fn bench_prepare_strict_tools_repeated_24() {
        let tools = sample_strict_catalog(24);
        let deferred = sample_strict_catalog(8);

        let mut openai_samples = Vec::with_capacity(15);
        for _ in 0..15 {
            let start = Instant::now();
            for _ in 0..100 {
                let prepared =
                    prepare_strict_tools_arc(&tools, true, StrictToolProvider::OpenAi).unwrap();
                black_box(prepared.len());
            }
            openai_samples.push(start.elapsed().as_secs_f64() * 1e6);
        }

        let mut anthropic_samples = Vec::with_capacity(15);
        for _ in 0..15 {
            let start = Instant::now();
            for _ in 0..100 {
                let prepared =
                    prepare_strict_tools_arc(&tools, true, StrictToolProvider::Anthropic).unwrap();
                black_box(prepared.len());
            }
            anthropic_samples.push(start.elapsed().as_secs_f64() * 1e6);
        }

        let mut split_samples = Vec::with_capacity(15);
        for _ in 0..15 {
            let start = Instant::now();
            for _ in 0..100 {
                let (e, d) =
                    prepare_anthropic_strict_tools_split_arc(&tools, &deferred, true).unwrap();
                black_box((e.len(), d.len()));
            }
            split_samples.push(start.elapsed().as_secs_f64() * 1e6);
        }

        println!(
            "BENCH ai/strict_tools_openai_24x100: median={:.1} us",
            median_us(&mut openai_samples)
        );
        println!(
            "BENCH ai/strict_tools_anthropic_24x100: median={:.1} us",
            median_us(&mut anthropic_samples)
        );
        println!(
            "BENCH ai/strict_tools_anthropic_split_24_8x100: median={:.1} us",
            median_us(&mut split_samples)
        );
    }
}
