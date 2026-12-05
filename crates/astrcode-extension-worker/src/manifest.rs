//! Compiles an `impl Extension` + `Registrar` into an S5R `InitializeManifest` and handler table.

use std::{collections::HashMap, sync::Arc, time::Duration};

use astrcode_extension_sdk::{
    extension::{
        AfterProviderResponseHandler, BeforeProviderRequestHandler, CommandExecution,
        CommandHandler, ContinueAfterStopHandler, CustomEventDeclaration, CustomEventHandler,
        Extension, ExtensionCapability, ExtensionHttpHandler, ExtensionHttpRoute,
        ExtensionRegistrations, HookMode, LifecycleEvent, LifecycleHandler, PostCompactHandler,
        PostToolUseHandler, PreCompactHandler, PreToolUseHandler, PromptBuildHandler,
        ProviderContributionHandler, ProviderRequestErrorHandler, Registrar, ServiceHandler,
        ToolHandler, ToolHookTarget, ToolInputTransformHandler, UserMessageEnvelopeHandler,
    },
    tool::ExecutionMode,
    wire::WireErrorCode,
};
use astrcode_s5r_runtime::wire::{
    HandlerId, HandlerKind,
    manifest::{
        InitializeManifest, ManifestHook, ManifestHookEvent, ManifestHookOptions,
        ManifestHttpRoute, ManifestTool, ManifestToolMode,
    },
    protocol::ErrorPayload,
};

use crate::error::registration_error_to_payload;

pub(crate) enum CompiledHook {
    ToolInputTransform(Arc<dyn ToolInputTransformHandler>),
    PreToolUse(Arc<dyn PreToolUseHandler>),
    PostToolUse(Arc<dyn PostToolUseHandler>),
    BeforeProviderRequest(Arc<dyn BeforeProviderRequestHandler>),
    AfterProviderResponse(Arc<dyn AfterProviderResponseHandler>),
    ProviderContribution(Arc<dyn ProviderContributionHandler>),
    ProviderRequestError(Arc<dyn ProviderRequestErrorHandler>),
    PromptBuild(Arc<dyn PromptBuildHandler>),
    PreCompact(Arc<dyn PreCompactHandler>),
    PostCompact(Arc<dyn PostCompactHandler>),
    ContinueAfterStop(Arc<dyn ContinueAfterStopHandler>),
    UserMessageEnvelope(Arc<dyn UserMessageEnvelopeHandler>),
    Lifecycle(Arc<dyn LifecycleHandler>),
}

pub(crate) struct CompiledHttpRoute {
    pub(crate) route: ExtensionHttpRoute,
    pub(crate) handler: Arc<dyn ExtensionHttpHandler>,
}

pub(crate) struct CompiledWorker {
    pub(crate) extension_id: String,
    pub(crate) version: String,
    pub(crate) capabilities: Vec<ExtensionCapability>,
    pub(crate) custom_event_declarations: Vec<CustomEventDeclaration>,
    pub(crate) manifest: InitializeManifest,
    pub(crate) tools: HashMap<String, Arc<dyn ToolHandler>>,
    pub(crate) hooks: HashMap<String, CompiledHook>,
    pub(crate) custom_events: HashMap<String, Arc<dyn CustomEventHandler>>,
    pub(crate) commands: HashMap<String, Arc<dyn CommandHandler>>,
    pub(crate) http_routes: HashMap<String, CompiledHttpRoute>,
    pub(crate) services: HashMap<String, Arc<dyn ServiceHandler>>,
}

