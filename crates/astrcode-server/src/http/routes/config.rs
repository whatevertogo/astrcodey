//! 配置查看 / 重载 / 激活选择路由。

use astrcode_core::{
    config::{
        Config, ModelConfig, ModelOptionsConfig, Profile, ProviderAuthScheme, ProviderCapabilities,
        ProviderSpec, ProviderWireFormat, builtin_provider_catalog, profile_has_resolvable_api_key,
        resolve_thinking_capability,
    },
    llm::thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping, validate_thinking},
    permission::ApprovalMode,
};
use astrcode_protocol::{
    http::{
        ApplyProviderPresetRequest, ApplyProviderPresetResponseDto, ConfigReloadResponseDto,
        ConfigViewResponseDto, FetchProfileModelsRequest, FetchProfileModelsResponseDto, ModelDto,
        ModelOptionsDto, ProfileCapabilitiesDto, ProfileDto, ProfileModelInputDto,
        ProviderCatalogResponseDto, ProviderEndpointPresetDto, ProviderSpecCapabilitiesDto,
        ProviderSpecDto, RemoteModelDto, RemoveProviderPresetRequest,
        RemoveProviderPresetResponseDto, UpdateActiveSelectionRequest,
        UpdateActiveSelectionResponseDto, UpdateModelOptionsRequest, UpdateModelOptionsResponseDto,
        UpdateWebSearchConfigRequest, UpdateWebSearchConfigResponseDto, UpsertProfileRequest,
        UpsertProfileResponseDto, WebSearchConfigViewDto,
    },
    wire::WebSearchProviderDto,
};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::{
    super::{HttpState, bad_request_response, error_response, internal_error_response},
    ConfigRequestError, prepared_config_error_response, update_config,
};
use crate::bootstrap::{self, BootstrapOptions};

pub(in crate::http) async fn get_config(State(state): State<HttpState>) -> Response {
    let (raw, effective) = state.app.runtime().config_manager().config_snapshot().await;
    let config_path = state
        .app
        .runtime()
        .config_manager()
        .config_store()
        .path()
        .display()
        .to_string();
    let profiles: Vec<ProfileDto> = raw
        .profiles
        .iter()
        .map(|p| ProfileDto {
            name: p.name.clone(),
            provider_kind: p.provider_kind.clone(),
            wire_format: p.wire_format.into(),
            auth_scheme: p.auth_scheme.into(),
            base_url: p.base_url.clone(),
            has_api_key: profile_has_resolvable_api_key(p),
            api_key_hint: safe_api_key_hint(p.api_key.as_deref()),
            capabilities: ProfileCapabilitiesDto {
                prompt_cache_key: p.capabilities.supports_prompt_cache_key.unwrap_or(false),
                stream_usage: p.capabilities.supports_stream_usage.unwrap_or(false),
                strict_tool_use: p.capabilities.supports_strict_tool_use.unwrap_or(false),
            },
            models: p
                .models
                .iter()
                .map(|m| ModelDto {
                    id: m.id.clone(),
                    max_tokens: m.max_tokens,
                    context_limit: m.context_limit,
                    model_options: m.model_options.as_ref().map(|o| ModelOptionsDto {
                        thinking: o.thinking.clone().map(Into::into),
                    }),
                    thinking: m
                        .model_options
                        .as_ref()
                        .and_then(|o| o.thinking.clone())
                        .map(Into::into),
                    thinking_capability: {
                        let cap = m.thinking_capability.clone().or_else(|| {
                            resolve_thinking_capability(&p.provider_kind, p.wire_format, &m.id)
                        });
                        cap.map(Into::into)
                    },
                })
                .collect(),
        })
        .collect();
    Json(ConfigViewResponseDto {
        config_path,
        active_profile: raw.active_profile.clone(),
        active_model: raw.active_model.clone(),
        active_small_profile: raw.active_small_profile.clone(),
        active_small_model: raw.active_small_model.clone(),
        approval_mode: effective.agent.approval_mode.into(),
        web_search: web_search_config_view(&raw),
        channels: super::channels_config::channels_config_view(
            &raw,
            &effective.extensions.extension_states,
        ),
        profiles,
        warning: None,
    })
    .into_response()
}

pub(in crate::http) async fn get_provider_catalog() -> Response {
    Json(ProviderCatalogResponseDto {
        providers: builtin_provider_catalog()
            .iter()
            .map(provider_spec_to_dto)
            .collect(),
    })
    .into_response()
}

