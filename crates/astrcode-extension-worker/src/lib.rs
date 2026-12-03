//! Worker-side S5R runtime. Authoring contracts remain owned by the SDK and contract crates.

pub(crate) use astrcode_extension_sdk::{
    WireErrorCode, builder, event, extension, host, llm, model_stream, session, tool, wire,
};
pub(crate) use astrcode_s5r_runtime::s5r;

mod worker;

pub use worker::Worker;

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    pub use super::worker::testing::*;
}

/// Authoring contracts available without a direct dependency on the SDK crate.
///
/// ```
/// use astrcode_extension_worker::{Worker, worker_prelude::*};
///
/// let mut worker = Worker::new("memory-consumer", "1");
/// let key = ServiceKey::new("memory.entries.list", 1).unwrap();
/// worker.dependency(key, DependencyKind::Required).unwrap();
/// ```
pub mod worker_prelude {
    pub use astrcode_extension_sdk::{
        WireErrorCode,
        config::{
            ModelSelection, apply_optional_string_field, apply_secret_field,
            apply_string_list_field, mutate_object_section, non_empty_trimmed,
            resolve_secret_value,
        },
        wire::session_inspect::{
            HostSessionInspectRequest, SessionHistorySnapshotOutput, SessionInspectListItem,
            SessionInspectListOutput, SessionInspectProviderMessagesOutput,
            SessionInspectReadModel, SessionInspectReadModelOutput, SessionInspectSnapshot,
            SessionInspectSnapshotOutput,
        },
    };
    pub use astrcode_s5r_runtime::{
        s5r::hooks::{
            ContinueAfterStopHookInput, PostCompactHookInput, PostToolUseHookInput,
            PreCompactHookInput, PromptBuildHookInput, ProviderContributionHookInput,
            ProviderHookInput, ToolUseHookInput,
        },
        wire::{
            HandlerEffect, HandlerResult, ProviderContributionData, ProviderContributionEffect,
        },
    };

    pub use crate::{
        builder::{command, worker_tool as tool},
        event::EventDeliveryReceipt,
        extension::{
            CommandAvailability, CommandCompletionItem, CommandCompletions, CommandExecution,
            CompactContributions, CompactRetainedContext, CompactTrigger, ContinueAfterStopResult,
            CustomEventDeclaration, CustomEventDelivery, CustomEventDisposition,
            CustomEventSubscription, DependencyKind, ExtensionCapability, ExtensionCommandResult,
            ExtensionConfigUpdate, ExtensionHttpDispatchRequest, ExtensionHttpMethod,
            ExtensionHttpRequest, ExtensionHttpResponse, ExtensionHttpRoute, HookMode, HookResult,
            LifecycleEvent, PostToolUseResult, PreCompactResult, PreToolUseResult,
            PromptContributions, ProviderResult, ServiceKey, SessionCommandKind, SlashCommand,
            ToolInputTransformResult, TransportFeature, WorkbenchView, WorkbenchViewSurface,
        },
        llm::LlmMessage,
        model_stream::{ModelStream, ModelStreamEvent},
        session::tool_selection_to_dto,
        tool::{HostResource, ResourceAccess, ToolPlan, ToolPresentation, ToolResult},
        wire::{
            ErrorPayload,
            session::{SessionMessageOriginDto, SessionPhaseDto, SessionToolSelectionDto},
        },
        // worker 模块的 pub 面(HostClient、Host* DTO、context、handler 构造器)即
        // worker 作者面,在此整体导出,避免两处手工清单漂移。
        worker::*,
    };
}