pub(crate) fn compile_extension(extension: &dyn Extension) -> Result<CompiledWorker, ErrorPayload> {
    let ext_manifest = extension.manifest();
    let mut registrar = Registrar::new();
    extension.register(&mut registrar);
    let (ext_manifest, registrations) = registrar
        .finish(ext_manifest)
        .map_err(registration_error_to_payload)?;

    reject_unsupported_capabilities(&ext_manifest)?;
    reject_unsupported_registrations(&registrations)?;

    let extension_id = ext_manifest.id().to_owned();
    let version = ext_manifest.version().to_owned();
    let capabilities = ext_manifest.capabilities().to_vec();
    let custom_event_declarations = registrations.custom_event_declarations().to_vec();

    let mut manifest = InitializeManifest {
        services: registrations
            .services()
            .iter()
            .map(|service| service.key().to_string())
            .collect(),
        service_dependencies: ext_manifest.dependencies().iter().map(Into::into).collect(),
        service_permissions: ext_manifest
            .service_permissions()
            .iter()
            .map(|key| key.to_string())
            .collect(),
        required_transport_features: ext_manifest.required_transport_features().to_vec(),
        capabilities: capabilities.clone(),
        custom_events: custom_event_declarations.clone(),
        custom_event_subscriptions: registrations
            .custom_event_subscriptions()
            .iter()
            .map(|sub| sub.subscription().clone())
            .collect(),
        workbench_views: registrations.workbench_views().to_vec(),
        ..InitializeManifest::default()
    };

    let services = registrations
        .services()
        .iter()
        .map(|s| (s.key().to_string(), Arc::clone(s.handler())))
        .collect();
    let custom_events = registrations
        .custom_event_subscriptions()
        .iter()
        .map(|sub| (sub.subscription().id.clone(), Arc::clone(sub.handler())))
        .collect();

    let tools = compile_tools(&registrations, &mut manifest.tools)?;
    let commands = compile_commands(&registrations, &mut manifest.commands)?;
    let http_routes =
        compile_http_routes(&extension_id, &registrations, &mut manifest.http_routes)?;
    let hooks = compile_hooks(&registrations, &mut manifest.hooks)?;

    Ok(CompiledWorker {
        extension_id,
        version,
        capabilities,
        custom_event_declarations,
        manifest,
        tools,
        hooks,
        custom_events,
        commands,
        http_routes,
        services,
    })
}

fn reject_unsupported_capabilities(
    manifest: &astrcode_extension_sdk::extension::ExtensionManifest,
) -> Result<(), ErrorPayload> {
    if manifest
        .capabilities()
        .contains(&ExtensionCapability::WorkspaceSensitivePaths)
    {
        return Err(ErrorPayload::new(
            WireErrorCode::PermissionDenied,
            format!(
                "capability {} is reserved for bundled first-party extensions",
                ExtensionCapability::WorkspaceSensitivePaths.as_str()
            ),
        ));
    }
    Ok(())
}

fn reject_unsupported_registrations(
    registrations: &ExtensionRegistrations,
) -> Result<(), ErrorPayload> {
    let unsupported = [
        (
            !registrations.tool_discoveries().is_empty(),
            "dynamic tool discovery is not supported over S5R",
        ),
        (
            !registrations.command_discoveries().is_empty(),
            "dynamic command discovery is not supported over S5R",
        ),
        (
            !registrations.workbench_assets().is_empty(),
            "workbench assets are not supported over S5R",
        ),
        (
            !registrations.keybindings().is_empty(),
            "keybindings are not supported over S5R",
        ),
        (
            !registrations.status_items().is_empty(),
            "status items are not supported over S5R",
        ),
    ];
    for (present, message) in unsupported {
        if present {
            return Err(ErrorPayload::new(WireErrorCode::Unsupported, message));
        }
    }
    Ok(())
}

fn compile_tools(
    registrations: &ExtensionRegistrations,
    out: &mut Vec<ManifestTool>,
) -> Result<HashMap<String, Arc<dyn ToolHandler>>, ErrorPayload> {
    let mut tools = HashMap::with_capacity(registrations.tools().len());
    for reg in registrations.tools() {
        let def = reg.definition();
        let policy = reg.execution_policy();
        let timeout_ms = policy.timeout.map(validate_tool_timeout_ms).transpose()?;
        out.push(ManifestTool {
            name: def.name.clone(),
            description: def.description.clone(),
            parameters: def.parameters.clone(),
            strict: def.strict,
            mode: match policy.mode {
                ExecutionMode::Parallel => ManifestToolMode::Parallel,
                ExecutionMode::Sequential => ManifestToolMode::Sequential,
            },
            timeout_ms,
        });
        tools.insert(def.name.clone(), Arc::clone(reg.handler()));
    }
    Ok(tools)
}

fn validate_tool_timeout_ms(timeout: Duration) -> Result<u64, ErrorPayload> {
    let timeout_ms = u64::try_from(timeout.as_millis()).map_err(|_| {
        ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "tool timeout exceeds the S5R millisecond range",
        )
    })?;
    if timeout_ms == 0 {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "tool timeout must be at least one millisecond",
        ));
    }
    Ok(timeout_ms)
}