pub(in crate::http) async fn apply_provider_preset(
    State(state): State<HttpState>,
    Json(request): Json<ApplyProviderPresetRequest>,
) -> Response {
    let Some(spec) = builtin_provider_catalog()
        .iter()
        .find(|spec| spec.id == request.provider_id)
    else {
        return bad_request_response(
            "unknown_provider_preset",
            format!("Unknown provider preset {:?}", request.provider_id),
        );
    };

    let profile_name = request
        .profile_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(spec.id)
        .to_string();
    let model_id = request
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(spec.default_model)
        .to_string();
    let Some(base_url) = provider_preset_base_url(
        spec,
        request.endpoint_id.as_deref(),
        request.base_url.as_deref(),
    ) else {
        return bad_request_response(
            "invalid_provider_endpoint",
            format!(
                "Provider preset {:?} requires a valid endpointId or baseUrl",
                spec.id
            ),
        );
    };

    let requested_api_key = request.api_key;
    let activate = request.activate;
    let update_result = update_config(&state, |candidate| {
        let existing_api_key = candidate
            .profiles
            .iter()
            .find(|profile| profile.name == profile_name)
            .and_then(|profile| profile.api_key.clone());
        let api_key = provider_preset_api_key(spec, requested_api_key.as_deref(), existing_api_key);
        let profile = profile_from_provider_spec(
            spec,
            profile_name.clone(),
            model_id.clone(),
            base_url,
            api_key,
        );
        upsert_profile(&mut candidate.profiles, profile);

        if !activate {
            return Ok((false, None));
        }
        let previous_profile = candidate.active_profile.clone();
        let previous_model = candidate.active_model.clone();
        candidate.active_profile.clone_from(&profile_name);
        candidate.active_model.clone_from(&model_id);
        match candidate.clone().into_effective() {
            Ok(_) => Ok((true, None)),
            Err(error) => {
                candidate.active_profile = previous_profile;
                candidate.active_model = previous_model;
                Ok((
                    false,
                    Some(format!(
                        "Profile saved but not activated: {error}. Configure the API key first."
                    )),
                ))
            },
        }
    })
    .await;
    let (activated, warning) = match update_result {
        Ok(result) => result,
        Err(error) => return error.into_response(),
    };

    Json(ApplyProviderPresetResponseDto {
        success: true,
        profile_name,
        model_id,
        activated,
        warning,
    })
    .into_response()
}

pub(in crate::http) async fn remove_provider_preset(
    State(state): State<HttpState>,
    Json(request): Json<RemoveProviderPresetRequest>,
) -> Response {
    let profile_name = request.profile_name.trim();
    if profile_name.is_empty() {
        return bad_request_response("invalid_profile_name", "Profile name cannot be empty");
    }

    let update_result = update_config(&state, |candidate| {
        let profile_count = candidate.profiles.len();
        candidate
            .profiles
            .retain(|profile| profile.name != profile_name);
        if candidate.profiles.len() == profile_count {
            return Err(ConfigRequestError::new(
                "unknown_profile",
                format!("Profile {profile_name:?} is not configured"),
            ));
        }
        if candidate.active_profile == profile_name {
            if let Some((next_profile, next_model)) = first_profile_model(&candidate.profiles) {
                candidate.active_profile = next_profile;
                candidate.active_model = next_model;
            } else {
                candidate.active_profile.clear();
                candidate.active_model.clear();
            }
        }
        if candidate.active_small_profile.as_deref() == Some(profile_name) {
            candidate.active_small_profile = None;
            candidate.active_small_model = None;
        }
        Ok((
            candidate.active_profile.clone(),
            candidate.active_model.clone(),
        ))
    })
    .await;
    let (active_profile, active_model) = match update_result {
        Ok(result) => result,
        Err(error) => return error.into_response(),
    };

    Json(RemoveProviderPresetResponseDto {
        success: true,
        removed_profile_name: profile_name.to_string(),
        active_profile,
        active_model,
        warning: None,
    })
    .into_response()
}

