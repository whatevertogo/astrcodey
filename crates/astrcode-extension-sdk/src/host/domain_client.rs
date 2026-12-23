use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{ExtensionHost, HostError, llm_mapping::llm_chat_request};
use crate::{
    extension::{ExtensionHttpDispatchRequest, ExtensionHttpResponse},
    host::{
        Acknowledgement, EmptyRequest, HostConfigureSessionModelOutput,
        HostConfigureSessionModelRequest, HostConfigureSessionToolsOutput,
        HostConfigureSessionToolsRequest, HostListModelsOutput, HostLlmChatOutput,
        HostLlmChatRequest, HostNetworkRequest, HostNetworkResponse, HostOperation,
        HostProcessHandleOutput, HostProcessInputRequest, HostProcessListOutput, HostProcessOutput,
        HostProcessReadOutput, HostProcessReadRequest, HostProcessRequest, HostProcessStartRequest,
        HostProcessStatusOutput, HostProcessTargetRequest, HostSandboxSetPolicyRequest,
        HostSandboxStatusOutput, HostSandboxUpdateGlobalConfigRequest, HostSessionCancelOutput,
        HostSessionDeliveryOutput, HostSessionExecutionView, HostSessionInputRequest,
        HostSessionProviderMessagesOutput, HostSessionStateReadOutput, HostSessionStateReadRequest,
        HostSessionStateWriteRequest, HostSessionSummariesOutput, HostSessionTokenUsageOutput,
        HostSessionTranscript, HostStorageDeleteRequest, HostStorageGetRequest,
        HostStorageListRequest, HostStorageSetRequest, HostToolResultReadOutput,
        HostToolResultReadRequest, HostWorkspaceApplyPatchOutput, HostWorkspaceApplyPatchRequest,
        HostWorkspaceEditOutput, HostWorkspaceEditRequest, HostWorkspaceGlobOutput,
        HostWorkspaceGlobRequest, HostWorkspaceGrepOutput, HostWorkspaceGrepRequest,
        HostWorkspaceListOutput, HostWorkspaceListRequest, HostWorkspaceReadOutput,
        HostWorkspaceReadRequest, HostWorkspaceWriteOutput, HostWorkspaceWriteRequest,
    },
    llm::LlmMessage,
    model_stream::ModelStream,
    wire::{
        HostOp, WireErrorCode, operations,
        session::{
            HostCreateRootSessionRequest, HostCreateSessionOutput, HostCreateSessionRequest,
            HostForkRootSessionRequest, HostRecycleSessionRequest, HostRootSubmitTurnRequest,
            HostSessionEventsPageOutput, HostSessionEventsPageRequest, HostSessionReactivateOutput,
            HostSessionStateOutput, HostSessionTargetRequest, HostSubmitTurnOutput,
            HostSubmitTurnRequest,
        },
        session_inspect::{
            HostSessionInspectRequest, SessionHistorySnapshotOutput, SessionInspectListOutput,
            SessionInspectProviderMessagesOutput, SessionInspectReadModelOutput,
            SessionInspectSnapshotOutput,
        },
    },
};

macro_rules! domain_client {
    ($name:ident) => {
        #[derive(Clone)]
        pub struct $name {
            transport: ExtensionHost,
        }

        impl $name {
            pub(super) const fn new(transport: ExtensionHost) -> Self {
                Self { transport }
            }
        }
    };
}

domain_client!(ModelClient);
domain_client!(SessionControlClient);
domain_client!(SessionHistoryClient);
domain_client!(SessionStateClient);
domain_client!(StorageClient);
domain_client!(SessionInspectClient);
domain_client!(ToolResultClient);
domain_client!(WorkspaceClient);
domain_client!(ProcessClient);
domain_client!(NetworkClient);
domain_client!(ExtensionHttpClient);
domain_client!(ServiceClient);
domain_client!(SandboxClient);
macro_rules! host_op_method {
    ($(#[$meta:meta])* $fn_name:ident() -> $res:ty, $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self) -> Result<$res, HostError> {
            invoke::<$op>(&self.transport, EmptyRequest::default()).await
        }
    };
    ($(#[$meta:meta])* $fn_name:ident($req:ty) -> (), $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self, request: $req) -> Result<(), HostError> {
            invoke_ack::<$op>(&self.transport, request).await
        }
    };
    ($(#[$meta:meta])* $fn_name:ident($req:ty) -> $res:ty, $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self, request: $req) -> Result<$res, HostError> {
            invoke::<$op>(&self.transport, request).await
        }
    };
}