fn compile_commands(
    registrations: &ExtensionRegistrations,
    out: &mut Vec<astrcode_extension_sdk::extension::SlashCommand>,
) -> Result<HashMap<String, Arc<dyn CommandHandler>>, ErrorPayload> {
    let mut commands = HashMap::with_capacity(registrations.commands().len());
    for (command, handler) in registrations.commands() {
        if matches!(command.execution, CommandExecution::Host(_)) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidHookRegistration,
                format!(
                    "command `{}` is host-executed and cannot be declared by a disk extension",
                    command.name
                ),
            ));
        }
        let Some(handler) = handler else {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidHookRegistration,
                format!(
                    "extension command `{}` is missing its handler",
                    command.name
                ),
            ));
        };
        out.push(command.clone());
        commands.insert(command.name.clone(), Arc::clone(handler));
    }
    Ok(commands)
}

fn compile_http_routes(
    extension_id: &str,
    registrations: &ExtensionRegistrations,
    out: &mut Vec<ManifestHttpRoute>,
) -> Result<HashMap<String, CompiledHttpRoute>, ErrorPayload> {
    let mut routes = HashMap::with_capacity(registrations.http_routes().len());
    for (index, entry) in registrations.http_routes().iter().enumerate() {
        let handler_name = format!("route_{index}");
        let handler_id = HandlerId::new(extension_id, HandlerKind::Http, &handler_name)
            .map_err(|error| ErrorPayload::new(WireErrorCode::InvalidHookRegistration, error))?;
        out.push(ManifestHttpRoute {
            route: entry.route.clone(),
            handler_id,
        });
        routes.insert(
            handler_name,
            CompiledHttpRoute {
                route: entry.route.clone(),
                handler: Arc::clone(&entry.handler),
            },
        );
    }
    Ok(routes)
}

fn compile_hooks(
    registrations: &ExtensionRegistrations,
    out: &mut Vec<ManifestHook>,
) -> Result<HashMap<String, CompiledHook>, ErrorPayload> {
    let mut hooks = HashMap::new();

    for reg in registrations.tool_input_transforms() {
        let event_name = LifecycleEvent::ToolInputTransform.as_str();
        let manifest_hook = build_manifest_hook(
            LifecycleEvent::ToolInputTransform.into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            reg.priority,
            Some(&reg.target),
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event_name,
            manifest_hook,
            CompiledHook::ToolInputTransform(Arc::clone(&reg.handler)),
        )?;
    }

    for reg in registrations.pre_tool_use() {
        let event_name = LifecycleEvent::PreToolUse.as_str();
        let manifest_hook = build_manifest_hook(
            LifecycleEvent::PreToolUse.into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            reg.priority,
            Some(&reg.target),
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event_name,
            manifest_hook,
            CompiledHook::PreToolUse(Arc::clone(&reg.handler)),
        )?;
    }

    for reg in registrations.post_tool_use() {
        let event_name = LifecycleEvent::PostToolUse.as_str();
        let manifest_hook = build_manifest_hook(
            LifecycleEvent::PostToolUse.into(),
            reg.mode,
            ManifestHookOptions::default(),
            reg.priority,
            Some(&reg.target),
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event_name,
            manifest_hook,
            CompiledHook::PostToolUse(Arc::clone(&reg.handler)),
        )?;
    }

    for (mode, priority, handler) in registrations.before_provider_request() {
        let lifecycle = LifecycleEvent::BeforeProviderRequest;
        let manifest_hook = build_manifest_hook(
            lifecycle.clone().into(),
            *mode,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            lifecycle.as_str(),
            manifest_hook,
            CompiledHook::BeforeProviderRequest(Arc::clone(handler)),
        )?;
    }

    for (priority, handler) in registrations.after_provider_response() {
        let lifecycle = LifecycleEvent::AfterProviderResponse;
        let manifest_hook = build_manifest_hook(
            lifecycle.clone().into(),
            HookMode::Advisory,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            lifecycle.as_str(),
            manifest_hook,
            CompiledHook::AfterProviderResponse(Arc::clone(handler)),
        )?;
    }

    for reg in registrations.provider_request_error() {
        let event = LifecycleEvent::ProviderRequestError;
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            HookMode::Blocking,
            ManifestHookOptions {
                max_per_turn: None,
                max_retries: Some(reg.options.max_retries),
            },
            reg.priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::ProviderRequestError(Arc::clone(&reg.handler)),
        )?;
    }

    for (priority, handler) in registrations.provider_contributions() {
        let event = LifecycleEvent::ProviderContribution;
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::ProviderContribution(Arc::clone(handler)),
        )?;
    }

    for (priority, handler) in registrations.prompt_build() {
        let event = LifecycleEvent::PromptBuild;
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::PromptBuild(Arc::clone(handler)),
        )?;
    }

    for (priority, handler) in registrations.pre_compact() {
        let event = astrcode_extension_sdk::extension::CompactEvent::PreCompact;
        let manifest_hook = build_manifest_hook(
            event.into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::PreCompact(Arc::clone(handler)),
        )?;
    }

    for (priority, handler) in registrations.post_compact() {
        let event = astrcode_extension_sdk::extension::CompactEvent::PostCompact;
        let manifest_hook = build_manifest_hook(
            event.into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::PostCompact(Arc::clone(handler)),
        )?;
    }

    for reg in registrations.continue_after_stop() {
        let event = LifecycleEvent::ContinueAfterStop;
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            HookMode::Blocking,
            ManifestHookOptions {
                max_per_turn: Some(reg.options.max_per_turn),
                ..ManifestHookOptions::default()
            },
            reg.priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::ContinueAfterStop(Arc::clone(&reg.handler)),
        )?;
    }

    for reg in registrations.user_message_envelope() {
        let event = LifecycleEvent::UserMessageEnvelope;
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            HookMode::Blocking,
            ManifestHookOptions::default(),
            reg.priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::UserMessageEnvelope(Arc::clone(&reg.handler)),
        )?;
    }

    for (event, mode, priority, handler) in registrations.lifecycle() {
        let manifest_hook = build_manifest_hook(
            event.clone().into(),
            *mode,
            ManifestHookOptions::default(),
            *priority,
            None,
        )?;
        insert_compiled_hook(
            &mut hooks,
            out,
            event.as_str(),
            manifest_hook,
            CompiledHook::Lifecycle(Arc::clone(handler)),
        )?;
    }

    Ok(hooks)
}

