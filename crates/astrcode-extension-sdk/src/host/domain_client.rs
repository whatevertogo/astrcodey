use std::any::Any;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::llm_mapping::llm_chat_request;
use crate::{
    extension::{ExtensionHttpDispatchRequest, ExtensionHttpResponse},
    host::{
        Acknowledgement, EmptyRequest, HostConfigureSessionModelOutput,
        HostConfigureSessionModelRequest, HostConfigureSessionToolsOutput,
        HostConfigureSessionToolsRequest, HostEventEmitOutput, HostListModelsOutput,
        HostLlmChatOutput, HostLlmChatRequest, HostNetworkRequest, HostNetworkResponse,
        HostOperation, HostProcessHandleOutput, HostProcessInputRequest, HostProcessListOutput,
        HostProcessOutput, HostProcessReadOutput, HostProcessReadRequest, HostProcessRequest,
        HostProcessStartRequest, HostProcessStatusOutput, HostProcessTargetRequest,
        HostSessionCancelOutput, HostSessionDeliveryOutput, HostSessionExecutionView,
        HostSessionInputRequest, HostSessionProviderMessagesOutput, HostSessionStateReadOutput,
        HostSessionStateReadRequest, HostSessionStateWriteRequest, HostSessionSummariesOutput,
        HostSessionTokenUsageOutput, HostSessionTranscript, HostStorageDeleteRequest,
        HostStorageGetRequest, HostStorageListRequest, HostStorageSetRequest,
        HostToolResultReadOutput, HostToolResultReadRequest, HostWorkspaceApplyPatchOutput,
        HostWorkspaceApplyPatchRequest, HostWorkspaceEditOutput, HostWorkspaceEditRequest,
        HostWorkspaceGlobOutput, HostWorkspaceGlobRequest, HostWorkspaceGrepOutput,
        HostWorkspaceGrepRequest, HostWorkspaceListOutput, HostWorkspaceListRequest,
        HostWorkspaceReadOutput, HostWorkspaceReadRequest, HostWorkspaceWriteOutput,
        HostWorkspaceWriteRequest,
    },
    llm::LlmMessage,
    model_stream::ModelStream,
    wire::{
        HostOp, WireErrorCode, operations,
        protocol::ErrorPayload,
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

#[async_trait]
pub trait HostClientTransport: Clone + Send + Sync {
    type Error;

    async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, Self::Error>;

    fn supports_typed(&self) -> bool {
        false
    }

    async fn invoke_typed(
        &self,
        operation: HostOperation,
        _input: Box<dyn Any + Send>,
    ) -> Result<Box<dyn Any + Send>, Self::Error> {
        Err(Self::client_error(
            WireErrorCode::Unsupported,
            format!(
                "{} transport does not support typed dispatch",
                operation.wire_name()
            ),
        ))
    }

    async fn invoke_stream(
        &self,
        operation: HostOperation,
        _input: Value,
    ) -> Result<ModelStream, Self::Error> {
        Err(Self::client_error(
            WireErrorCode::StreamNotSupported,
            format!(
                "{} transport does not expose incremental streaming",
                operation.wire_name()
            ),
        ))
    }

    fn client_error(code: WireErrorCode, message: String) -> Self::Error;

    fn payload_error(error: ErrorPayload) -> Self::Error;
}

macro_rules! domain_client {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy)]
        pub struct $name<T> {
            transport: T,
        }

        impl<T> $name<T> {
            #[doc(hidden)]
            pub const fn new(transport: T) -> Self {
                Self { transport }
            }
        }
    };
}

