//! Typed initialization declaration shared by S5R workers and the host.
//!
//! One of three manifest layers: this is the S5R handshake declaration the
//! worker sends once running; [`astrcode_extension_sdk::extension::ExtensionManifest`]
//! is the bundled authoring identity, and
//! [`astrcode_extension_sdk::extension::ExtensionPackageManifest`] is the
//! package-file discovery metadata.

pub use astrcode_extension_sdk::wire::{
    CompactEvent, ContinueAfterStopLimit, HookMode, LifecycleEvent,
};
use astrcode_extension_sdk::wire::{
    ExtensionCapability, SlashCommand, TransportFeature, WorkbenchView,
    custom_event::{CustomEventDeclaration, CustomEventSubscription},
    extension_http::ExtensionHttpRoute,
    service::ServiceDependencyDto,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire::HandlerId;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitializeManifest {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_dependencies: Vec<ServiceDependencyDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_permissions: Vec<String>,
    pub required_transport_features: Vec<TransportFeature>,
    #[serde(default)]
    pub capabilities: Vec<ExtensionCapability>,
    #[serde(default)]
    pub tools: Vec<ManifestTool>,
    #[serde(default)]
    pub hooks: Vec<ManifestHook>,
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    #[serde(default)]
    pub http_routes: Vec<ManifestHttpRoute>,
    #[serde(default)]
    pub custom_events: Vec<CustomEventDeclaration>,
    #[serde(default)]
    pub custom_event_subscriptions: Vec<CustomEventSubscription>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workbench_views: Vec<WorkbenchView>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_config_view: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_config_update: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub mode: ManifestToolMode,
    /// Per-tool invoke timeout in milliseconds; absent means the host default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestToolMode {
    Parallel,
    #[default]
    Sequential,
}

macro_rules! manifest_hooks {
    (
        common_lifecycle: [ $($common_lc:ident),* $(,)? ],
        tool_lifecycle: [ $($tool_lc:ident),* $(,)? ],
        compact: [ $($compact:ident),* $(,)? ],
        continue_after_stop: $cas:ident,
        provider_request_error: $pre:ident $(,)?
    ) => {
        /// Hook subscription declaration in an S5R manifest.
        ///
        /// The event name is carried by the variant tag (the `on` field); payloads differ per family:
        /// only tool hooks carry `tools`, `continue_after_stop` carries `max_per_turn`, and
        /// `provider_request_error` carries `max_retries`. Invalid field combinations are rejected
        /// at deserialization time and are unrepresentable in the type.
        #[derive(Debug, Clone, Serialize, Deserialize)]
        #[serde(tag = "on", rename_all = "snake_case")]
        pub enum ManifestHook {
            $($tool_lc(ToolHookManifest),)*
            $($common_lc(CommonHookManifest),)*
            $cas(ContinueAfterStopHookManifest),
            $pre(ProviderRequestErrorHookManifest),
            $($compact(CommonHookManifest),)*
        }

        impl ManifestHook {
            /// Construct a declaration for a semantic event. `options` projects `max_per_turn`
            /// onto `ContinueAfterStop`, `max_retries` onto `ProviderRequestError`, and ignores
            /// options for all other events.
            pub fn new(on: ManifestHookEvent, mode: HookMode, options: ManifestHookOptions) -> Self {
                fn common(mode: HookMode) -> CommonHookManifest {
                    CommonHookManifest {
                        mode,
                        priority: None,
                    }
                }
                fn tool(mode: HookMode) -> ToolHookManifest {
                    ToolHookManifest {
                        mode,
                        priority: None,
                        tools: None,
                    }
                }
                match on {
                    $(
                        ManifestHookEvent::Compact(CompactEvent::$compact) => {
                            Self::$compact(common(mode))
                        },
                    )*
                    ManifestHookEvent::Lifecycle(event) => match event {
                        $(
                            LifecycleEvent::$tool_lc => Self::$tool_lc(tool(mode)),
                        )*
                        LifecycleEvent::$cas => Self::$cas(ContinueAfterStopHookManifest {
                            mode,
                            priority: None,
                            options: ContinueAfterStopHookOptions {
                                max_per_turn: options.max_per_turn,
                            },
                        }),
                        LifecycleEvent::$pre => Self::$pre(ProviderRequestErrorHookManifest {
                            mode,
                            priority: None,
                            options: ProviderRequestErrorHookOptions {
                                max_retries: options.max_retries,
                            },
                        }),
                        $(
                            LifecycleEvent::$common_lc => Self::$common_lc(common(mode)),
                        )*
                    },
                }
            }

            /// The semantic event corresponding to this variant tag.
            pub fn event(&self) -> ManifestHookEvent {
                match self {
                    $(Self::$compact(_) => CompactEvent::$compact.into(),)*
                    $(Self::$tool_lc(_) => LifecycleEvent::$tool_lc.into(),)*
                    Self::$cas(_) => LifecycleEvent::$cas.into(),
                    Self::$pre(_) => LifecycleEvent::$pre.into(),
                    $(Self::$common_lc(_) => LifecycleEvent::$common_lc.into(),)*
                }
            }

            pub fn event_name(&self) -> &'static str {
                self.event().as_str()
            }

            pub fn mode(&self) -> HookMode {
                match self {
                    $(Self::$tool_lc(p) => p.mode,)*
                    Self::$cas(p) => p.mode,
                    Self::$pre(p) => p.mode,
                    $(Self::$common_lc(p) => p.mode,)*
                    $(Self::$compact(p) => p.mode,)*
                }
            }

            pub fn priority(&self) -> Option<i32> {
                match self {
                    $(Self::$tool_lc(p) => p.priority,)*
                    Self::$cas(p) => p.priority,
                    Self::$pre(p) => p.priority,
                    $(Self::$common_lc(p) => p.priority,)*
                    $(Self::$compact(p) => p.priority,)*
                }
            }

            pub fn set_priority(&mut self, priority: Option<i32>) {
                let slot = match self {
                    $(Self::$tool_lc(p) => &mut p.priority,)*
                    Self::$cas(p) => &mut p.priority,
                    Self::$pre(p) => &mut p.priority,
                    $(Self::$common_lc(p) => &mut p.priority,)*
                    $(Self::$compact(p) => &mut p.priority,)*
                };
                *slot = priority;
            }

            /// Set the tool filter; non-tool hooks have no such field in the type and return `false`.
            pub fn set_tool_target(&mut self, tools: Vec<String>) -> bool {
                match self {
                    $(
                        Self::$tool_lc(p) => {
                            p.tools = Some(tools);
                            true
                        },
                    )*
                    _ => false,
                }
            }
        }
    };
}