fn build_manifest_hook(
    event: ManifestHookEvent,
    mode: HookMode,
    options: ManifestHookOptions,
    priority: i32,
    target: Option<&ToolHookTarget>,
) -> Result<ManifestHook, ErrorPayload> {
    if priority < 0 {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidHookRegistration,
            "hook priority must be non-negative",
        ));
    }
    let mut hook = ManifestHook::new(event, mode, options);
    hook.set_priority((priority != 0).then_some(priority));
    if let Some(ToolHookTarget::Names(names)) = target {
        if names.is_empty() || names.iter().any(String::is_empty) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidHookRegistration,
                "hook tools target entries must be non-empty tool names",
            ));
        }
        let target_vec = names.iter().cloned().collect();
        if !hook.set_tool_target(target_vec) {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidHookRegistration,
                format!("{} does not accept a tool target", hook.event_name()),
            ));
        }
    }
    Ok(hook)
}

fn insert_compiled_hook(
    hooks: &mut HashMap<String, CompiledHook>,
    out: &mut Vec<ManifestHook>,
    event_name: &str,
    manifest_hook: ManifestHook,
    compiled: CompiledHook,
) -> Result<(), ErrorPayload> {
    if hooks.contains_key(event_name) {
        return Err(ErrorPayload::new(
            WireErrorCode::DuplicateRegistration,
            format!("duplicate hook registration for S5R event: {event_name}"),
        ));
    }
    hooks.insert(event_name.to_owned(), compiled);
    out.push(manifest_hook);
    Ok(())
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        builder::{command, command_handler, manifest, tool, tool_handler},
        extension::{
            CommandDiscovery, CommandDiscoveryContext, CommandDiscoveryHandler,
            ExtensionCapability, PreToolUseContext, PreToolUseHandler, PreToolUseResult,
            ToolDiscovery, ToolDiscoveryContext, ToolDiscoveryHandler,
        },
        tool::{ToolPlan, ToolResult},
    };
    use serde_json::json;

    use super::*;

    struct SampleExt;

    #[async_trait::async_trait]
    impl PreToolUseHandler for SampleExt {
        async fn handle(
            &self,
            _ctx: PreToolUseContext,
        ) -> Result<PreToolUseResult, astrcode_extension_sdk::extension::ExtensionError> {
            Ok(PreToolUseResult::Allow)
        }
    }

    impl Extension for SampleExt {
        fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
            manifest("sample-ext")
                .version("1.0.0")
                .capability(ExtensionCapability::ToolIntercept)
                .build()
        }

        fn register(&self, registrar: &mut Registrar) {
            registrar.tool(
                tool("  review  ")
                    .description("Review")
                    .execution_mode(ExecutionMode::Sequential)
                    .timeout(Duration::from_millis(250))
                    .build(),
                tool_handler(
                    |_| async { Ok(ToolPlan::default()) },
                    |_| async { Ok(ToolResult::success("ok")) },
                ),
            );
            registrar.command(
                command("  inspect  ").description("Inspect").build(),
                command_handler(|_| async {
                    Ok(astrcode_extension_sdk::extension::ExtensionCommandResult::handled("ok"))
                }),
            );
            registrar.on_pre_tool_use_for(
                ToolHookTarget::names(["shell", "write"]),
                5,
                Arc::new(SampleExt),
            );
        }
    }

    #[test]
    fn compile_extension_canonicalizes_manifest_and_validates_hooks() {
        let compiled = compile_extension(&SampleExt).unwrap();
        assert_eq!(compiled.manifest.tools[0].name, "review");
        assert_eq!(compiled.manifest.tools[0].timeout_ms, Some(250));
        assert_eq!(compiled.manifest.commands[0].name, "inspect");
        assert_eq!(compiled.manifest.hooks[0].priority(), Some(5));
        assert!(matches!(
            &compiled.manifest.hooks[0],
            ManifestHook::PreToolUse(payload)
                if payload.tools == Some(vec!["shell".to_owned(), "write".to_owned()])
        ));
    }

    #[test]
    fn compile_extension_rejects_duplicate_hook_events_and_zero_timeout() {
        struct DupHookExt;
        impl Extension for DupHookExt {
            fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
                manifest("dup-hook")
                    .version("1.0.0")
                    .capability(ExtensionCapability::ToolIntercept)
                    .build()
            }

            fn register(&self, registrar: &mut Registrar) {
                registrar.on_pre_tool_use(0, Arc::new(SampleExt));
                registrar.on_pre_tool_use(1, Arc::new(SampleExt));
            }
        }
        assert_eq!(
            compile_extension(&DupHookExt).err().unwrap().code_enum(),
            Some(WireErrorCode::DuplicateRegistration)
        );

        struct ZeroTimeoutExt;
        impl Extension for ZeroTimeoutExt {
            fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
                manifest("zero-timeout").version("1.0.0").build()
            }

            fn register(&self, registrar: &mut Registrar) {
                registrar.tool(
                    tool("fast").timeout(Duration::ZERO).build(),
                    tool_handler(
                        |_| async { Ok(ToolPlan::default()) },
                        |_| async { Ok(ToolResult::success("ok")) },
                    ),
                );
            }
        }
        assert_eq!(
            compile_extension(&ZeroTimeoutExt)
                .err()
                .unwrap()
                .code_enum(),
            Some(WireErrorCode::InvalidInput)
        );
    }

    #[test]
    fn compile_extension_rejects_unsupported_s5r_registrations() {
        struct DiscoveryHandler;
        #[async_trait::async_trait]
        impl ToolDiscoveryHandler for DiscoveryHandler {
            async fn discover(
                &self,
                _ctx: ToolDiscoveryContext,
            ) -> Result<ToolDiscovery, astrcode_extension_sdk::extension::ExtensionError>
            {
                Ok(ToolDiscovery::default())
            }
        }
        #[async_trait::async_trait]
        impl CommandDiscoveryHandler for DiscoveryHandler {
            async fn discover(
                &self,
                _ctx: CommandDiscoveryContext,
            ) -> Result<CommandDiscovery, astrcode_extension_sdk::extension::ExtensionError>
            {
                Ok(CommandDiscovery::default())
            }
        }

        struct UnsupportedExt;
        impl Extension for UnsupportedExt {
            fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
                manifest("unsupported").version("1.0.0").build()
            }

            fn register(&self, registrar: &mut Registrar) {
                registrar.tool_discovery(Arc::new(DiscoveryHandler));
            }
        }
        assert_eq!(
            compile_extension(&UnsupportedExt)
                .err()
                .unwrap()
                .code_enum(),
            Some(WireErrorCode::Unsupported)
        );

        struct HostCmdExt;
        impl Extension for HostCmdExt {
            fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
                manifest("host-cmd")
                    .version("1.0.0")
                    .capability(ExtensionCapability::SessionCommand)
                    .build()
            }

            fn register(&self, registrar: &mut Registrar) {
                registrar.host_command(
                    command("compact")
                        .host_command(
                            astrcode_extension_sdk::extension::SessionCommandKind::CompactSession,
                        )
                        .build(),
                );
            }
        }
        assert_eq!(
            compile_extension(&HostCmdExt).err().unwrap().code_enum(),
            Some(WireErrorCode::InvalidHookRegistration)
        );
        let _ = json!({});
    }
}
