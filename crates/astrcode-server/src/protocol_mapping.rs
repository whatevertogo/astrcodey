//! Internal domain and extension types mapped at the server protocol boundary.

use astrcode_core::types::SessionId;
use astrcode_extension_sdk::extension::{
    CommandAvailability, CustomEventDeclaration, CustomEventDelivery, CustomEventSourceFilter,
    CustomEventSubscription, DependencyKind, ExtensionCapability, ExtensionHttpAccess,
    ExtensionHttpMethod, ExtensionHttpRoute, Keybinding, SlashCommand, TransportFeature,
    WorkbenchPlacement, WorkbenchView, WorkbenchViewSurface,
};
use astrcode_extensions::runner::{
    ExtensionDeclarationSnapshot, ExtensionDiagnostics, ExtensionStageDiagnostics,
    ExtensionStageStatus, ServiceBlockReason,
};
use astrcode_protocol::{
    agent_session_link::{AgentSessionLinkDto, AgentSessionStatusDto, AgentSessionUpdateDto},
    http::{
        CustomEventDeclarationDto, CustomEventDeliveryDto, CustomEventSourceFilterDto,
        CustomEventSubscriptionDto, ExtensionDeclarationDto, ExtensionDependencyKindDto,
        ExtensionDiagnosticsDto, ExtensionHttpRouteDto, ExtensionServiceBlockDto,
        ExtensionServiceDependencyDto, ExtensionStageDiagnosticsDto, KeybindingDto,
        SlashCommandInfoDto, TransportFeatureDto, WorkbenchPlacementDto, WorkbenchViewDto,
        WorkbenchViewSurfaceDto,
    },
    wire::{
        CommandAvailabilityDto, ExtensionCapabilityDto, ExtensionHttpMethodDto,
        ExtensionStageStatusDto,
    },
};
use astrcode_runtime::{
    runtime_event_bus::AgentSessionProgressView, session_command_contract::SessionCommandEntry,
};
use astrcode_session_projection::{AgentSessionLinkView, AgentSessionStatus};

macro_rules! map_enum {
    ($fn_vis:vis fn $name:ident($src:ty) -> $dst:ty { $($variant:ident),+ $(,)? }) => {
        $fn_vis fn $name(value: $src) -> $dst {
            match value {
                $(<$src>::$variant => <$dst>::$variant,)+
            }
        }
    };
}

pub(crate) fn agent_session_progress_to_dto(
    child_session_id: &SessionId,
    progress: AgentSessionProgressView,
) -> AgentSessionUpdateDto {
    AgentSessionUpdateDto::Progress {
        child_session_id: child_session_id.to_string(),
        phase: progress.phase.into(),
        current_tool: progress.current_tool,
    }
}

pub(crate) fn agent_session_link_to_dto(link: &AgentSessionLinkView) -> AgentSessionLinkDto {
    AgentSessionLinkDto {
        child_session_id: link.child_session_id.to_string(),
        tool_call_id: link.tool_call_id.as_ref().map(ToString::to_string),
        agent_name: link.agent_name.clone(),
        task: link.task.clone(),
        status: agent_session_status_to_dto(link.status),
        final_session_id: link.final_session_id.as_ref().map(ToString::to_string),
        summary: link.summary.clone(),
        error: link.error.clone(),
    }
}

map_enum!(fn agent_session_status_to_dto(AgentSessionStatus) -> AgentSessionStatusDto {
    Running, Completed, Failed
});

map_enum!(fn extension_capability_to_dto(ExtensionCapability) -> ExtensionCapabilityDto {
    SessionControl, SessionInspect, PublicHttp, AuthenticatedHttp, PublicHttpDispatch,
    Model, SessionHistory, EmitCustomEvents, ConsumeCustomEvents, WorkspaceRead,
    WorkspaceWrite, WorkspaceSensitivePaths, ToolResultRead, ProcessSpawn, NetworkClient,
    ProviderRequest, InputDelivery, ToolIntercept, TurnContinuationControl, LiveConversation
});

map_enum!(fn transport_feature_to_dto(TransportFeature) -> TransportFeatureDto {
    AuthenticatedHttp
});