pub(in crate::http) async fn reload_config(State(state): State<HttpState>) -> Response {
    let reload_opts = BootstrapOptions {
        working_dir: Some(state.app.runtime().startup_working_dir().clone()),
        transport_profile: state.app.runtime().transport_profile().clone(),
        ..BootstrapOptions::default()
    };
    let config = match bootstrap::load_merged_config(
        state.app.runtime().config_manager().config_store().as_ref(),
        &reload_opts,
    )
    .await
    {
        Ok(c) => c,
        Err(error) => {
            return internal_error_response("reload_failed", error);
        },
    };
    let active_profile = config.active_profile.clone();
    let active_model = config.active_model.clone();
    let active_small_profile = config.active_small_profile.clone();
    let active_small_model = config.active_small_model.clone();

    if let Err(error) = state
        .app
        .runtime()
        .config_manager()
        .apply_loaded_config(config)
        .await
    {
        return prepared_config_error_response(error, "reload_failed");
    }
    Json(ConfigReloadResponseDto {
        active_profile,
        active_model,
        active_small_profile,
        active_small_model,
    })
    .into_response()
}

pub(in crate::http) async fn update_active_selection(
    State(state): State<HttpState>,
    Json(request): Json<UpdateActiveSelectionRequest>,
) -> Response {
    let approval_mode = ApprovalMode::from(request.approval_mode);

    let update_result = update_config(&state, |candidate| {
        candidate.active_profile = request.active_profile;
        candidate.active_model = request.active_model;
        if request.clear_small_model {
            candidate.active_small_profile = None;
            candidate.active_small_model = None;
        } else if let (Some(profile), Some(model)) =
            (request.active_small_profile, request.active_small_model)
        {
            candidate.active_small_profile = Some(profile);
            candidate.active_small_model = Some(model);
        }
        candidate.runtime.approval_mode = Some(approval_mode.as_str().into());
        Ok(())
    })
    .await;
    if let Err(error) = update_result {
        return error.into_response();
    }

    Json(UpdateActiveSelectionResponseDto {
        success: true,
        warning: None,
    })
    .into_response()
}