manifest_hooks!(
    common_lifecycle: [
        PostToolUseFailure,
        ToolApprovalRequested,
        ToolApprovalResolved,
        SessionStart,
        SessionResume,
        SessionShutdown,
        TurnStart,
        TurnEnd,
        TurnAborted,
        StepStart,
        StepEnd,
        BeforeProviderRequest,
        ProviderContribution,
        AfterProviderResponse,
        ProviderRetry,
        UserPromptSubmit,
        UserMessageEnvelope,
        PromptBuild,
        PostRecap,
        SubagentSpawned,
        SubagentCompleted,
    ],
    tool_lifecycle: [ToolInputTransform, PreToolUse, PostToolUse],
    compact: [PreCompact, PostCompact],
    continue_after_stop: ContinueAfterStop,
    provider_request_error: ProviderRequestError,
);

/// Declaration payload for most hooks: mode and an optional priority only.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommonHookManifest {
    pub mode: HookMode,
    /// Optional scheduling priority, defaulting to 0; the host dispatches in descending order,
    /// and equal priorities keep registration order. When absent it is omitted from
    /// serialization, so old hosts' field validation is unaffected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
}

/// Declaration payload for tool hooks: additionally carries an exact tool-name filter; by
/// default matches all tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolHookManifest {
    pub mode: HookMode,
    /// Same semantics as [`CommonHookManifest::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    /// Exact tool-name filter; when absent it is omitted from serialization, with the same
    /// compatibility semantics as `priority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

/// Declaration payload for `continue_after_stop`: additionally carries the per-turn continuation
/// limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinueAfterStopHookManifest {
    pub mode: HookMode,
    /// Same semantics as [`CommonHookManifest::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "ContinueAfterStopHookOptions::is_empty"
    )]
    pub options: ContinueAfterStopHookOptions,
}

