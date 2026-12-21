//! 配置查看 / 重载 / 激活选择路由。

use astrcode_core::{
    config::{
        Config, ModelConfig, ModelOptionsConfig, Profile, ProviderAuthScheme, ProviderCapabilities,
        ProviderSpec, ProviderWireFormat, WorkspaceSettings, builtin_provider_catalog,
        default_supports_prompt_cache_key, defaults::default_workspace_dir,
        profile_has_resolvable_api_key_with_runtime, resolve_model_limits,
        resolve_thinking_capability,
    },
    hostpaths::expand_home_dir,
    llm::thinking::{ThinkingCapability, ThinkingConfig, ThinkingWireMapping, validate_thinking},
    permission::ApprovalMode,
};
use astrcode_protocol::http::{
    ConfigReloadResponseDto, ConfigViewResponseDto, FetchProfileModelsRequest,
    FetchProfileModelsResponseDto, ModelDto, ModelOptionsDto, ProfileCapabilitiesDto, ProfileDto,
    ProfileModelInputDto, ProviderCatalogResponseDto, ProviderEndpointPresetDto,
    ProviderSpecCapabilitiesDto, ProviderSpecDto, RemoteModelDto, RemoveProfileRequest,
    RemoveProfileResponseDto, UpdateActiveSelectionRequest, UpdateActiveSelectionResponseDto,
    UpdateModelOptionsRequest, UpdateModelOptionsResponseDto, UpdateWorkspaceConfigRequest,
    UpdateWorkspaceConfigResponseDto, UpsertProfileRequest, UpsertProfileResponseDto,
    WorkspaceConfigDto,
};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use super::{
    ConfigRequestError,
    filesystem::{ensure_workspace_directory, resolve_display_path},
    prepared_config_error_response, update_config,
};
use crate::{
    bootstrap::{self, BootstrapOptions},
    http::{HttpState, bad_request_response, error_response, internal_error_response},
};

pub(in crate::http) async fn get_config(State(state): State<HttpState>) -> Response {
    let config_manager = state.app.runtime().config_manager();
    let (raw, effective) = config_manager.config_snapshot().await;
    let config_path = config_manager.config_store().path().display().to_string();
    let profiles: Vec<ProfileDto> = raw
        .profiles
        .iter()
        .map(|p| ProfileDto {
            name: p.name.clone(),
            provider_kind: p.provider_kind.clone(),
            wire_format: p.wire_format.into(),
            auth_scheme: p.auth_scheme.into(),
            base_url: p.base_url.clone(),
            has_api_key: profile_has_resolvable_api_key_with_runtime(p, &raw.runtime),
            api_key_hint: safe_api_key_hint(p.api_key.as_deref()),
            capabilities: ProfileCapabilitiesDto {
                prompt_cache_key: p.capabilities.supports_prompt_cache_key.unwrap_or_else(|| {
                    default_supports_prompt_cache_key(&p.base_url, p.wire_format)
                }),
                prompt_cache_retention: p.capabilities.prompt_cache_retention.map(Into::into),
                stream_usage: p.capabilities.supports_stream_usage.unwrap_or(false),
                strict_tool_use: p.capabilities.supports_strict_tool_use.unwrap_or(false),
            },
            models: p
                .models
                .iter()
                .map(|m| {
                    let resolved_limits =
                        resolve_model_limits(m, config_manager.remote_limits_for(&p.name, &m.id));
                    ModelDto {
                        id: m.id.clone(),
                        max_tokens: m.max_tokens,
                        context_limit: m.context_limit,
                        effective_max_tokens: resolved_limits.max_tokens,
                        max_tokens_source: resolved_limits.max_tokens_source.into(),
                        effective_context_limit: resolved_limits.context_limit,
                        context_limit_source: resolved_limits.context_limit_source.into(),
                        model_options: m.model_options.as_ref().map(|o| ModelOptionsDto {
                            thinking: o.thinking.clone().map(Into::into),
                        }),
                        thinking_capability: {
                            let cap = m.thinking_capability.clone().or_else(|| {
                                resolve_thinking_capability(&p.provider_kind, p.wire_format, &m.id)
                            });
                            cap.map(Into::into)
                        },
                    }
                })
                .collect(),
        })
        .collect();
    let workspace = build_workspace_config_dto(&effective.workspace).await;
    Json(ConfigViewResponseDto {
        config_path,
        active_profile: raw.active_profile.clone(),
        active_model: raw.active_model.clone(),
        approval_mode: effective.agent.approval_mode.into(),
        workspace,
        profiles,
        warning: None,
    })
    .into_response()
}