map_enum!(fn extension_http_method_to_dto(ExtensionHttpMethod) -> ExtensionHttpMethodDto {
    Get, Post, Put, Patch, Delete
});

map_enum!(fn command_availability_to_dto(CommandAvailability) -> CommandAvailabilityDto {
    AllTransports, InteractiveOnly
});

map_enum!(fn dependency_kind_to_dto(DependencyKind) -> ExtensionDependencyKindDto {
    Required, Optional
});

map_enum!(fn extension_stage_status_to_dto(ExtensionStageStatus) -> ExtensionStageStatusDto {
    Unknown, Running, Succeeded, Failed, Skipped
});

map_enum!(fn workbench_placement_to_dto(WorkbenchPlacement) -> WorkbenchPlacementDto {
    PrimaryNav, Extension, DockTab
});

map_enum!(fn custom_event_delivery_to_dto(CustomEventDelivery) -> CustomEventDeliveryDto {
    SessionDurable, SessionLive, GlobalLive
});

pub(crate) fn keybinding_to_dto(binding: Keybinding) -> KeybindingDto {
    KeybindingDto {
        key: binding.key,
        command: binding.command,
        arguments: binding.arguments,
        description: binding.description,
    }
}

pub(crate) fn workbench_view_to_dto(view: WorkbenchView) -> WorkbenchViewDto {
    WorkbenchViewDto {
        id: view.id,
        title: view.title,
        icon: view.icon,
        order: view.order,
        placement: workbench_placement_to_dto(view.placement),
        surface: match view.surface {
            WorkbenchViewSurface::Webview { entry } => WorkbenchViewSurfaceDto::Webview { entry },
            WorkbenchViewSurface::RenderSpec { path } => {
                WorkbenchViewSurfaceDto::RenderSpec { path }
            },
        },
    }
}

#[expect(clippy::too_many_arguments)]
fn build_slash_command_dto(
    name: String,
    extension_id: String,
    description: String,
    args_schema: Option<serde_json::Value>,
    requires_idle: bool,
    argument_completions: bool,
    priority: i32,
    availability: CommandAvailability,
) -> SlashCommandInfoDto {
    let needs_argument = args_schema.is_some();
    SlashCommandInfoDto {
        name,
        extension_id,
        description,
        args_schema,
        needs_argument,
        requires_idle,
        argument_completions,
        priority,
        availability: command_availability_to_dto(availability),
    }
}

pub(crate) fn slash_command_to_dto(
    extension_id: &str,
    command: SlashCommand,
) -> SlashCommandInfoDto {
    build_slash_command_dto(
        command.name,
        extension_id.to_owned(),
        command.description,
        command.args_schema,
        command.requires_idle,
        command.argument_completions,
        command.priority,
        command.availability,
    )
}

pub(crate) fn session_command_entry_to_dto(entry: SessionCommandEntry) -> SlashCommandInfoDto {
    build_slash_command_dto(
        entry.name,
        entry.source.as_str().to_owned(),
        entry.description,
        entry.args_schema,
        entry.requires_idle,
        entry.argument_completions,
        entry.priority,
        entry.availability,
    )
}