/// Wire options accepted exclusively by `continue_after_stop`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContinueAfterStopHookOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_turn: Option<ContinueAfterStopLimit>,
}

impl ContinueAfterStopHookOptions {
    pub fn is_empty(&self) -> bool {
        self.max_per_turn.is_none()
    }
}

/// Declaration payload for `provider_request_error`: additionally carries the per-extension retry
/// cap.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequestErrorHookManifest {
    pub mode: HookMode,
    /// Same semantics as [`CommonHookManifest::priority`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(
        default,
        skip_serializing_if = "ProviderRequestErrorHookOptions::is_empty"
    )]
    pub options: ProviderRequestErrorHookOptions,
}

/// Wire options accepted exclusively by `provider_request_error`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequestErrorHookOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
}

impl ProviderRequestErrorHookOptions {
    pub fn is_empty(&self) -> bool {
        self.max_retries.is_none()
    }
}

/// Hook event encoded by an S5R manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ManifestHookEvent {
    Lifecycle(LifecycleEvent),
    Compact(CompactEvent),
}

impl ManifestHookEvent {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Lifecycle(event) => event.as_str(),
            Self::Compact(event) => event.as_str(),
        }
    }
}

impl From<LifecycleEvent> for ManifestHookEvent {
    fn from(event: LifecycleEvent) -> Self {
        Self::Lifecycle(event)
    }
}

impl From<CompactEvent> for ManifestHookEvent {
    fn from(event: CompactEvent) -> Self {
        Self::Compact(event)
    }
}

