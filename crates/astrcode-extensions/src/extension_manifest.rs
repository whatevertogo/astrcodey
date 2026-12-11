//! s5r 扩展握手 manifest 类型与解析。

use std::collections::BTreeSet;

use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest as extension_manifest},
    extension::{
        CompactEvent, ContinueAfterStopOptions, CustomEventDeclaration, CustomEventSubscription,
        ExtensionCapability, ExtensionHttpRoute, HookMode, LifecycleEvent,
        MAX_CUSTOM_EVENT_PAYLOAD_BYTES, ProviderRequestErrorOptions, SlashCommand, ToolHookTarget,
        WorkbenchView,
        internal::{
            canonical_registration_name, fixed_hook_mode, hook_mode_is_supported,
            normalize_custom_event_subscription, validate_custom_event_subscription,
        },
    },
    tool::{ExecutionMode, ToolDefinition, ToolExecutionPolicy, ToolOrigin},
};
use astrcode_s5r_runtime::wire::{
    FeatureName, HandlerId, HandlerKind, PeerInfo,
    manifest::{
        InitializeManifest, ManifestHook, ManifestHttpRoute, ManifestTool, ManifestToolMode,
        ToolHookManifest,
    },
};

/// Host-normalized registration derived from a typed S5R initialize manifest.
#[derive(Debug, Clone)]
pub(crate) struct ExtensionRegistration {
    pub(crate) services: Vec<astrcode_extension_sdk::extension::ServiceKey>,
    pub(crate) service_dependencies: Vec<astrcode_extension_sdk::extension::ServiceDependency>,
    pub(crate) service_permissions: Vec<astrcode_extension_sdk::extension::ServiceKey>,
    pub(crate) extension_id: String,
    pub(crate) version: String,
    pub(crate) required_transport_features:
        Vec<astrcode_extension_sdk::extension::TransportFeature>,
    pub(crate) capabilities: Vec<ExtensionCapability>,
    pub(crate) tools: Vec<ExtensionToolDefinition>,
    pub(crate) commands: Vec<SlashCommand>,
    pub(crate) subscriptions: Vec<HookSubscription>,
    pub(crate) http_routes: Vec<RegisteredHttpRoute>,
    pub(crate) workbench_views: Vec<WorkbenchView>,
    pub(crate) custom_events: Vec<CustomEventDeclaration>,
    pub(crate) custom_event_subscriptions: Vec<CustomEventSubscription>,
    pub(crate) has_config_view: bool,
    pub(crate) has_config_update: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct HookSubscription {
    pub(crate) priority: i32,
    pub(crate) kind: HookSubscriptionKind,
}

#[derive(Debug, Clone)]
pub(crate) enum HookSubscriptionKind {
    ToolUse {
        event: ToolHookEvent,
        mode: HookMode,
        target: ToolHookTarget,
    },
    ContinueAfterStop {
        options: ContinueAfterStopOptions,
    },
    ProviderRequestError {
        options: ProviderRequestErrorOptions,
    },
    Lifecycle {
        event: LifecycleEvent,
        mode: HookMode,
    },
    Compact {
        event: CompactEvent,
    },
}

/// tool hook 家族的事件子集:线缆上是 lifecycle 事件名,归一化后收窄,
/// 因此 target 过滤对非 tool hook 在类型上不可表达。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolHookEvent {
    ToolInputTransform,
    PreToolUse,
    PostToolUse,
}

impl ToolHookEvent {
    pub(crate) fn lifecycle_event(&self) -> LifecycleEvent {
        match self {
            Self::ToolInputTransform => LifecycleEvent::ToolInputTransform,
            Self::PreToolUse => LifecycleEvent::PreToolUse,
            Self::PostToolUse => LifecycleEvent::PostToolUse,
        }
    }
}