pub(crate) fn extension_declaration_to_dto(
    declaration: ExtensionDeclarationSnapshot,
) -> ExtensionDeclarationDto {
    let id = declaration.id.clone();
    ExtensionDeclarationDto {
        services: declaration
            .services
            .iter()
            .map(ToString::to_string)
            .collect(),
        dependencies: declaration
            .dependencies
            .iter()
            .map(|d| ExtensionServiceDependencyDto {
                service: d.service.to_string(),
                kind: dependency_kind_to_dto(d.kind),
            })
            .collect(),
        service_permissions: declaration
            .service_permissions
            .iter()
            .map(ToString::to_string)
            .collect(),
        blocked_reasons: declaration
            .blocked_reasons
            .into_iter()
            .map(service_block_to_dto)
            .collect(),
        id: declaration.id,
        capabilities: declaration
            .capabilities
            .into_iter()
            .map(extension_capability_to_dto)
            .collect(),
        required_transport_features: declaration
            .required_transport_features
            .into_iter()
            .map(transport_feature_to_dto)
            .collect(),
        tools: declaration.tools.into_iter().map(Into::into).collect(),
        dynamic_tools: declaration.dynamic_tools,
        commands: declaration
            .commands
            .into_iter()
            .map(|command| slash_command_to_dto(&id, command))
            .collect(),
        dynamic_commands: declaration.dynamic_commands,
        keybindings: declaration
            .keybindings
            .into_iter()
            .map(keybinding_to_dto)
            .collect(),
        custom_events: declaration
            .custom_events
            .into_iter()
            .map(custom_event_declaration_to_dto)
            .collect(),
        custom_event_subscriptions: declaration
            .custom_event_subscriptions
            .into_iter()
            .map(custom_event_subscription_to_dto)
            .collect(),
        http_routes: declaration
            .http_routes
            .into_iter()
            .map(extension_http_route_to_dto)
            .collect(),
        workbench_views: declaration
            .workbench_views
            .into_iter()
            .map(workbench_view_to_dto)
            .collect(),
    }
}

pub(crate) fn extension_diagnostics_to_dto(
    diagnostics: ExtensionDiagnostics,
) -> ExtensionDiagnosticsDto {
    ExtensionDiagnosticsDto {
        load: extension_stage_diagnostics_to_dto(diagnostics.load),
        register: extension_stage_diagnostics_to_dto(diagnostics.register),
        start: extension_stage_diagnostics_to_dto(diagnostics.start),
        hook_calls: diagnostics.hook_calls,
        hook_timeouts: diagnostics.hook_timeouts,
        last_hook: diagnostics.last_hook,
        last_duration_ms: diagnostics.last_duration_ms,
        last_error: diagnostics.last_error,
    }
}

fn extension_http_route_to_dto(route: ExtensionHttpRoute) -> ExtensionHttpRouteDto {
    ExtensionHttpRouteDto {
        method: extension_http_method_to_dto(route.method),
        path: route.path,
        authenticated: route.access == ExtensionHttpAccess::Authenticated,
        description: route.description,
        max_body_bytes: route.max_body_bytes,
    }
}

fn extension_stage_diagnostics_to_dto(
    diagnostics: ExtensionStageDiagnostics,
) -> ExtensionStageDiagnosticsDto {
    ExtensionStageDiagnosticsDto {
        status: extension_stage_status_to_dto(diagnostics.status),
        duration_ms: diagnostics.duration_ms,
        error: diagnostics.error,
    }
}

fn service_block_to_dto(reason: ServiceBlockReason) -> ExtensionServiceBlockDto {
    match reason {
        ServiceBlockReason::MissingService { service } => {
            ExtensionServiceBlockDto::MissingService {
                service: service.to_string(),
            }
        },
        ServiceBlockReason::ProviderConflict { service, providers } => {
            ExtensionServiceBlockDto::ProviderConflict {
                service: service.to_string(),
                providers,
            }
        },
        ServiceBlockReason::DependencyCycle { members } => {
            ExtensionServiceBlockDto::DependencyCycle { members }
        },
        ServiceBlockReason::DependencyBlocked { provider } => {
            ExtensionServiceBlockDto::DependencyBlocked { provider }
        },
    }
}

fn custom_event_declaration_to_dto(event: CustomEventDeclaration) -> CustomEventDeclarationDto {
    CustomEventDeclarationDto {
        event_type: event.event_type,
        schema_version: event.schema_version,
        delivery: custom_event_delivery_to_dto(event.delivery),
        max_payload_bytes: event.max_payload_bytes,
    }
}

pub(crate) fn custom_event_subscription_to_dto(
    subscription: CustomEventSubscription,
) -> CustomEventSubscriptionDto {
    CustomEventSubscriptionDto {
        id: subscription.id,
        event_type: subscription.event_type,
        source: match subscription.source {
            CustomEventSourceFilter::Any => CustomEventSourceFilterDto::Any,
            CustomEventSourceFilter::Extension { extension_id } => {
                CustomEventSourceFilterDto::Extension { extension_id }
            },
        },
    }
}