domain_client!(ModelClient);
domain_client!(EventClient);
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
macro_rules! host_op_method {
    ($(#[$meta:meta])* $fn_name:ident() -> $res:ty, $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self) -> Result<$res, T::Error> {
            invoke::<$op, _>(&self.transport, EmptyRequest::default()).await
        }
    };
    ($(#[$meta:meta])* $fn_name:ident($req:ty) -> (), $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self, request: $req) -> Result<(), T::Error> {
            invoke_ack::<$op, _>(&self.transport, request).await
        }
    };
    ($(#[$meta:meta])* $fn_name:ident($req:ty) -> $res:ty, $op:path) => {
        $(#[$meta])*
        pub async fn $fn_name(&self, request: $req) -> Result<$res, T::Error> {
            invoke::<$op, _>(&self.transport, request).await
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
        impl<T: HostClientTransport> $client<T> {
            $(
                host_op_method!($(#[$meta])* $fn_name($($req)?) -> $res, $op);
            )*
        }
    };
}

impl<T: HostClientTransport> ServiceClient<T> {
    pub async fn invoke(
        &self,
        service: &crate::extension::ServiceKey,
        input: Value,
    ) -> Result<Value, T::Error> {
        invoke::<operations::ServiceInvoke, _>(
            &self.transport,
            crate::wire::service::ServiceInvokeRequest {
                service: service.to_string(),
                input,
            },
        )
        .await
    }
}

impl<T> ModelClient<T> {
    pub(crate) const fn transport(&self) -> &T {
        &self.transport
    }
}

host_op_methods!(EventClient {
    emit(crate::host::HostEventEmitRequest) -> HostEventEmitOutput => operations::EventEmit,
});

host_op_methods!(ModelClient {
    list_models() -> HostListModelsOutput => operations::LlmListModels,
    chat_request(HostLlmChatRequest) -> HostLlmChatOutput => operations::LlmChat,
});

impl<T: HostClientTransport> ModelClient<T> {
    pub async fn chat(&self, messages: Vec<LlmMessage>) -> Result<HostLlmChatOutput, T::Error> {
        self.chat_request(llm_chat_request(messages)).await
    }

    /// Starts a model stream and exposes each event as it arrives.
    pub async fn chat_events(&self, messages: Vec<LlmMessage>) -> Result<ModelStream, T::Error> {
        self.chat_events_request(llm_chat_request(messages)).await
    }

    pub async fn chat_events_request(
        &self,
        request: HostLlmChatRequest,
    ) -> Result<ModelStream, T::Error> {
        invoke_stream::<operations::LlmChat, _>(&self.transport, &request).await
    }

    /// Runs the model stream and returns its completed response.
    pub async fn chat_collected(
        &self,
        messages: Vec<LlmMessage>,
    ) -> Result<HostLlmChatOutput, T::Error> {
        self.chat_collected_request(llm_chat_request(messages))
            .await
    }

    pub async fn chat_collected_request(
        &self,
        request: HostLlmChatRequest,
    ) -> Result<HostLlmChatOutput, T::Error> {
        collect_stream::<operations::LlmChat, _>(&self.transport, &request).await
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

impl<T: HostClientTransport> StorageClient<T> {
    pub async fn get(&self, key: impl Into<String>) -> Result<Option<Value>, T::Error> {
        invoke::<operations::StorageGet, _>(
            &self.transport,
            HostStorageGetRequest { key: key.into() },
        )
        .await
        .map(|output| output.value)
    }

    pub async fn set(&self, key: impl Into<String>, value: Value) -> Result<(), T::Error> {
        invoke_ack::<operations::StorageSet, _>(
            &self.transport,
            HostStorageSetRequest {
                key: key.into(),
                value,
            },
        )
        .await
    }

    pub async fn delete(&self, key: impl Into<String>) -> Result<bool, T::Error> {
        invoke::<operations::StorageDelete, _>(
            &self.transport,
            HostStorageDeleteRequest { key: key.into() },
        )
        .await
        .map(|output| output.deleted)
    }

    pub async fn list(&self, prefix: Option<String>) -> Result<Vec<String>, T::Error> {
        invoke::<operations::StorageList, _>(&self.transport, HostStorageListRequest { prefix })
            .await
            .map(|output| output.keys)
    }
}

host_op_methods!(SessionInspectClient {
    list() -> SessionInspectListOutput => operations::SessionInspectList,
});

impl<T: HostClientTransport> SessionInspectClient<T> {
    pub async fn snapshot(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectSnapshotOutput, T::Error> {
        self.inspect::<operations::SessionInspectSnapshot>(session_id)
            .await
    }

    pub async fn read_model(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectReadModelOutput, T::Error> {
        self.inspect::<operations::SessionInspectReadModel>(session_id)
            .await
    }

    pub async fn provider_messages(
        &self,
        session_id: &str,
    ) -> Result<SessionInspectProviderMessagesOutput, T::Error> {
        self.inspect::<operations::SessionInspectProviderMessages>(session_id)
            .await
    }

    async fn inspect<Op>(&self, session_id: &str) -> Result<Op::Response, T::Error>
    where
        Op: HostOp<Request = HostSessionInspectRequest>,
    {
        invoke::<Op, _>(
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

impl<T: HostClientTransport> ProcessClient<T> {
    pub async fn write(
        &self,
        id: impl Into<String>,
        input: impl Into<String>,
    ) -> Result<(), T::Error> {
        invoke_ack::<operations::ProcessInput, _>(
            &self.transport,
            HostProcessInputRequest::write(id, input),
        )
        .await
    }

    pub async fn close_stdin(&self, id: impl Into<String>) -> Result<(), T::Error> {
        invoke_ack::<operations::ProcessInput, _>(
            &self.transport,
            HostProcessInputRequest::close(id),
        )
        .await
    }
}

host_op_methods!(NetworkClient {
    send(HostNetworkRequest) -> HostNetworkResponse => operations::NetworkClient,
});

host_op_methods!(ExtensionHttpClient {
    dispatch_public(ExtensionHttpDispatchRequest) -> ExtensionHttpResponse => operations::ExtensionHttpPublic,
});

async fn invoke<Op, T>(transport: &T, input: Op::Request) -> Result<Op::Response, T::Error>
where
    T: HostClientTransport,
    Op: HostOp,
{
    let operation = Op::OPERATION;
    if transport.supports_typed() {
        let output = transport.invoke_typed(operation, Box::new(input)).await?;
        return output
            .downcast::<Op::Response>()
            .map(|response| *response)
            .map_err(|_| {
                T::client_error(
                    WireErrorCode::InvalidResponse,
                    format!(
                        "invalid {} typed response: unexpected concrete type",
                        operation.wire_name()
                    ),
                )
            });
    }
    let input = serialize_request::<T, _>(operation, &input)?;
    let output = transport.invoke(operation, input).await?;
    deserialize_response::<T, _>(operation, output)
}

async fn collect_stream<Op, T>(
    transport: &T,
    input: &Op::Request,
) -> Result<HostLlmChatOutput, T::Error>
where
    T: HostClientTransport,
    Op: HostOp,
{
    let stream = invoke_stream::<Op, T>(transport, input).await?;
    super::llm_mapping::collect_model_stream(stream)
        .await
        .map_err(T::payload_error)
}

async fn invoke_stream<Op, T>(transport: &T, input: &Op::Request) -> Result<ModelStream, T::Error>
where
    T: HostClientTransport,
    Op: HostOp,
{
    let operation = Op::OPERATION;
    let input = serialize_request::<T, _>(operation, input)?;
    transport.invoke_stream(operation, input).await
}

async fn invoke_ack<Op, T>(transport: &T, input: Op::Request) -> Result<(), T::Error>
where
    T: HostClientTransport,
    Op: HostOp<Response = Acknowledgement>,
{
    let operation = Op::OPERATION;
    if invoke::<Op, _>(transport, input).await?.ok {
        return Ok(());
    }
    Err(T::client_error(
        WireErrorCode::InvalidResponse,
        format!(
            "invalid {} response: expected an `ok: true` acknowledgement",
            operation.wire_name()
        ),
    ))
}

fn serialize_request<T, I>(operation: HostOperation, input: &I) -> Result<Value, T::Error>
where
    T: HostClientTransport,
    I: Serialize + ?Sized,
{
    serde_json::to_value(input).map_err(|error| {
        T::client_error(
            WireErrorCode::SerializationFailed,
            format!(
                "failed to serialize {} request: {error}",
                operation.wire_name()
            ),
        )
    })
}

fn deserialize_response<T, O>(operation: HostOperation, output: Value) -> Result<O, T::Error>
where
    T: HostClientTransport,
    O: DeserializeOwned,
{
    serde_json::from_value(output).map_err(|error| {
        T::client_error(
            WireErrorCode::InvalidResponse,
            format!("invalid {} response: {error}", operation.wire_name()),
        )
    })
}