impl HookSubscription {
    pub(crate) fn event_name(&self) -> &'static str {
        match &self.kind {
            HookSubscriptionKind::ToolUse { event, .. } => event.lifecycle_event().as_str(),
            HookSubscriptionKind::ContinueAfterStop { .. } => {
                LifecycleEvent::ContinueAfterStop.as_str()
            },
            HookSubscriptionKind::ProviderRequestError { .. } => {
                LifecycleEvent::ProviderRequestError.as_str()
            },
            HookSubscriptionKind::Lifecycle { event, .. } => event.as_str(),
            HookSubscriptionKind::Compact { event, .. } => event.as_str(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RegisteredHttpRoute {
    pub(crate) route: ExtensionHttpRoute,
    pub(crate) handler_id: HandlerId,
}

/// Normalize the typed worker declaration into the host registration model.
pub(crate) fn registration_from_s5r_manifest(
    peer: &PeerInfo,
    manifest: InitializeManifest,
) -> Result<ExtensionRegistration, String> {
    let version = peer
        .version
        .as_deref()
        .ok_or_else(|| "initialize peer is missing version".to_owned())?;
    registration_from_manifest(&peer.name, version, manifest)
}

pub(crate) fn validate_registration_features(
    registration: &ExtensionRegistration,
    negotiated_features: &BTreeSet<FeatureName>,
) -> Result<(), String> {
    if (!registration.services.is_empty()
        || !registration.service_dependencies.is_empty()
        || !registration.service_permissions.is_empty())
        && !negotiated_features.contains(&FeatureName::extension_services_v1())
    {
        return Err("plugin services require extension_services_v1".into());
    }
    let uses_custom_events = !registration.custom_events.is_empty()
        || !registration.custom_event_subscriptions.is_empty();
    if uses_custom_events && !negotiated_features.contains(&FeatureName::custom_event_v1()) {
        return Err(
            "initialize manifest declares custom events but custom_event_v1 was not negotiated"
                .into(),
        );
    }
    if (registration.has_config_view || registration.has_config_update)
        && !negotiated_features.contains(&FeatureName::config_api_v1())
    {
        return Err(
            "initialize manifest declares config hooks but config_api_v1 was not negotiated".into(),
        );
    }
    let uses_provider_request_error = registration
        .subscriptions
        .iter()
        .any(|hook| matches!(hook.kind, HookSubscriptionKind::ProviderRequestError { .. }));
    if uses_provider_request_error
        && !negotiated_features.contains(&FeatureName::provider_rewrite_v1())
    {
        return Err(
            "initialize manifest declares provider_request_error but provider_rewrite_v1 was not \
             negotiated"
                .into(),
        );
    }
    Ok(())
}

fn registration_from_manifest(
    extension_id: &str,
    version: &str,
    manifest: InitializeManifest,
) -> Result<ExtensionRegistration, String> {
    let identity = extension_manifest(extension_id)
        .version(version.trim())
        .build_checked()
        .map_err(|error| format!("invalid initialize manifest identity: {error}"))?;
    let extension_id = identity.id().to_owned();
    let version = identity.version().to_owned();

    let required_transport_features = manifest.required_transport_features;
    if required_transport_features
        .iter()
        .collect::<BTreeSet<_>>()
        .len()
        != required_transport_features.len()
    {
        return Err("initialize manifest contains duplicate required transport features".into());
    }
    let capabilities = manifest.capabilities;
    // workspace_sensitive_paths 是宿主信任特权:敏感路径绕过随 resource lease 生效,
    // 只授予第一方 bundled 扩展;磁盘 s5r manifest 声明它属于权限放大,直接拒绝。
    if capabilities.contains(&ExtensionCapability::WorkspaceSensitivePaths) {
        return Err(format!(
            "capability {} is reserved for bundled first-party extensions",
            ExtensionCapability::WorkspaceSensitivePaths.as_str()
        ));
    }

    let tools = manifest
        .tools
        .into_iter()
        .map(normalize_tool)
        .collect::<Result<_, _>>()?;
    let commands: Vec<SlashCommand> = manifest
        .commands
        .into_iter()
        .map(|mut command| {
            // The worker canonicalizes at registration, but this value crossed the
            // wire since; re-validate before it becomes host index state.
            astrcode_extension_sdk::extension::internal::canonicalize_command_name(
                &mut command.name,
            )?;
            Ok(command)
        })
        .collect::<Result<_, String>>()?;
    let subscriptions = manifest
        .hooks
        .into_iter()
        .map(normalize_hook)
        .collect::<Result<_, _>>()?;
    let http_routes = manifest
        .http_routes
        .into_iter()
        .map(|route| normalize_http_route(&extension_id, route))
        .collect::<Result<_, _>>()?;
    let workbench_views = manifest
        .workbench_views
        .into_iter()
        .map(|mut view| {
            view.normalize();
            astrcode_extension_sdk::extension::validate_workbench_view(&view)?;
            Ok(view)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let custom_events = normalize_custom_events(manifest.custom_events)?;
    let custom_event_subscriptions =
        normalize_custom_event_subscriptions(manifest.custom_event_subscriptions)?;

    let services = manifest
        .services
        .into_iter()
        .map(|key| key.parse())
        .collect::<Result<_, String>>()?;
    let service_dependencies = manifest
        .service_dependencies
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<_, String>>()?;
    let service_permissions = manifest
        .service_permissions
        .into_iter()
        .map(|key| key.parse())
        .collect::<Result<_, String>>()?;
    Ok(ExtensionRegistration {
        services,
        service_dependencies,
        service_permissions,
        extension_id,
        version,
        required_transport_features,
        capabilities,
        tools,
        commands,
        subscriptions,
        http_routes,
        workbench_views,
        custom_events,
        custom_event_subscriptions,
        has_config_view: manifest.has_config_view,
        has_config_update: manifest.has_config_update,
    })
}

/// 解析 `<extension_id>:<kind>:<name>` 形式的 handler 标识，校验归属与格式。
/// 格式本身由 [`HandlerId`] 单点定义；这里只补充「必须归属调用方扩展」的宿主约束。
fn parse_handler_id<'a>(
    extension_id: &str,
    handler_id: &'a HandlerId,
) -> Result<(HandlerKind, &'a str), String> {
    let (owner, kind, name) = handler_id
        .parts()
        .ok_or_else(|| format!("invalid handler id {handler_id}"))?;
    if owner != extension_id {
        return Err(format!(
            "handler {handler_id} must be attributed to extension {extension_id}"
        ));
    }
    Ok((kind, name))
}

fn validate_handler_id_kind(
    extension_id: &str,
    handler_id: &HandlerId,
    expected_kind: HandlerKind,
) -> Result<(), String> {
    let (kind, _) = parse_handler_id(extension_id, handler_id)?;
    if kind != expected_kind {
        return Err(format!(
            "handler {handler_id} has kind {}, expected {}",
            kind.as_str(),
            expected_kind.as_str()
        ));
    }
    Ok(())
}

fn normalize_tool(tool: ManifestTool) -> Result<ExtensionToolDefinition, String> {
    let execution_mode = match tool.mode {
        ManifestToolMode::Parallel => ExecutionMode::Parallel,
        ManifestToolMode::Sequential => ExecutionMode::Sequential,
    };
    let timeout = tool
        .timeout_ms
        .map(|timeout_ms| {
            if timeout_ms == 0 {
                Err("tool timeout_ms must be greater than zero".to_owned())
            } else {
                Ok(std::time::Duration::from_millis(timeout_ms))
            }
        })
        .transpose()?;
    Ok(ExtensionToolDefinition::from_definition(ToolDefinition {
        name: tool.name,
        description: tool.description,
        parameters: tool.parameters,
        strict: tool.strict,
        origin: ToolOrigin::Extension,
    })
    .with_execution_policy(ToolExecutionPolicy {
        mode: execution_mode,
        timeout,
    }))
}

fn normalize_hook(hook: ManifestHook) -> Result<HookSubscription, String> {
    let event_name = hook.event_name();
    let mode = hook.mode();
    let priority = hook.priority().unwrap_or(0);
    if priority < 0 {
        return Err(format!("{event_name} priority must be non-negative"));
    }
    let kind = match hook {
        ManifestHook::PreCompact(_) => {
            require_blocking(event_name, mode)?;
            HookSubscriptionKind::Compact {
                event: CompactEvent::PreCompact,
            }
        },
        ManifestHook::PostCompact(_) => {
            require_blocking(event_name, mode)?;
            HookSubscriptionKind::Compact {
                event: CompactEvent::PostCompact,
            }
        },
        ManifestHook::ContinueAfterStop(payload) => {
            require_blocking(event_name, mode)?;
            HookSubscriptionKind::ContinueAfterStop {
                options: ContinueAfterStopOptions {
                    max_per_turn: payload
                        .options
                        .max_per_turn
                        .unwrap_or(ContinueAfterStopOptions::default().max_per_turn),
                },
            }
        },
        ManifestHook::ProviderRequestError(payload) => {
            require_blocking(event_name, mode)?;
            HookSubscriptionKind::ProviderRequestError {
                options: ProviderRequestErrorOptions {
                    max_retries: payload
                        .options
                        .max_retries
                        .unwrap_or(ProviderRequestErrorOptions::default().max_retries),
                },
            }
        },
        ManifestHook::ToolInputTransform(payload) => {
            normalize_tool_hook(ToolHookEvent::ToolInputTransform, event_name, mode, payload)?
        },
        ManifestHook::PreToolUse(payload) => {
            normalize_tool_hook(ToolHookEvent::PreToolUse, event_name, mode, payload)?
        },
        ManifestHook::PostToolUse(payload) => {
            normalize_tool_hook(ToolHookEvent::PostToolUse, event_name, mode, payload)?
        },
        ManifestHook::PostToolUseFailure(_) => {
            normalize_lifecycle_hook(LifecycleEvent::PostToolUseFailure, event_name, mode)?
        },
        ManifestHook::ToolApprovalRequested(_) => {
            normalize_lifecycle_hook(LifecycleEvent::ToolApprovalRequested, event_name, mode)?
        },
        ManifestHook::ToolApprovalResolved(_) => {
            normalize_lifecycle_hook(LifecycleEvent::ToolApprovalResolved, event_name, mode)?
        },
        ManifestHook::SessionStart(_) => {
            normalize_lifecycle_hook(LifecycleEvent::SessionStart, event_name, mode)?
        },
        ManifestHook::SessionResume(_) => {
            normalize_lifecycle_hook(LifecycleEvent::SessionResume, event_name, mode)?
        },
        ManifestHook::SessionShutdown(_) => {
            normalize_lifecycle_hook(LifecycleEvent::SessionShutdown, event_name, mode)?
        },
        ManifestHook::TurnStart(_) => {
            normalize_lifecycle_hook(LifecycleEvent::TurnStart, event_name, mode)?
        },
        ManifestHook::TurnEnd(_) => {
            normalize_lifecycle_hook(LifecycleEvent::TurnEnd, event_name, mode)?
        },
        ManifestHook::TurnAborted(_) => {
            normalize_lifecycle_hook(LifecycleEvent::TurnAborted, event_name, mode)?
        },
        ManifestHook::StepStart(_) => {
            normalize_lifecycle_hook(LifecycleEvent::StepStart, event_name, mode)?
        },
        ManifestHook::StepEnd(_) => {
            normalize_lifecycle_hook(LifecycleEvent::StepEnd, event_name, mode)?
        },
        ManifestHook::BeforeProviderRequest(_) => {
            normalize_lifecycle_hook(LifecycleEvent::BeforeProviderRequest, event_name, mode)?
        },
        ManifestHook::ProviderContribution(_) => {
            normalize_lifecycle_hook(LifecycleEvent::ProviderContribution, event_name, mode)?
        },
        ManifestHook::AfterProviderResponse(_) => {
            normalize_lifecycle_hook(LifecycleEvent::AfterProviderResponse, event_name, mode)?
        },
        ManifestHook::ProviderRetry(_) => {
            normalize_lifecycle_hook(LifecycleEvent::ProviderRetry, event_name, mode)?
        },
        ManifestHook::UserPromptSubmit(_) => {
            normalize_lifecycle_hook(LifecycleEvent::UserPromptSubmit, event_name, mode)?
        },
        ManifestHook::UserMessageEnvelope(_) => {
            normalize_lifecycle_hook(LifecycleEvent::UserMessageEnvelope, event_name, mode)?
        },
        ManifestHook::PromptBuild(_) => {
            normalize_lifecycle_hook(LifecycleEvent::PromptBuild, event_name, mode)?
        },
        ManifestHook::PostRecap(_) => {
            normalize_lifecycle_hook(LifecycleEvent::PostRecap, event_name, mode)?
        },
        ManifestHook::SubagentSpawned(_) => {
            normalize_lifecycle_hook(LifecycleEvent::SubagentSpawned, event_name, mode)?
        },
        ManifestHook::SubagentCompleted(_) => {
            normalize_lifecycle_hook(LifecycleEvent::SubagentCompleted, event_name, mode)?
        },
    };
    Ok(HookSubscription { priority, kind })
}

fn normalize_lifecycle_hook(
    event: LifecycleEvent,
    event_name: &str,
    mode: HookMode,
) -> Result<HookSubscriptionKind, String> {
    require_supported_mode(event_name, &event, mode)?;
    Ok(HookSubscriptionKind::Lifecycle { event, mode })
}

fn normalize_custom_events(
    events: Vec<CustomEventDeclaration>,
) -> Result<Vec<CustomEventDeclaration>, String> {
    let mut seen_types = BTreeSet::new();
    let mut normalized = Vec::with_capacity(events.len());
    for mut event in events {
        canonical_registration_name(&mut event.event_type);
        if event.event_type.is_empty() || !seen_types.insert(event.event_type.clone()) {
            return Err(format!(
                "invalid or duplicate custom event `{}`",
                event.event_type
            ));
        }
        if event.schema_version == 0 {
            return Err(format!(
                "custom event `{}` requires a non-zero schema version",
                event.event_type
            ));
        }
        if !(1..=MAX_CUSTOM_EVENT_PAYLOAD_BYTES).contains(&event.max_payload_bytes) {
            return Err(format!(
                "custom event `{}` payload limit must be between 1 and \
                 {MAX_CUSTOM_EVENT_PAYLOAD_BYTES} bytes",
                event.event_type
            ));
        }
        normalized.push(event);
    }
    Ok(normalized)
}

fn normalize_custom_event_subscriptions(
    subscriptions: Vec<CustomEventSubscription>,
) -> Result<Vec<CustomEventSubscription>, String> {
    let mut seen_ids = BTreeSet::new();
    let mut normalized = Vec::with_capacity(subscriptions.len());
    for mut subscription in subscriptions {
        normalize_custom_event_subscription(&mut subscription);
        validate_custom_event_subscription(&subscription)?;
        if !seen_ids.insert(subscription.id.clone()) {
            return Err(format!(
                "duplicate custom event subscription id `{}`",
                subscription.id
            ));
        }
        normalized.push(subscription);
    }
    Ok(normalized)
}

fn require_blocking(event_name: &str, mode: HookMode) -> Result<(), String> {
    if mode != HookMode::Blocking {
        return Err(format!("{event_name} requires blocking mode"));
    }
    Ok(())
}

fn require_supported_mode(
    event_name: &str,
    event: &LifecycleEvent,
    mode: HookMode,
) -> Result<(), String> {
    if !hook_mode_is_supported(event, mode) {
        return Err(match fixed_hook_mode(event) {
            Some(required) => format!("{event_name} requires {} mode", required.as_str()),
            None => format!("{event_name} does not support {} mode", mode.as_str()),
        });
    }
    Ok(())
}

fn normalize_tool_hook(
    event: ToolHookEvent,
    event_name: &str,
    mode: HookMode,
    payload: ToolHookManifest,
) -> Result<HookSubscriptionKind, String> {
    require_supported_mode(event_name, &event.lifecycle_event(), mode)?;
    Ok(HookSubscriptionKind::ToolUse {
        event,
        mode,
        target: normalize_tool_target(event_name, payload.tools)?,
    })
}

fn normalize_tool_target(
    event_name: &str,
    tools: Option<Vec<String>>,
) -> Result<ToolHookTarget, String> {
    let Some(tools) = tools else {
        return Ok(ToolHookTarget::All);
    };
    if tools.is_empty() {
        return Err(format!(
            "{event_name} tools target must not be empty when present"
        ));
    }
    if tools.iter().any(|name| name.is_empty()) {
        return Err(format!(
            "{event_name} tools target entries must be non-empty tool names"
        ));
    }
    Ok(ToolHookTarget::names(tools))
}

fn normalize_http_route(
    extension_id: &str,
    route: ManifestHttpRoute,
) -> Result<RegisteredHttpRoute, String> {
    astrcode_extension_sdk::extension::internal::validate_extension_http_route(&route.route)?;
    validate_handler_id_kind(extension_id, &route.handler_id, HandlerKind::Http)?;
    Ok(RegisteredHttpRoute {
        route: route.route,
        handler_id: route.handler_id,
    })
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::tool::ExecutionMode;
    use astrcode_s5r_runtime::wire::manifest::ManifestHookOptions;
    use serde_json::json;

    use super::*;

    #[test]
    fn typed_s5r_manifest_normalizes_defaults_and_validates_identity() {
        let invalid_peers = [
            (
                PeerInfo {
                    name: "../escape".into(),
                    version: Some("test".into()),
                },
                "must start with an ASCII letter or digit",
            ),
            (
                PeerInfo {
                    name: "missing-version".into(),
                    version: None,
                },
                "missing version",
            ),
        ];
        for (peer, expected) in invalid_peers {
            let error =
                registration_from_s5r_manifest(&peer, InitializeManifest::default()).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }

        let manifest: InitializeManifest = serde_json::from_value(json!({
            "required_transport_features": ["authenticated_http"],
            "tools": [
                {
                    "name": "defaulted",
                    "description": "",
                    "parameters": {"type": "object"}
                },
                {
                    "name": "strict",
                    "description": "",
                    "parameters": {"type": "object"},
                    "strict": true
                },
                {
                    "name": "slow",
                    "description": "",
                    "parameters": {"type": "object"},
                    "timeout_ms": 300000
                }
            ],
            "commands": [{
                "name": "typed-command",
                "description": "Command metadata",
                "args_schema": null,
                "requires_idle": true,
                "argument_completions": false,
                "priority": 7,
                "availability": "all_transports"
            }],
            "hooks": [{"on": "turn_end", "mode": "non_blocking"}],
            "custom_events": [{
                "event_type": "defaulted.event",
                "schema_version": 1,
                "delivery": "session_durable",
                "max_payload_bytes": 65536
            }]
        }))
        .unwrap();
        let registration = registration_from_s5r_manifest(
            &PeerInfo {
                name: "defaults".into(),
                version: Some("test".into()),
            },
            manifest,
        )
        .expect("manifest should parse");

        assert_eq!(registration.extension_id, "defaults");
        assert_eq!(registration.version, "test");
        assert_eq!(
            registration.required_transport_features,
            [astrcode_extension_sdk::extension::TransportFeature::AuthenticatedHttp]
        );
        assert!(!registration.tools[0].strict);
        assert_eq!(
            registration.tools[0].execution_policy().mode,
            ExecutionMode::Sequential
        );
        assert!(registration.tools[1].strict);
        assert_eq!(registration.tools[0].execution_policy().timeout, None);
        assert_eq!(registration.tools[1].execution_policy().timeout, None);
        assert_eq!(
            registration.tools[2].execution_policy().timeout,
            Some(std::time::Duration::from_millis(300_000))
        );
        assert!(registration.capabilities.is_empty());
        assert!(registration.http_routes.is_empty());
        assert_eq!(registration.commands[0].description, "Command metadata");
        assert!(registration.commands[0].requires_idle);
        assert_eq!(registration.commands[0].priority, 7);
        assert!(matches!(
            &registration.subscriptions[0],
            HookSubscription {
                priority: 0,
                kind: HookSubscriptionKind::Lifecycle {
                    mode: HookMode::NonBlocking,
                    ..
                },
            }
        ));
        assert_eq!(registration.custom_events[0].schema_version, 1);
        assert_eq!(
            registration.custom_events[0].delivery,
            astrcode_extension_sdk::extension::CustomEventDelivery::SessionDurable
        );
        assert_eq!(registration.custom_events[0].max_payload_bytes, 64 * 1024);
        assert!(
            validate_registration_features(&registration, &BTreeSet::new()).is_err(),
            "custom-event declarations require the negotiated feature"
        );
        assert!(
            validate_registration_features(
                &registration,
                &BTreeSet::from([FeatureName::custom_event_v1()])
            )
            .is_ok()
        );
    }

    #[test]
    fn s5r_tool_timeout_must_be_positive() {
        let tool: ManifestTool = serde_json::from_value(json!({
            "name": "invalid-timeout",
            "description": "",
            "parameters": {"type": "object"},
            "timeout_ms": 0
        }))
        .unwrap();
        let manifest = InitializeManifest {
            tools: vec![tool],
            ..InitializeManifest::default()
        };

        let error = registration_from_manifest("timeout-test", "test", manifest).unwrap_err();
        assert_eq!(error, "tool timeout_ms must be greater than zero");
    }

    #[test]
    fn s5r_manifest_rejects_bundled_only_sensitive_path_capability() {
        let manifest: InitializeManifest = serde_json::from_value(json!({
            "required_transport_features": [],
            "capabilities": ["workspace_read", "workspace_sensitive_paths"]
        }))
        .unwrap();

        let error = registration_from_manifest("sensitive-grab", "test", manifest).unwrap_err();
        assert_eq!(
            error,
            "capability workspace_sensitive_paths is reserved for bundled first-party extensions"
        );
    }

    #[test]
    fn s5r_config_hooks_require_negotiated_config_api_v1_feature() {
        let manifest: InitializeManifest = serde_json::from_value(json!({
            "required_transport_features": [],
            "has_config_view": true,
            "has_config_update": true
        }))
        .unwrap();
        let registration = registration_from_manifest("cfg-test", "1.0.0", manifest).unwrap();
        assert!(registration.has_config_view);
        assert!(registration.has_config_update);
        assert!(
            validate_registration_features(&registration, &BTreeSet::new()).is_err(),
            "config hooks must require config_api_v1"
        );
        assert!(
            validate_registration_features(
                &registration,
                &BTreeSet::from([FeatureName::config_api_v1()])
            )
            .is_ok()
        );
    }

    #[test]
    fn s5r_hook_priority_defaults_to_zero_and_rejects_negative() {
        let hook = serde_json::from_value(
            json!({"on": "turn_end", "mode": "non_blocking", "priority": 5}),
        )
        .unwrap();
        assert_eq!(normalize_hook(hook).unwrap().priority, 5);

        let hook =
            serde_json::from_value(json!({"on": "turn_end", "mode": "non_blocking"})).unwrap();
        assert_eq!(normalize_hook(hook).unwrap().priority, 0);

        let hook =
            serde_json::from_value(json!({"on": "pre_compact", "mode": "blocking", "priority": 3}))
                .unwrap();
        assert!(matches!(
            normalize_hook(hook),
            Ok(HookSubscription {
                priority: 3,
                kind: HookSubscriptionKind::Compact {
                    event: CompactEvent::PreCompact,
                },
            })
        ));

        let hook = serde_json::from_value(
            json!({"on": "turn_end", "mode": "non_blocking", "priority": -1}),
        )
        .unwrap();
        assert_eq!(
            normalize_hook(hook).unwrap_err(),
            "turn_end priority must be non-negative"
        );
    }

    #[test]
    fn s5r_hook_tools_target_is_normalized_and_scoped_to_tool_hooks() {
        let hook = serde_json::from_value(
            json!({"on": "pre_tool_use", "mode": "blocking", "tools": ["shell", "write"]}),
        )
        .unwrap();
        let subscription = normalize_hook(hook).unwrap();
        assert!(matches!(
            &subscription.kind,
            HookSubscriptionKind::ToolUse {
                event: ToolHookEvent::PreToolUse,
                target: ToolHookTarget::Names(names),
                ..
            } if names.len() == 2 && names.contains("shell")
        ));

        let hook =
            serde_json::from_value(json!({"on": "pre_tool_use", "mode": "blocking"})).unwrap();
        assert!(matches!(
            normalize_hook(hook).unwrap().kind,
            HookSubscriptionKind::ToolUse {
                target: ToolHookTarget::All,
                ..
            }
        ));

        let hook = serde_json::from_value(
            json!({"on": "post_tool_use", "mode": "advisory", "tools": ["shell"]}),
        )
        .unwrap();
        assert!(matches!(
            normalize_hook(hook).unwrap().kind,
            HookSubscriptionKind::ToolUse {
                event: ToolHookEvent::PostToolUse,
                mode: HookMode::Advisory,
                ..
            }
        ));

        let rejected = [
            (
                json!({"on": "pre_tool_use", "mode": "blocking", "tools": []}),
                "pre_tool_use tools target must not be empty when present",
            ),
            (
                json!({"on": "pre_tool_use", "mode": "blocking", "tools": [""]}),
                "pre_tool_use tools target entries must be non-empty tool names",
            ),
        ];
        for (value, expected_error) in rejected {
            let hook = serde_json::from_value(value).unwrap();
            assert_eq!(normalize_hook(hook).unwrap_err(), expected_error);
        }

        // 家族外字段在线缆类型上不可表达,反序列化期即被拒绝。
        for invalid in [
            json!({"on": "turn_end", "mode": "non_blocking", "tools": ["shell"]}),
            json!({"on": "pre_compact", "mode": "blocking", "tools": ["shell"]}),
            json!({"on": "turn_end", "mode": "non_blocking", "options": {"max_per_turn": 2}}),
        ] {
            assert!(serde_json::from_value::<ManifestHook>(invalid).is_err());
        }
    }

    #[test]
    fn s5r_hook_modes_match_dispatch_contract() {
        let cases = [
            ("tool_input_transform", "blocking", None),
            (
                "tool_input_transform",
                "advisory",
                Some("tool_input_transform requires blocking mode"),
            ),
            ("pre_tool_use", "blocking", None),
            (
                "pre_tool_use",
                "non_blocking",
                Some("pre_tool_use requires blocking mode"),
            ),
            ("post_tool_use", "advisory", None),
            ("before_provider_request", "non_blocking", None),
            ("turn_start", "blocking", None),
            ("user_prompt_submit", "blocking", None),
            ("turn_end", "advisory", None),
            (
                "turn_end",
                "blocking",
                Some("turn_end does not support blocking mode"),
            ),
            ("after_provider_response", "advisory", None),
            (
                "after_provider_response",
                "blocking",
                Some("after_provider_response requires advisory mode"),
            ),
            ("prompt_build", "blocking", None),
            (
                "prompt_build",
                "non_blocking",
                Some("prompt_build requires blocking mode"),
            ),
            ("pre_compact", "blocking", None),
            (
                "pre_compact",
                "advisory",
                Some("pre_compact requires blocking mode"),
            ),
            ("post_compact", "blocking", None),
            (
                "post_compact",
                "non_blocking",
                Some("post_compact requires blocking mode"),
            ),
            ("continue_after_stop", "blocking", None),
            (
                "continue_after_stop",
                "advisory",
                Some("continue_after_stop requires blocking mode"),
            ),
            ("user_message_envelope", "blocking", None),
            (
                "user_message_envelope",
                "advisory",
                Some("user_message_envelope requires blocking mode"),
            ),
        ];

        for (on, mode, expected_error) in cases {
            let hook = serde_json::from_value(json!({"on": on, "mode": mode})).unwrap();
            let result = normalize_hook(hook);
            match expected_error {
                Some(expected_error) => assert_eq!(result.unwrap_err(), expected_error),
                None => assert!(result.is_ok(), "{on}/{mode}: {result:?}"),
            }
        }

        assert!(matches!(
            normalize_hook(ManifestHook::new(
                CompactEvent::PreCompact.into(),
                HookMode::Blocking,
                ManifestHookOptions::default(),
            )),
            Ok(HookSubscription {
                priority: 0,
                kind: HookSubscriptionKind::Compact {
                    event: CompactEvent::PreCompact,
                },
            })
        ));
    }
}
