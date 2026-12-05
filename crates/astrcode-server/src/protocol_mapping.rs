//! Internal domain and extension types mapped at the server protocol boundary.

use astrcode_core::types::SessionId;
use astrcode_extension_sdk::extension::{
    CommandAvailability, CommandExecution, CustomEventDeclaration, CustomEventSourceFilter,
    CustomEventSubscription, ExtensionCapability, ExtensionHttpMethod, Keybinding,
    SessionCommandKind, SlashCommand, StatusItem, TransportFeature, WorkbenchView,
    WorkbenchViewSurface,
};
use astrcode_protocol::{
    agent_session_link::{AgentSessionLinkDto, AgentSessionStatusDto, AgentSessionUpdateDto},
    http::{
        CustomEventDeclarationDto, CustomEventDeliveryDto, CustomEventSourceFilterDto,
        CustomEventSubscriptionDto, KeybindingDto, SlashCommandInfoDto, StatusItemDto,
        TransportFeatureDto, WorkbenchViewDto, WorkbenchViewSurfaceDto,
    },
    wire::{
        CommandAvailabilityDto, CommandExecutionDto, ExtensionCapabilityDto,
        ExtensionHttpMethodDto, SessionCommandKindDto,
    },
};
use astrcode_runtime::runtime_event_bus::AgentSessionProgressView;
use astrcode_session_projection::{AgentSessionLinkView, AgentSessionStatus};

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

fn agent_session_status_to_dto(status: AgentSessionStatus) -> AgentSessionStatusDto {
    match status {
        AgentSessionStatus::Running => AgentSessionStatusDto::Running,
        AgentSessionStatus::Completed => AgentSessionStatusDto::Completed,
        AgentSessionStatus::Failed => AgentSessionStatusDto::Failed,
    }
}

pub(crate) fn extension_capability_to_dto(
    capability: ExtensionCapability,
) -> ExtensionCapabilityDto {
    match capability {
        ExtensionCapability::SessionControl => ExtensionCapabilityDto::SessionControl,
        ExtensionCapability::SessionCommand => ExtensionCapabilityDto::SessionCommand,
        ExtensionCapability::SessionInspect => ExtensionCapabilityDto::SessionInspect,
        ExtensionCapability::PublicHttp => ExtensionCapabilityDto::PublicHttp,
        ExtensionCapability::AuthenticatedHttp => ExtensionCapabilityDto::AuthenticatedHttp,
        ExtensionCapability::PublicHttpDispatch => ExtensionCapabilityDto::PublicHttpDispatch,
        ExtensionCapability::Model => ExtensionCapabilityDto::Model,
        ExtensionCapability::SessionHistory => ExtensionCapabilityDto::SessionHistory,
        ExtensionCapability::EmitCustomEvents => ExtensionCapabilityDto::EmitCustomEvents,
        ExtensionCapability::ConsumeCustomEvents => ExtensionCapabilityDto::ConsumeCustomEvents,
        ExtensionCapability::WorkspaceRead => ExtensionCapabilityDto::WorkspaceRead,
        ExtensionCapability::WorkspaceWrite => ExtensionCapabilityDto::WorkspaceWrite,
        ExtensionCapability::WorkspaceSensitivePaths => {
            ExtensionCapabilityDto::WorkspaceSensitivePaths
        },
        ExtensionCapability::ToolResultRead => ExtensionCapabilityDto::ToolResultRead,
        ExtensionCapability::ProcessSpawn => ExtensionCapabilityDto::ProcessSpawn,
        ExtensionCapability::NetworkClient => ExtensionCapabilityDto::NetworkClient,
        ExtensionCapability::ProviderRequest => ExtensionCapabilityDto::ProviderRequest,
        ExtensionCapability::InputDelivery => ExtensionCapabilityDto::InputDelivery,
        ExtensionCapability::ToolIntercept => ExtensionCapabilityDto::ToolIntercept,
        ExtensionCapability::TurnContinuationControl => {
            ExtensionCapabilityDto::TurnContinuationControl
        },
        ExtensionCapability::LiveConversation => ExtensionCapabilityDto::LiveConversation,
    }
}

pub(crate) fn transport_feature_to_dto(feature: TransportFeature) -> TransportFeatureDto {
    match feature {
        TransportFeature::AuthenticatedHttp => TransportFeatureDto::AuthenticatedHttp,
    }
}

pub(crate) fn extension_http_method_to_dto(method: ExtensionHttpMethod) -> ExtensionHttpMethodDto {
    match method {
        ExtensionHttpMethod::Get => ExtensionHttpMethodDto::Get,
        ExtensionHttpMethod::Post => ExtensionHttpMethodDto::Post,
        ExtensionHttpMethod::Put => ExtensionHttpMethodDto::Put,
        ExtensionHttpMethod::Patch => ExtensionHttpMethodDto::Patch,
        ExtensionHttpMethod::Delete => ExtensionHttpMethodDto::Delete,
    }
}

