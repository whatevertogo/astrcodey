use astrcode_extension_sdk::tool::{FileOperation, HostResource, ResourceAccess, ToolPlan};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Strict payload sent through `handler.invoke` for a tool plan or execution call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolInvocationRequest {
    pub phase: ToolInvocationPhase,
    pub arguments: Value,
    pub scope: ToolInvocationScope,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolInvocationPhase {
    Plan,
    Execute,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolInvocationScope {
    pub session_id: String,
    pub working_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

/// Strict S5R representation of an extension tool plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolPlanDto {
    pub resources: Vec<ResourceAccessDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResourceAccessDto {
    File {
        operation: FileOperationDto,
        path: String,
        recursive: bool,
    },
    Host {
        resource: HostResourceDto,
    },
    Opaque,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileOperationDto {
    Read,
    Search,
    Write,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HostResourceDto {
    Process,
    ToolResultArtifact,
    Session,
    Model,
    Network,
    Event,
    ExtensionHttp,
    ExtensionService,
    Storage,
}

impl From<&ToolPlan> for ToolPlanDto {
    fn from(plan: &ToolPlan) -> Self {
        Self {
            resources: plan
                .resources()
                .iter()
                .map(ResourceAccessDto::from)
                .collect(),
        }
    }
}

impl From<&ResourceAccess> for ResourceAccessDto {
    fn from(access: &ResourceAccess) -> Self {
        match access {
            ResourceAccess::File {
                operation,
                path,
                recursive,
            } => Self::File {
                operation: (*operation).into(),
                path: path.clone(),
                recursive: *recursive,
            },
            ResourceAccess::Host(resource) => Self::Host {
                resource: (*resource).into(),
            },
            ResourceAccess::Opaque => Self::Opaque,
        }
    }
}

impl From<ToolPlanDto> for ToolPlan {
    fn from(plan: ToolPlanDto) -> Self {
        ToolPlan::new(plan.resources.into_iter().map(ResourceAccess::from))
    }
}

impl From<ResourceAccessDto> for ResourceAccess {
    fn from(access: ResourceAccessDto) -> Self {
        match access {
            ResourceAccessDto::File {
                operation,
                path,
                recursive,
            } => Self::File {
                operation: operation.into(),
                path,
                recursive,
            },
            ResourceAccessDto::Host { resource } => Self::Host(resource.into()),
            ResourceAccessDto::Opaque => Self::Opaque,
        }
    }
}

macro_rules! bijective_enum_from {
    ($left:ty, $right:ty, { $($variant:ident),+ $(,)? }) => {
        impl From<$left> for $right {
            fn from(value: $left) -> Self {
                match value {
                    $(<$left>::$variant => Self::$variant,)+
                }
            }
        }

        impl From<$right> for $left {
            fn from(value: $right) -> Self {
                match value {
                    $(<$right>::$variant => Self::$variant,)+
                }
            }
        }
    };
}

bijective_enum_from!(FileOperation, FileOperationDto, {
    Read,
    Search,
    Write,
    ReadWrite,
});

bijective_enum_from!(HostResource, HostResourceDto, {
    Process,
    ToolResultArtifact,
    Session,
    Model,
    Network,
    Event,
    ExtensionHttp,
    ExtensionService,
    Storage,
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_plan_wire_round_trip_preserves_resources_and_rejects_unknown_fields() {
        let plan = ToolPlan::new([
            ResourceAccess::host(HostResource::Process),
            ResourceAccess::search_file("/workspace/src", true),
            ResourceAccess::host(HostResource::Process),
            ResourceAccess::Opaque,
        ]);
        let value = serde_json::to_value(ToolPlanDto::from(&plan)).expect("serialize plan");
        let decoded: ToolPlanDto = serde_json::from_value(value).expect("decode plan");
        assert_eq!(ToolPlan::from(decoded), plan);

        assert!(
            serde_json::from_value::<ToolPlanDto>(serde_json::json!({
                "resources": [{
                    "kind": "file",
                    "operation": "read",
                    "path": "/workspace/src/lib.rs",
                    "recursive": false,
                    "unexpected": true
                }]
            }))
            .is_err()
        );

        assert!(
            serde_json::from_value::<ToolInvocationRequest>(serde_json::json!({
                "phase": "plan",
                "arguments": {},
                "scope": {
                    "session_id": "session-1",
                    "working_dir": "/workspace"
                },
                "on": "tool"
            }))
            .is_err()
        );
    }
}