async fn build_workspace_config_dto(workspace: &WorkspaceSettings) -> WorkspaceConfigDto {
    let effective_default_workspace_dir =
        resolve_display_path(&workspace.default_workspace_dir).await;
    let managed_default_workspace_dir = resolve_display_path(&default_workspace_dir()).await;
    WorkspaceConfigDto {
        default_without_project: workspace.default_without_project,
        configured_default_workspace_dir: workspace.configured_default_workspace_dir.clone(),
        effective_default_workspace_dir,
        managed_default_workspace_dir,
    }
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

pub(in crate::http) async fn remove_profile(
    State(state): State<HttpState>,
    Json(request): Json<RemoveProfileRequest>,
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

    Json(RemoveProfileResponseDto {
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

pub(in crate::http) async fn update_workspace_config(
    State(state): State<HttpState>,
    Json(request): Json<UpdateWorkspaceConfigRequest>,
) -> Response {
    let normalized_dir = match request
        .default_workspace_dir
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => {
            if raw.contains('\0') {
                return bad_request_response(
                    "invalid_workspace_dir",
                    "defaultWorkspaceDir must not contain NUL bytes",
                );
            }
            let expanded = expand_home_dir(raw);
            if !expanded.is_absolute() {
                return bad_request_response(
                    "invalid_workspace_dir",
                    format!(
                        "defaultWorkspaceDir `{raw}` must be an absolute path or start with `~`"
                    ),
                );
            }
            match ensure_workspace_directory(&expanded).await {
                Ok(canonical) => Some(canonical),
                Err(response) => return *response,
            }
        },
        None => None,
    };

    let update_result = update_config(&state, |candidate| {
        candidate.runtime.default_without_project = Some(request.default_without_project);
        candidate.runtime.default_workspace_dir = normalized_dir;
        Ok(())
    })
    .await;
    if let Err(error) = update_result {
        return error.into_response();
    }

    let effective = state.app.runtime().config_manager().read_effective();
    let workspace = build_workspace_config_dto(&effective.workspace).await;
    Json(UpdateWorkspaceConfigResponseDto {
        success: true,
        workspace,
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
    } else {
        request.max_tokens.or(model.max_tokens)
    };
    let next_context_limit = if request.clear_context_limit {
        None
    } else {
        request.context_limit.or(model.context_limit)
    };

    let next_thinking_update: Option<Option<ThinkingConfig>> = if request.clear_thinking {
        Some(None)
    } else if let Some(thinking_dto) = request.thinking {
        let normalized = ThinkingConfig::from(thinking_dto).normalized();
        Some(Some(normalized))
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
            strict_tool_use: spec.capabilities.strict_tool_use,
        },
    }
}

fn first_profile_model(profiles: &[Profile]) -> Option<(String, String)> {
    profiles.iter().find_map(|profile| {
        profile
            .models
            .first()
            .map(|model| (profile.name.clone(), model.id.clone()))
    })
}

fn safe_api_key_hint(raw: Option<&str>) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|value| !value.is_empty())?;
    if let Some(var) = trimmed.strip_prefix("env:") {
        let var = var.trim();
        return (!var.is_empty()).then(|| format!("env:{var}"));
    }
    // Only echo bare ALL_CAPS values when they resolve to a live environment variable;
    // unset ALL_CAPS strings are treated as plaintext keys by `astrcode-core` and must not leak.
    if trimmed.chars().all(|c| c.is_ascii_uppercase() || c == '_')
        && std::env::var(trimmed).is_ok_and(|value| !value.trim().is_empty())
    {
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
            let default_cache_key = default_supports_prompt_cache_key(&base_url, wire_format);
            let supports_prompt_cache_key = if caps.prompt_cache_key {
                Some(true)
            } else if default_cache_key {
                Some(false)
            } else {
                None
            };
            ProviderCapabilities {
                supports_prompt_cache_key,
                prompt_cache_retention: caps.prompt_cache_retention.map(Into::into),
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

        let profile_idx = if let Some(idx) = existing_idx {
            candidate.profiles[idx] = next_profile;
            idx
        } else {
            candidate.profiles.push(next_profile);
            candidate.profiles.len() - 1
        };

        if let Some(orig) = original_name.as_deref()
            && orig != name
            && candidate.active_profile == orig
        {
            candidate.active_profile.clone_from(&name);
        }

        // 若当前被编辑的 profile 是正在使用的全局默认模型来源，确保引用仍然有效。
        if candidate.active_profile == name {
            let saved_models = &candidate.profiles[profile_idx].models;
            let active_still_exists = saved_models.iter().any(|m| m.id == candidate.active_model);
            if !active_still_exists {
                if let Some(first_model) = saved_models.first().map(|m| m.id.clone()) {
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

        if let Some(target_model) = activate_model_id {
            let has_target = candidate.profiles[profile_idx]
                .models
                .iter()
                .any(|m| m.id == target_model);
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

    state
        .app
        .runtime()
        .config_manager()
        .refresh_unprobed_remote_model_limits();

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
                    context_limit: m.context_limit,
                    max_tokens: m.max_tokens,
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