pub(crate) fn keybinding_to_dto(binding: Keybinding) -> KeybindingDto {
    KeybindingDto {
        key: binding.key,
        command: binding.command,
        arguments: binding.arguments,
        description: binding.description,
    }
}

pub(crate) fn status_item_to_dto(item: StatusItem) -> StatusItemDto {
    StatusItemDto {
        id: item.id,
        text: item.text,
        priority: item.priority,
        tooltip: item.tooltip,
    }
}

pub(crate) fn workbench_view_to_dto(view: WorkbenchView) -> WorkbenchViewDto {
    WorkbenchViewDto {
        id: view.id,
        title: view.title,
        icon: view.icon,
        order: view.order,
        surface: match view.surface {
            WorkbenchViewSurface::Webview { entry } => WorkbenchViewSurfaceDto::Webview { entry },
            WorkbenchViewSurface::RenderSpec { path } => {
                WorkbenchViewSurfaceDto::RenderSpec { path }
            },
        },
    }
}

pub(crate) fn slash_command_to_dto(
    extension_id: &str,
    command: SlashCommand,
) -> SlashCommandInfoDto {
    let needs_argument = command.args_schema.is_some();
    SlashCommandInfoDto {
        name: command.name,
        extension_id: extension_id.to_owned(),
        description: command.description,
        args_schema: command.args_schema,
        needs_argument,
        requires_idle: command.requires_idle,
        argument_completions: command.argument_completions,
        priority: command.priority,
        availability: command_availability_to_dto(command.availability),
        execution: command_execution_to_dto(command.execution),
    }
}

fn command_availability_to_dto(availability: CommandAvailability) -> CommandAvailabilityDto {
    match availability {
        CommandAvailability::AllTransports => CommandAvailabilityDto::AllTransports,
        CommandAvailability::InteractiveOnly => CommandAvailabilityDto::InteractiveOnly,
    }
}

fn command_execution_to_dto(execution: CommandExecution) -> CommandExecutionDto {
    match execution {
        CommandExecution::Extension => CommandExecutionDto::Extension,
        CommandExecution::Host(command) => CommandExecutionDto::Host(match command {
            SessionCommandKind::CompactSession => SessionCommandKindDto::CompactSession,
            SessionCommandKind::SelectModel => SessionCommandKindDto::SelectModel,
        }),
    }
}

pub(crate) fn custom_event_declaration_to_dto(
    event: CustomEventDeclaration,
) -> CustomEventDeclarationDto {
    CustomEventDeclarationDto {
        event_type: event.event_type,
        schema_version: event.schema_version,
        delivery: match event.delivery {
            astrcode_extension_sdk::extension::CustomEventDelivery::SessionDurable => {
                CustomEventDeliveryDto::SessionDurable
            },
            astrcode_extension_sdk::extension::CustomEventDelivery::SessionLive => {
                CustomEventDeliveryDto::SessionLive
            },
            astrcode_extension_sdk::extension::CustomEventDelivery::GlobalLive => {
                CustomEventDeliveryDto::GlobalLive
            },
        },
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

#[cfg(test)]
mod tests {
    use astrcode_core::types::{SessionId, ToolCallId};

    use super::*;

    #[test]
    fn agent_session_mapping_preserves_snapshot_fields() {
        let link = AgentSessionLinkView {
            child_session_id: SessionId::from("child-1"),
            tool_call_id: Some(ToolCallId::from("tool-1")),
            agent_name: "reviewer".into(),
            task: "review changes".into(),
            status: AgentSessionStatus::Completed,
            final_session_id: Some(SessionId::from("child-final")),
            summary: Some("done".into()),
            error: None,
        };

        let dto = agent_session_link_to_dto(&link);

        assert_eq!(dto.child_session_id, "child-1");
        assert_eq!(dto.tool_call_id.as_deref(), Some("tool-1"));
        assert_eq!(dto.status, AgentSessionStatusDto::Completed);
        assert_eq!(dto.final_session_id.as_deref(), Some("child-final"));
        assert_eq!(dto.summary.as_deref(), Some("done"));
    }

    #[test]
    fn command_mapping_preserves_full_fidelity() {
        let command = SlashCommand {
            name: "review".into(),
            description: "Review the current changes".into(),
            args_schema: Some(serde_json::json!({ "type": "string" })),
            requires_idle: true,
            argument_completions: true,
            priority: 7,
            availability: CommandAvailability::AllTransports,
            execution: CommandExecution::Extension,
        };

        let dto = slash_command_to_dto("review-extension", command.clone());
        assert_eq!(dto.name, command.name);
        assert_eq!(dto.extension_id, "review-extension");
        assert_eq!(dto.description, command.description);
        assert_eq!(dto.args_schema, command.args_schema);
        assert!(dto.needs_argument);
        assert_eq!(dto.requires_idle, command.requires_idle);
        assert_eq!(dto.argument_completions, command.argument_completions);
        assert_eq!(dto.priority, command.priority);
        assert_eq!(dto.availability, CommandAvailabilityDto::AllTransports);
        assert_eq!(dto.execution, CommandExecutionDto::Extension);
    }
}