pub(in crate::http) async fn update_model_options(
    State(state): State<HttpState>,
    Json(request): Json<UpdateModelOptionsRequest>,
) -> Response {
    match update_config(&state, |candidate| {
        apply_model_options_update(candidate, request)
    })
    .await
    {
        Ok(()) => Json(UpdateModelOptionsResponseDto {
            success: true,
            warning: None,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

pub(in crate::http) async fn update_web_search_config(
    State(state): State<HttpState>,
    Json(request): Json<UpdateWebSearchConfigRequest>,
) -> Response {
    match update_config(&state, |candidate| {
        apply_web_search_config_update(candidate, request)
    })
    .await
    {
        Ok(()) => Json(UpdateWebSearchConfigResponseDto {
            success: true,
            warning: None,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

fn apply_model_options_update(
    candidate: &mut Config,
    request: UpdateModelOptionsRequest,
) -> Result<(), ConfigRequestError> {
    if request.max_tokens == Some(0) {
        return Err(ConfigRequestError::new(
            "invalid_max_tokens",
            "maxTokens must be greater than 0",
        ));
    }
    if request.context_limit == Some(0) {
        return Err(ConfigRequestError::new(
            "invalid_context_limit",
            "contextLimit must be greater than 0",
        ));
    }

    let profile_idx = match candidate
        .profiles
        .iter()
        .position(|p| p.name == request.profile_name)
    {
        Some(idx) => idx,
        None => {
            return Err(ConfigRequestError::new(
                "unknown_profile",
                format!("Profile {:?} not found", request.profile_name),
            ));
        },
    };
    let model_idx = match candidate.profiles[profile_idx]
        .models
        .iter()
        .position(|m| m.id == request.model_id)
    {
        Some(idx) => idx,
        None => {
            return Err(ConfigRequestError::new(
                "unknown_model",
                format!(
                    "Model {:?} not found in profile {:?}",
                    request.model_id, request.profile_name
                ),
            ));
        },
    };

    let profile = &candidate.profiles[profile_idx];
    let model = &profile.models[model_idx];

    let next_max_tokens = if request.clear_max_tokens {
        None
    } else if request.max_tokens.is_some() {
        request.max_tokens
    } else {
        model.max_tokens
    };
    let next_context_limit = if request.clear_context_limit {
        None
    } else if request.context_limit.is_some() {
        request.context_limit
    } else {
        model.context_limit
    };

    let any_limit_or_flag_specified = request.max_tokens.is_some()
        || request.context_limit.is_some()
        || request.clear_max_tokens
        || request.clear_context_limit
        || request.clear_thinking;

    // 保留既有语义：仅传 { profileName, modelId, thinking?: ... } 且 thinking 为 None 时重置默认；
    // 若仅更新 maxTokens / contextLimit 而未传 clearThinking，则保留原 thinking。
    let next_thinking_update: Option<Option<ThinkingConfig>> = if request.clear_thinking {
        Some(None)
    } else if let Some(thinking_dto) = request.thinking {
        let normalized = ThinkingConfig::from(thinking_dto).normalized();
        Some(Some(normalized))
    } else if !any_limit_or_flag_specified {
        Some(None)
    } else {
        None
    };

    let effective_thinking = match &next_thinking_update {
        Some(updated) => updated.clone(),
        None => model
            .model_options
            .as_ref()
            .and_then(|opts| opts.thinking.clone()),
    };

    // 当提交了 thinking，或在已有 thinking 下调整 maxTokens 时均重新校验兼容性。
    if let Some(ref thinking) = effective_thinking
        && (matches!(next_thinking_update, Some(Some(_))) || request.max_tokens.is_some())
    {
        let capability: Option<ThinkingCapability> =
            model.thinking_capability.clone().or_else(|| {
                resolve_thinking_capability(&profile.provider_kind, profile.wire_format, &model.id)
            });
        match capability.as_ref() {
            None => {
                return Err(ConfigRequestError::new(
                    "no_thinking_capability",
                    "Thinking is not supported for this model (no matching capability found). Set \
                     a `thinkingCapability` override on the model in config.toml if this model \
                     should support thinking.",
                ));
            },
            Some(cap) => {
                let issues = validate_thinking(thinking, cap);
                if !issues.is_empty() {
                    return Err(ConfigRequestError::new(
                        "invalid_thinking_config",
                        format!("Thinking config validation failed: {}", issues.join("; ")),
                    ));
                }

                if matches!(
                    cap.wire_mapping,
                    ThinkingWireMapping::AnthropicBudget | ThinkingWireMapping::AnthropicAdaptive
                ) && let Some(budget) = thinking.budget_tokens
                    && let Some(max_tokens) = next_max_tokens
                    && budget >= max_tokens
                {
                    return Err(ConfigRequestError::new(
                        "invalid_budget_tokens",
                        format!(
                            "budget_tokens ({budget}) must be less than model max_tokens \
                             ({max_tokens})"
                        ),
                    ));
                }
            },
        }
    }

    let model = &mut candidate.profiles[profile_idx].models[model_idx];
    model.max_tokens = next_max_tokens;
    model.context_limit = next_context_limit;
    if let Some(thinking_update) = next_thinking_update {
        match thinking_update {
            Some(normalized) => {
                let opts = model
                    .model_options
                    .get_or_insert_with(ModelOptionsConfig::default);
                opts.thinking = Some(normalized);
            },
            None => {
                if let Some(opts) = model.model_options.as_mut() {
                    opts.thinking = None;
                }
                if model
                    .model_options
                    .as_ref()
                    .is_some_and(|opts| opts.thinking.is_none())
                {
                    model.model_options = None;
                }
            },
        }
    }

    Ok(())
}

fn provider_spec_to_dto(spec: &ProviderSpec) -> ProviderSpecDto {
    ProviderSpecDto {
        id: spec.id.to_string(),
        display_name: spec.display_name.to_string(),
        provider_kind: spec.provider_kind.to_string(),
        wire_format: spec.wire_format.into(),
        auth_scheme: spec.auth_scheme.into(),
        default_model: spec.default_model.to_string(),
        api_key_env_vars: spec
            .api_key_env_vars
            .iter()
            .map(|env| (*env).to_string())
            .collect(),
        endpoints: spec
            .endpoints
            .iter()
            .map(|endpoint| ProviderEndpointPresetDto {
                id: endpoint.id.to_string(),
                label: endpoint.label.to_string(),
                base_url: endpoint.base_url.map(str::to_string),
                is_default: endpoint.is_default,
            })
            .collect(),
        capabilities: ProviderSpecCapabilitiesDto {
            prompt_cache_key: spec.capabilities.prompt_cache_key,
            stream_usage: spec.capabilities.stream_usage,
            reasoning_effort: spec.capabilities.reasoning_effort,
            strict_tool_use: spec.capabilities.strict_tool_use,
        },
    }
}

fn provider_preset_base_url(
    spec: &ProviderSpec,
    endpoint_id: Option<&str>,
    custom_base_url: Option<&str>,
) -> Option<String> {
    if let Some(base_url) = custom_base_url
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(base_url.trim_end_matches('/').to_string());
    }
    let endpoint = match endpoint_id {
        Some(id) => spec.endpoints.iter().find(|endpoint| endpoint.id == id)?,
        None => spec.endpoints.iter().find(|endpoint| endpoint.is_default)?,
    };
    endpoint
        .base_url
        .map(|base_url| base_url.trim_end_matches('/').to_string())
}

fn provider_preset_api_key(
    spec: &ProviderSpec,
    request_api_key: Option<&str>,
    existing_api_key: Option<String>,
) -> Option<String> {
    request_api_key
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or(existing_api_key)
        .or_else(|| {
            spec.api_key_env_vars
                .first()
                .map(|env| format!("env:{env}"))
        })
}

fn first_profile_model(profiles: &[Profile]) -> Option<(String, String)> {
    profiles.iter().find_map(|profile| {
        profile
            .models
            .first()
            .map(|model| (profile.name.clone(), model.id.clone()))
    })
}

fn profile_from_provider_spec(
    spec: &ProviderSpec,
    profile_name: String,
    model_id: String,
    base_url: String,
    api_key: Option<String>,
) -> Profile {
    Profile {
        name: profile_name,
        provider_kind: spec.provider_kind.to_string(),
        wire_format: spec.wire_format,
        auth_scheme: spec.auth_scheme,
        base_url,
        api_key,
        capabilities: ProviderCapabilities {
            supports_prompt_cache_key: spec.capabilities.prompt_cache_key.then_some(true),
            prompt_cache_retention: None,
            supports_stream_usage: spec.capabilities.stream_usage.then_some(true),
            supports_strict_tool_use: spec.capabilities.strict_tool_use.then_some(true),
        },
        models: vec![ModelConfig {
            id: model_id,
            max_tokens: None,
            context_limit: None,
            model_options: None,
            thinking_capability: None,
        }],
    }
}

fn safe_api_key_hint(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|value| !value.is_empty())?;
    if let Some(var) = trimmed.strip_prefix("env:") {
        let var = var.trim();
        return (!var.is_empty()).then(|| format!("env:{var}"));
    }
    if trimmed.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return Some(format!("env:{trimmed}"));
    }
    None
}

pub(in crate::http) async fn upsert_profile_route(
    State(state): State<HttpState>,
    Json(request): Json<UpsertProfileRequest>,
) -> Response {
    let name = request.name.trim().to_string();
    if name.is_empty() {
        return bad_request_response("invalid_profile_name", "Profile name cannot be empty");
    }
    let provider_kind = request.provider_kind.trim().to_string();
    if provider_kind.is_empty() {
        return bad_request_response("invalid_provider_kind", "providerKind cannot be empty");
    }
    let base_url = request.base_url.trim().trim_end_matches('/').to_string();
    if base_url.is_empty() {
        return bad_request_response("invalid_base_url", "baseUrl cannot be empty");
    }
    let original_name = request
        .original_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let mut normalized_models = Vec::with_capacity(request.models.len());
    let mut seen_model_ids = std::collections::BTreeSet::new();
    for item in request.models {
        let model_id = item.id.trim().to_string();
        if model_id.is_empty() {
            return bad_request_response("invalid_model_id", "Model id cannot be empty");
        }
        if !seen_model_ids.insert(model_id.clone()) {
            return bad_request_response(
                "duplicate_model_id",
                format!("Duplicate model id {model_id:?}"),
            );
        }
        if item.max_tokens == Some(0) {
            return bad_request_response("invalid_max_tokens", "maxTokens must be greater than 0");
        }
        if item.context_limit == Some(0) {
            return bad_request_response(
                "invalid_context_limit",
                "contextLimit must be greater than 0",
            );
        }
        normalized_models.push(ProfileModelInputDto {
            id: model_id,
            max_tokens: item.max_tokens,
            context_limit: item.context_limit,
        });
    }

    let activate_model_id = request
        .activate_model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let wire_format = ProviderWireFormat::from(request.wire_format);
    let auth_scheme = ProviderAuthScheme::from(request.auth_scheme);
    let submitted_api_key = request
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let clear_api_key = request.clear_api_key;
    let caps_dto = request.capabilities;

    let update_result = update_config(&state, move |candidate| {
        let lookup_name = original_name.as_deref().unwrap_or(name.as_str());
        let existing_idx = candidate
            .profiles
            .iter()
            .position(|candidate_profile| candidate_profile.name == lookup_name);

        if let Some(orig) = original_name.as_deref()
            && existing_idx.is_none()
        {
            return Err(ConfigRequestError::new(
                "unknown_profile",
                format!("Profile {orig:?} not found"),
            ));
        }

        if let Some(idx) = existing_idx
            && original_name.as_deref().is_some_and(|orig| orig != name)
            && candidate
                .profiles
                .iter()
                .enumerate()
                .any(|(i, p)| i != idx && p.name == name)
        {
            return Err(ConfigRequestError::new(
                "profile_already_exists",
                format!("Profile {name:?} already exists"),
            ));
        }

        let existing_profile = existing_idx.map(|idx| candidate.profiles[idx].clone());
        let existing_api_key = existing_profile
            .as_ref()
            .and_then(|profile| profile.api_key.clone());
        let api_key = if clear_api_key {
            None
        } else {
            submitted_api_key.or(existing_api_key)
        };

        let capabilities = if let Some(caps) = caps_dto {
            ProviderCapabilities {
                supports_prompt_cache_key: caps.prompt_cache_key.then_some(true),
                prompt_cache_retention: existing_profile
                    .as_ref()
                    .and_then(|p| p.capabilities.prompt_cache_retention),
                supports_stream_usage: caps.stream_usage.then_some(true),
                supports_strict_tool_use: caps.strict_tool_use.then_some(true),
            }
        } else {
            existing_profile
                .as_ref()
                .map(|p| p.capabilities.clone())
                .unwrap_or_default()
        };

        let models: Vec<ModelConfig> = normalized_models
            .into_iter()
            .map(|input| {
                let existing_model = existing_profile
                    .as_ref()
                    .and_then(|p| p.models.iter().find(|m| m.id == input.id));
                ModelConfig {
                    id: input.id,
                    max_tokens: input.max_tokens,
                    context_limit: input.context_limit,
                    model_options: existing_model.and_then(|m| m.model_options.clone()),
                    thinking_capability: existing_model.and_then(|m| m.thinking_capability.clone()),
                }
            })
            .collect();

        let next_profile = Profile {
            name: name.clone(),
            provider_kind,
            wire_format,
            auth_scheme,
            base_url,
            api_key,
            models,
            capabilities,
        };

        if let Some(idx) = existing_idx {
            candidate.profiles[idx] = next_profile;
        } else {
            candidate.profiles.push(next_profile);
        }

        if let Some(orig) = original_name.as_deref()
            && orig != name
        {
            if candidate.active_profile == orig {
                candidate.active_profile.clone_from(&name);
            }
            if candidate.active_small_profile.as_deref() == Some(orig) {
                candidate.active_small_profile = Some(name.clone());
            }
        }

        // 若当前被编辑的 profile 是正在使用的主/小模型来源，确保引用仍然有效。
        if candidate.active_profile == name {
            let active_still_exists = candidate
                .profiles
                .iter()
                .find(|p| p.name == name)
                .is_some_and(|p| p.models.iter().any(|m| m.id == candidate.active_model));
            if !active_still_exists {
                if let Some(first_model) = candidate
                    .profiles
                    .iter()
                    .find(|p| p.name == name)
                    .and_then(|p| p.models.first())
                    .map(|m| m.id.clone())
                {
                    candidate.active_model = first_model;
                } else if let Some((fallback_p, fallback_m)) =
                    first_profile_model(&candidate.profiles)
                {
                    candidate.active_profile = fallback_p;
                    candidate.active_model = fallback_m;
                } else {
                    candidate.active_profile.clear();
                    candidate.active_model.clear();
                }
            }
        }
        if candidate.active_small_profile.as_deref() == Some(name.as_str()) {
            let small_exists = candidate.active_small_model.as_deref().is_some_and(|sm| {
                candidate
                    .profiles
                    .iter()
                    .find(|p| p.name == name)
                    .is_some_and(|p| p.models.iter().any(|m| m.id == sm))
            });
            if !small_exists {
                candidate.active_small_profile = None;
                candidate.active_small_model = None;
            }
        }

        if let Some(target_model) = activate_model_id {
            let has_target = candidate
                .profiles
                .iter()
                .find(|p| p.name == name)
                .is_some_and(|p| p.models.iter().any(|m| m.id == target_model));
            if !has_target {
                return Ok((
                    name,
                    false,
                    Some(format!(
                        "Profile saved, but model {target_model:?} was not present in models list"
                    )),
                ));
            }
            let prev_profile = candidate.active_profile.clone();
            let prev_model = candidate.active_model.clone();
            candidate.active_profile.clone_from(&name);
            candidate.active_model = target_model;
            return match candidate.clone().into_effective() {
                Ok(_) => Ok((name, true, None)),
                Err(error) => {
                    candidate.active_profile = prev_profile;
                    candidate.active_model = prev_model;
                    Ok((
                        name,
                        false,
                        Some(format!(
                            "Profile saved but not activated: {error}. Configure the API key \
                             first."
                        )),
                    ))
                },
            };
        }

        Ok((name, false, None))
    })
    .await;

    let (profile_name, activated, warning) = match update_result {
        Ok(result) => result,
        Err(error) => return error.into_response(),
    };

    Json(UpsertProfileResponseDto {
        success: true,
        profile_name,
        activated,
        warning,
    })
    .into_response()
}

pub(in crate::http) async fn fetch_profile_models(
    State(state): State<HttpState>,
    Json(request): Json<FetchProfileModelsRequest>,
) -> Response {
    let profile_name = request.profile_name.trim().to_string();
    if profile_name.is_empty() {
        return bad_request_response("invalid_profile_name", "profileName cannot be empty");
    }

    match state
        .app
        .runtime()
        .config_manager()
        .fetch_profile_remote_models(&profile_name)
        .await
    {
        Ok((provider_kind, wire_format, remote_models)) => {
            let models = remote_models
                .into_iter()
                .map(|m| RemoteModelDto {
                    thinking_capability: resolve_thinking_capability(
                        &provider_kind,
                        wire_format,
                        &m.id,
                    )
                    .map(Into::into),
                    id: m.id,
                    display_name: m.display_name,
                    owned_by: m.owned_by,
                })
                .collect();
            Json(FetchProfileModelsResponseDto {
                profile_name,
                models,
            })
            .into_response()
        },
        Err(message) => error_response(StatusCode::BAD_GATEWAY, "fetch_models_failed", message),
    }
}

fn upsert_profile(profiles: &mut Vec<Profile>, profile: Profile) {
    if let Some(existing) = profiles
        .iter_mut()
        .find(|existing| existing.name == profile.name)
    {
        *existing = profile;
    } else {
        profiles.push(profile);
    }
}

const WEB_TOOLS_EXTENSION_ID: &str = "astrcode-web-tools";
const DEFAULT_WEB_SEARCH_MAX_RESULTS: usize = 5;
const DEFAULT_WEB_SEARCH_TIMEOUT_SECS: u64 = 30;
const DEEPSEEK_DEFAULT_API_KEY_ENV: &str = "DEEPSEEK_API_KEY";

fn web_search_config_view(config: &Config) -> WebSearchConfigViewDto {
    let search = config
        .extensions
        .as_ref()
        .and_then(|extensions| extensions.get(WEB_TOOLS_EXTENSION_ID))
        .and_then(|web_tools| web_tools.get("search"))
        .and_then(serde_json::Value::as_object);

    let provider = search
        .and_then(|s| s.get("provider"))
        .and_then(|value| serde_json::from_value::<WebSearchProviderDto>(value.clone()).ok())
        .unwrap_or(WebSearchProviderDto::DuckDuckGo);

    let deepseek_api_key_env = search_optional_string(search, "deepseekApiKeyEnv");
    let brave_api_key_env = search_optional_string(search, "braveApiKeyEnv");
    let serper_api_key_env = search_optional_string(search, "serperApiKeyEnv");

    let has_deepseek_api_key = search_has_api_key(
        search,
        "deepseekApiKey",
        Some(
            deepseek_api_key_env
                .as_deref()
                .unwrap_or(DEEPSEEK_DEFAULT_API_KEY_ENV),
        ),
    );
    let has_brave_api_key = search_has_api_key(search, "braveApiKey", brave_api_key_env.as_deref());
    let has_serper_api_key =
        search_has_api_key(search, "serperApiKey", serper_api_key_env.as_deref());

    let default_max_results = search
        .and_then(|s| s.get("defaultMaxResults"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(DEFAULT_WEB_SEARCH_MAX_RESULTS);
    let request_timeout_secs = search
        .and_then(|s| s.get("requestTimeoutSecs"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_WEB_SEARCH_TIMEOUT_SECS);

    WebSearchConfigViewDto {
        provider,
        has_deepseek_api_key,
        deepseek_api_key_env,
        has_brave_api_key,
        brave_api_key_env,
        has_serper_api_key,
        serper_api_key_env,
        default_max_results,
        request_timeout_secs,
    }
}

fn search_optional_string(
    search: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<String> {
    search
        .and_then(|s| s.get(key))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn search_has_api_key(
    search: Option<&serde_json::Map<String, serde_json::Value>>,
    inline_key: &str,
    env_name: Option<&str>,
) -> bool {
    if search_optional_string(search, inline_key).is_some() {
        return true;
    }
    env_name.is_some_and(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    })
}

fn apply_web_search_config_update(
    candidate: &mut Config,
    request: UpdateWebSearchConfigRequest,
) -> Result<(), ConfigRequestError> {
    if let Some(max_results) = request.default_max_results
        && !(1..=20).contains(&max_results)
    {
        return Err(ConfigRequestError::new(
            "invalid_default_max_results",
            "defaultMaxResults must be between 1 and 20",
        ));
    }
    if let Some(timeout_secs) = request.request_timeout_secs
        && timeout_secs == 0
    {
        return Err(ConfigRequestError::new(
            "invalid_request_timeout_secs",
            "requestTimeoutSecs must be greater than zero",
        ));
    }

    let extensions = candidate.extensions.get_or_insert_with(Default::default);
    let web_tools = extensions
        .entry(WEB_TOOLS_EXTENSION_ID.to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let mut web_tools_obj = match std::mem::take(web_tools) {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let mut search = match web_tools_obj.remove("search") {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };

    let provider_name = match request.provider {
        WebSearchProviderDto::DuckDuckGo => "duckduckgo",
        WebSearchProviderDto::DeepSeek => "deepseek",
        WebSearchProviderDto::Brave => "brave",
        WebSearchProviderDto::Serper => "serper",
    };
    search.insert(
        "provider".to_string(),
        serde_json::Value::String(provider_name.to_string()),
    );

    update_optional_secret(
        &mut search,
        "deepseekApiKey",
        request.deepseek_api_key.as_deref(),
        request.clear_deepseek_api_key,
    );
    update_optional_string(
        &mut search,
        "deepseekApiKeyEnv",
        request.deepseek_api_key_env.as_deref(),
    );
    update_optional_secret(
        &mut search,
        "braveApiKey",
        request.brave_api_key.as_deref(),
        request.clear_brave_api_key,
    );
    update_optional_string(
        &mut search,
        "braveApiKeyEnv",
        request.brave_api_key_env.as_deref(),
    );
    update_optional_secret(
        &mut search,
        "serperApiKey",
        request.serper_api_key.as_deref(),
        request.clear_serper_api_key,
    );
    update_optional_string(
        &mut search,
        "serperApiKeyEnv",
        request.serper_api_key_env.as_deref(),
    );

    if let Some(max_results) = request.default_max_results {
        search.insert(
            "defaultMaxResults".to_string(),
            serde_json::json!(max_results),
        );
    }
    if let Some(timeout_secs) = request.request_timeout_secs {
        search.insert(
            "requestTimeoutSecs".to_string(),
            serde_json::json!(timeout_secs),
        );
    }

    web_tools_obj.insert("search".to_string(), serde_json::Value::Object(search));
    *web_tools = serde_json::Value::Object(web_tools_obj);

    Ok(())
}

fn update_optional_secret(
    search: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: Option<&str>,
    clear: bool,
) {
    if clear {
        search.remove(key);
        return;
    }
    if let Some(trimmed) = value.map(str::trim).filter(|value| !value.is_empty()) {
        search.insert(
            key.to_string(),
            serde_json::Value::String(trimmed.to_string()),
        );
    }
}

fn update_optional_string(
    search: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    value: Option<&str>,
) {
    let Some(raw) = value else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        search.remove(key);
    } else {
        search.insert(
            key.to_string(),
            serde_json::Value::String(trimmed.to_string()),
        );
    }
}