macro_rules! host_op_methods {
    (
        $client:ident {
            $(
                $(#[$meta:meta])*
                $fn_name:ident($($req:ty)?) -> $res:tt => $op:path
            ),* $(,)?
        }
    ) => {
        impl $client {
            $(
                host_op_method!($(#[$meta])* $fn_name($($req)?) -> $res, $op);
            )*
        }
    };
}

impl ServiceClient {
    pub async fn invoke(
        &self,
        service: &crate::extension::ServiceKey,
        input: Value,
    ) -> Result<Value, HostError> {
        invoke::<operations::ServiceInvoke>(
            &self.transport,
            crate::wire::service::ServiceInvokeRequest {
                service: service.to_string(),
                input,
            },
        )
        .await
    }
}

host_op_methods!(ModelClient {
    list_models() -> HostListModelsOutput => operations::LlmListModels,
    chat_request(HostLlmChatRequest) -> HostLlmChatOutput => operations::LlmChat,
});

impl ModelClient {
    pub fn available(&self) -> Result<bool, HostError> {
        self.transport.operation_available(HostOperation::LlmChat)
    }

    pub async fn chat(&self, messages: Vec<LlmMessage>) -> Result<HostLlmChatOutput, HostError> {
        self.chat_request(llm_chat_request(messages)).await
    }

    /// Starts a model stream and exposes each event as it arrives.
    pub async fn chat_events(&self, messages: Vec<LlmMessage>) -> Result<ModelStream, HostError> {
        self.chat_events_request(llm_chat_request(messages)).await
    }

    pub async fn chat_events_request(
        &self,
        request: HostLlmChatRequest,
    ) -> Result<ModelStream, HostError> {
        invoke_stream::<operations::LlmChat>(&self.transport, &request).await
    }

    /// Runs the model stream and returns its completed response.
    pub async fn chat_collected(
        &self,
        messages: Vec<LlmMessage>,
    ) -> Result<HostLlmChatOutput, HostError> {
        self.chat_collected_request(llm_chat_request(messages))
            .await
    }

    pub async fn chat_collected_request(
        &self,
        request: HostLlmChatRequest,
    ) -> Result<HostLlmChatOutput, HostError> {
        collect_stream::<operations::LlmChat>(&self.transport, &request).await
    }
}

host_op_methods!(SessionControlClient {
    list_models() -> HostListModelsOutput => operations::LlmListModels,
    configure_root_model(HostConfigureSessionModelRequest) -> HostConfigureSessionModelOutput => operations::SessionRootConfigureModel,
    create_root(HostCreateRootSessionRequest) -> HostCreateSessionOutput => operations::SessionRootCreate,
    submit_root_turn(HostRootSubmitTurnRequest) -> HostSubmitTurnOutput => operations::SessionRootSubmitTurn,
    root_state(HostSessionTargetRequest) -> HostSessionStateOutput => operations::SessionRootState,
    dispose_root(HostSessionTargetRequest) -> () => operations::SessionRootDispose,
    /// Forks a session into a new top-level session owned by the calling
    /// extension; see `astrcode.session.root.fork` for the authorization rule.
    fork_root(HostForkRootSessionRequest) -> HostCreateSessionOutput => operations::SessionRootFork,
    inject_or_start(HostSessionInputRequest) -> HostSessionDeliveryOutput => operations::SessionControlInjectOrStart,
    /// Queues input behind the active turn (started automatically when it finishes),
    /// or starts a turn immediately when the session is idle.
    queue_or_start(HostSessionInputRequest) -> HostSessionDeliveryOutput => operations::SessionControlQueueOrStart,
    /// Appends input to the active turn only; fails with `no_active_turn` when the
    /// session is idle instead of starting or queueing a new turn.
    defer_context(HostSessionInputRequest) -> HostSessionDeliveryOutput => operations::SessionControlDeferContext,
    interrupt_and_submit(HostSessionInputRequest) -> HostSessionDeliveryOutput => operations::SessionControlInterruptAndSubmit,
    cancel_turn(HostSessionTargetRequest) -> HostSessionCancelOutput => operations::SessionControlCancelTurn,
    execution_view(HostSessionTargetRequest) -> HostSessionExecutionView => operations::SessionControlExecutionView,
    state(HostSessionTargetRequest) -> HostSessionStateOutput => operations::SessionControlState,
    reactivate(HostSessionTargetRequest) -> HostSessionReactivateOutput => operations::SessionControlReactivate,
    create_child(HostCreateSessionRequest) -> HostCreateSessionOutput => operations::SessionControlCreate,
    submit_turn(HostSubmitTurnRequest) -> HostSubmitTurnOutput => operations::SessionControlSubmitTurn,
    configure_tools(HostConfigureSessionToolsRequest) -> HostConfigureSessionToolsOutput => operations::SessionControlConfigureTools,
    configure_model(HostConfigureSessionModelRequest) -> HostConfigureSessionModelOutput => operations::SessionControlConfigureModel,
    recycle(HostRecycleSessionRequest) -> () => operations::SessionControlDispose,
});

host_op_methods!(SessionHistoryClient {
    list_summaries() -> HostSessionSummariesOutput => operations::SessionHistoryList,
    transcript(HostSessionTargetRequest) -> HostSessionTranscript => operations::SessionHistoryTranscript,
    provider_messages(HostSessionTargetRequest) -> HostSessionProviderMessagesOutput => operations::SessionHistoryProviderMessages,
    token_usage(HostSessionTargetRequest) -> HostSessionTokenUsageOutput => operations::SessionHistoryTokenUsage,
    events_page(HostSessionEventsPageRequest) -> HostSessionEventsPageOutput => operations::SessionReadEvents,
    snapshot(HostSessionTargetRequest) -> SessionHistorySnapshotOutput => operations::SessionHistorySnapshot,
});

host_op_methods!(SessionStateClient {
    read(HostSessionStateReadRequest) -> HostSessionStateReadOutput => operations::SessionStateRead,
    write(HostSessionStateWriteRequest) -> () => operations::SessionStateWrite,
});

impl StorageClient {
    pub async fn get(&self, key: impl Into<String>) -> Result<Option<Value>, HostError> {
        invoke::<operations::StorageGet>(&self.transport, HostStorageGetRequest { key: key.into() })
            .await
            .map(|output| output.value)
    }

    pub async fn set(&self, key: impl Into<String>, value: Value) -> Result<(), HostError> {
        invoke_ack::<operations::StorageSet>(
            &self.transport,
            HostStorageSetRequest {
                key: key.into(),
                value,
            },
        )
        .await
    }

    pub async fn delete(&self, key: impl Into<String>) -> Result<bool, HostError> {
        invoke::<operations::StorageDelete>(
            &self.transport,
            HostStorageDeleteRequest { key: key.into() },
        )
        .await
        .map(|output| output.deleted)
    }

    pub async fn list(&self, prefix: Option<String>) -> Result<Vec<String>, HostError> {
        invoke::<operations::StorageList>(&self.transport, HostStorageListRequest { prefix })
            .await
            .map(|output| output.keys)
    }
}

host_op_methods!(SessionInspectClient {
    list() -> SessionInspectListOutput => operations::SessionInspectList,
});

impl SessionInspectClient {
    pub async fn snapshot(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectSnapshotOutput, HostError> {
        self.inspect::<operations::SessionInspectSnapshot>(session_id)
            .await
    }

    pub async fn read_model(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectReadModelOutput, HostError> {
        self.inspect::<operations::SessionInspectReadModel>(session_id)
            .await
    }

    pub async fn provider_messages(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectProviderMessagesOutput, HostError> {
        self.inspect::<operations::SessionInspectProviderMessages>(session_id)
            .await
    }

    async fn inspect<Op>(&self, session_id: &str) -> Result<Op::Response, HostError>
    where
        Op: HostOp<Request = HostSessionInspectRequest>,
    {
        invoke::<Op>(
            &self.transport,
            HostSessionInspectRequest {
                session_id: session_id.into(),
            },
        )
        .await
    }
}

host_op_methods!(ToolResultClient {
    read(HostToolResultReadRequest) -> HostToolResultReadOutput => operations::ToolResultRead,
});

host_op_methods!(WorkspaceClient {
    apply_patch(HostWorkspaceApplyPatchRequest) -> HostWorkspaceApplyPatchOutput => operations::WorkspaceApplyPatch,
    read(HostWorkspaceReadRequest) -> HostWorkspaceReadOutput => operations::WorkspaceRead,
    write(HostWorkspaceWriteRequest) -> HostWorkspaceWriteOutput => operations::WorkspaceWrite,
    edit(HostWorkspaceEditRequest) -> HostWorkspaceEditOutput => operations::WorkspaceEdit,
    list(HostWorkspaceListRequest) -> HostWorkspaceListOutput => operations::WorkspaceList,
    grep(HostWorkspaceGrepRequest) -> HostWorkspaceGrepOutput => operations::WorkspaceGrep,
    glob(HostWorkspaceGlobRequest) -> HostWorkspaceGlobOutput => operations::WorkspaceGlob,
});

host_op_methods!(ProcessClient {
    spawn(HostProcessRequest) -> HostProcessOutput => operations::ProcessSpawn,
    start(HostProcessStartRequest) -> HostProcessHandleOutput => operations::ProcessStart,
    read(HostProcessReadRequest) -> HostProcessReadOutput => operations::ProcessRead,
    status(HostProcessTargetRequest) -> HostProcessStatusOutput => operations::ProcessStatus,
    promote(HostProcessTargetRequest) -> () => operations::ProcessPromote,
    kill(HostProcessTargetRequest) -> () => operations::ProcessKill,
    list() -> HostProcessListOutput => operations::ProcessList,
});

impl ProcessClient {
    pub async fn write(
        &self,
        id: impl Into<String>,
        input: impl Into<String>,
    ) -> Result<(), HostError> {
        invoke_ack::<operations::ProcessInput>(
            &self.transport,
            HostProcessInputRequest::write(id, input),
        )
        .await
    }

    pub async fn close_stdin(&self, id: impl Into<String>) -> Result<(), HostError> {
        invoke_ack::<operations::ProcessInput>(&self.transport, HostProcessInputRequest::close(id))
            .await
    }
}

host_op_methods!(NetworkClient {
    send(HostNetworkRequest) -> HostNetworkResponse => operations::NetworkClient,
});

host_op_methods!(ExtensionHttpClient {
    dispatch_public(ExtensionHttpDispatchRequest) -> ExtensionHttpResponse => operations::ExtensionHttpPublic,
});

host_op_methods!(SandboxClient {
    status() -> HostSandboxStatusOutput => operations::SandboxStatus,
    set_policy(HostSandboxSetPolicyRequest) -> HostSandboxStatusOutput => operations::SandboxSetPolicy,
    update_config(HostSandboxUpdateGlobalConfigRequest) -> HostSandboxStatusOutput => operations::SandboxUpdateConfig,
});

pub(super) async fn invoke_sandbox_status(
    transport: &ExtensionHost,
) -> Result<HostSandboxStatusOutput, HostError> {
    invoke::<operations::SandboxStatus>(transport, EmptyRequest::default()).await
}

pub(super) async fn invoke_list_models(
    transport: &ExtensionHost,
) -> Result<HostListModelsOutput, HostError> {
    invoke::<operations::LlmListModels>(transport, EmptyRequest::default()).await
}

async fn invoke<Op: HostOp>(
    transport: &ExtensionHost,
    input: Op::Request,
) -> Result<Op::Response, HostError> {
    let operation = Op::OPERATION;
    if transport.supports_typed() {
        let output = transport.invoke_typed(operation, Box::new(input)).await?;
        return output
            .downcast::<Op::Response>()
            .map(|response| *response)
            .map_err(|_| {
                HostError::new(
                    WireErrorCode::InvalidResponse,
                    format!(
                        "invalid {} typed response: unexpected concrete type",
                        operation.wire_name()
                    ),
                )
            });
    }
    let input = serialize_request(operation, &input)?;
    let output = transport.invoke_raw(operation, input).await?;
    deserialize_response(operation, output)
}

async fn collect_stream<Op: HostOp>(
    transport: &ExtensionHost,
    input: &Op::Request,
) -> Result<HostLlmChatOutput, HostError> {
    let stream = invoke_stream::<Op>(transport, input).await?;
    super::llm_mapping::collect_model_stream(stream)
        .await
        .map_err(HostError::from)
}

async fn invoke_stream<Op: HostOp>(
    transport: &ExtensionHost,
    input: &Op::Request,
) -> Result<ModelStream, HostError> {
    let operation = Op::OPERATION;
    let input = serialize_request(operation, input)?;
    transport.invoke_stream(operation, input).await
}

async fn invoke_ack<Op>(transport: &ExtensionHost, input: Op::Request) -> Result<(), HostError>
where
    Op: HostOp<Response = Acknowledgement>,
{
    let operation = Op::OPERATION;
    if invoke::<Op>(transport, input).await?.ok {
        return Ok(());
    }
    Err(HostError::new(
        WireErrorCode::InvalidResponse,
        format!(
            "invalid {} response: expected an `ok: true` acknowledgement",
            operation.wire_name()
        ),
    ))
}

fn serialize_request<I: Serialize + ?Sized>(
    operation: HostOperation,
    input: &I,
) -> Result<Value, HostError> {
    serde_json::to_value(input).map_err(|error| {
        HostError::new(
            WireErrorCode::SerializationFailed,
            format!(
                "failed to serialize {} request: {error}",
                operation.wire_name()
            ),
        )
    })
}

fn deserialize_response<O: DeserializeOwned>(
    operation: HostOperation,
    output: Value,
) -> Result<O, HostError> {
    serde_json::from_value(output).map_err(|error| {
        HostError::new(
            WireErrorCode::InvalidResponse,
            format!("invalid {} response: {error}", operation.wire_name()),
        )
    })
}