/// Builder options passed to [`ManifestHook::new`]; each event projects only its own field onto
/// its typed wire options struct.
#[derive(Debug, Clone, Default)]
pub struct ManifestHookOptions {
    pub max_per_turn: Option<ContinueAfterStopLimit>,
    pub max_retries: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestHttpRoute {
    pub route: ExtensionHttpRoute,
    pub handler_id: HandlerId,
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::wire::command::{
        CommandAvailability, CommandExecution, SessionCommandKind,
    };

    use super::*;

    #[test]
    fn manifest_hook_priority_is_optional_and_omitted_when_default() {
        let without: ManifestHook =
            serde_json::from_value(serde_json::json!({"on": "turn_end", "mode": "non_blocking"}))
                .unwrap();
        assert_eq!(without.priority(), None);
        assert!(
            serde_json::to_value(&without)
                .unwrap()
                .get("priority")
                .is_none(),
            "default priority must stay absent for old hosts"
        );

        let with: ManifestHook = serde_json::from_value(
            serde_json::json!({"on": "turn_end", "mode": "non_blocking", "priority": 9}),
        )
        .unwrap();
        assert_eq!(with.priority(), Some(9));
        assert_eq!(serde_json::to_value(&with).unwrap()["priority"], 9);
    }

    #[test]
    fn manifest_hook_tools_lives_only_on_tool_hook_variants() {
        let without: ManifestHook =
            serde_json::from_value(serde_json::json!({"on": "pre_tool_use", "mode": "blocking"}))
                .unwrap();
        assert!(
            serde_json::to_value(&without)
                .unwrap()
                .get("tools")
                .is_none(),
            "default tools must stay absent for old hosts"
        );

        let with: ManifestHook = serde_json::from_value(
            serde_json::json!({"on": "pre_tool_use", "mode": "blocking", "tools": ["shell"]}),
        )
        .unwrap();
        assert_eq!(serde_json::to_value(&with).unwrap()["tools"][0], "shell");

        for invalid in [
            serde_json::json!({"on": "turn_end", "mode": "non_blocking", "tools": ["shell"]}),
            serde_json::json!({"on": "pre_compact", "mode": "blocking", "tools": ["shell"]}),
            serde_json::json!({"on": "turn_end", "mode": "non_blocking", "options": {"max_per_turn": 2}}),
            serde_json::json!({"on": "pre_tool_use", "mode": "blocking", "options": {"max_per_turn": 2}}),
            serde_json::json!({"on": "continue_after_stop", "mode": "blocking", "options": {"max_retries": 2}}),
            serde_json::json!({"on": "provider_request_error", "mode": "blocking", "options": {"max_per_turn": 2}}),
        ] {
            assert!(
                serde_json::from_value::<ManifestHook>(invalid.clone()).is_err(),
                "family-foreign fields must fail deserialization: {invalid}"
            );
        }
    }

    #[test]
    fn initialize_manifest_preserves_required_shapes_and_rejects_unknown_values() {
        let manifest = InitializeManifest {
            services: Vec::new(),
            service_dependencies: Vec::new(),
            service_permissions: Vec::new(),
            required_transport_features: vec![TransportFeature::AuthenticatedHttp],
            capabilities: Vec::new(),
            tools: Vec::new(),
            hooks: vec![ManifestHook::new(
                LifecycleEvent::ContinueAfterStop.into(),
                HookMode::Blocking,
                ManifestHookOptions {
                    max_per_turn: Some(ContinueAfterStopLimit::unlimited()),
                    ..ManifestHookOptions::default()
                },
            )],
            commands: vec![SlashCommand {
                name: "inspect".into(),
                description: "Inspect session state".into(),
                args_schema: Some(serde_json::json!({ "type": "string" })),
                requires_idle: true,
                argument_completions: true,
                priority: 17,
                availability: CommandAvailability::InteractiveOnly,
                execution: CommandExecution::Host(SessionCommandKind::SelectModel),
            }],
            http_routes: Vec::new(),
            custom_events: Vec::new(),
            custom_event_subscriptions: Vec::new(),
            workbench_views: Vec::new(),
            has_config_view: false,
            has_config_update: false,
        };
        let value = serde_json::to_value(manifest).unwrap();
        assert!(
            value.get("has_config_view").is_none() && value.get("has_config_update").is_none(),
            "default false config flags must stay absent for older hosts"
        );
        assert_eq!(value["hooks"][0]["options"]["max_per_turn"], -1);
        let command = &value["commands"][0];
        assert_eq!(
            command["args_schema"],
            serde_json::json!({ "type": "string" })
        );
        assert_eq!(command["requires_idle"], true);
        assert_eq!(command["argument_completions"], true);
        assert_eq!(command["priority"], 17);
        assert_eq!(command["availability"], "interactive_only");
        assert_eq!(
            command["execution"],
            serde_json::json!({"kind": "host", "command": "select_model"})
        );
        let decoded = serde_json::from_value::<InitializeManifest>(value.clone()).unwrap();
        assert_eq!(
            decoded.required_transport_features,
            [TransportFeature::AuthenticatedHttp]
        );

        let mut missing_transport_requirements = value;
        missing_transport_requirements
            .as_object_mut()
            .unwrap()
            .remove("required_transport_features");
        assert!(
            serde_json::from_value::<InitializeManifest>(missing_transport_requirements).is_err()
        );

        for invalid in [
            serde_json::json!({"required_transport_features": [], "future_field": true}),
            serde_json::json!({
                "required_transport_features": [],
                "hooks": [{"on": "unknown", "mode": "blocking"}]
            }),
            serde_json::json!({
                "required_transport_features": [],
                "hooks": [{"on": "turn_end", "mode": "unknown"}]
            }),
            serde_json::json!({"required_transport_features": [], "tools": [{
                "name": "tool",
                "description": "",
                "parameters": {},
                "mode": "unknown"
            }]}),
        ] {
            assert!(serde_json::from_value::<InitializeManifest>(invalid).is_err());
        }

        let command = serde_json::json!({
            "name": "inspect",
            "description": "Inspect session state",
            "args_schema": null,
            "requires_idle": false,
            "argument_completions": false,
            "priority": 0,
            "availability": "all_transports",
            "execution": {"kind": "extension"}
        });
        for required_field in [
            "name",
            "description",
            "args_schema",
            "requires_idle",
            "argument_completions",
            "priority",
            "availability",
            "execution",
        ] {
            let mut incomplete = command.clone();
            incomplete.as_object_mut().unwrap().remove(required_field);
            assert!(
                serde_json::from_value::<InitializeManifest>(serde_json::json!({
                    "required_transport_features": [],
                    "commands": [incomplete]
                }))
                .is_err(),
                "missing command field {required_field} must be rejected"
            );
        }
    }
}
