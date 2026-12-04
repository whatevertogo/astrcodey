//! Worker-side adapters bridging S5R `PeerHandle` to `ExtensionCallContext`.

use std::{
    any::Any,
    collections::HashSet,
    sync::{Arc, OnceLock},
};

#[cfg(any(test, feature = "testing"))]
use astrcode_extension_sdk::extension::ExtensionCapability;
use astrcode_extension_sdk::{
    event::{EventDeliveryReceipt, EventSendError},
    extension::{
        CustomEventDelivery, ExtensionCallContext,
        internal::{
            CustomEventSink, EventId, custom_event_emitter, extension_call_context, extension_paths,
        },
    },
    host::{
        HostError, HostEventEmitOutput, HostEventEmitRequest, HostOperation,
        internal::{HostInvoker, HostScope, extension_host},
    },
    model_stream::ModelStream,
    wire::WireErrorCode,
};
use astrcode_s5r_runtime::{PeerHandle, wire::protocol::ErrorPayload};
use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Subprocess host transport seam exposed for worker integration tests under `feature = "testing"`.
#[async_trait]
pub trait HostApi: Send + Sync {
    fn host_supports(&self, operation: HostOperation) -> bool;

    async fn call(&self, capability: &str, input: Value) -> Result<Value, ErrorPayload>;

    async fn open_stream(
        &self,
        capability: &str,
        input: Value,
    ) -> Result<ModelStream, ErrorPayload> {
        let _ = (capability, input);
        Err(ErrorPayload::new(
            WireErrorCode::StreamNotSupported,
            "host transport does not expose incremental streaming",
        ))
    }
}

pub(crate) struct V3PeerHostApi {
    peer: PeerHandle,
}

impl V3PeerHostApi {
    pub(crate) fn new(peer: PeerHandle) -> Self {
        Self { peer }
    }
}

#[async_trait]
impl HostApi for V3PeerHostApi {
    fn host_supports(&self, operation: HostOperation) -> bool {
        self.peer.host_supports(operation.wire_name())
    }

    async fn call(&self, capability: &str, input: Value) -> Result<Value, ErrorPayload> {
        self.peer
            .invoke(capability, input)
            .await
            .map_err(ErrorPayload::from)
    }

    async fn open_stream(
        &self,
        capability: &str,
        input: Value,
    ) -> Result<ModelStream, ErrorPayload> {
        let stream = self
            .peer
            .invoke_stream(capability, input)
            .await
            .map_err(ErrorPayload::from)?;
        Ok(ModelStream::from_stream(stream, CancellationToken::new()))
    }
}

/// Host bridge held by `ExtensionStartContext`: pre-advertises supported operations during
/// `Extension::start` and resolves to the root `PeerHandle` once `Activate` finishes and tasks run.
pub(crate) struct DeferredPeerHostApi {
    peer: OnceLock<PeerHandle>,
    supported: HashSet<HostOperation>,
}

impl DeferredPeerHostApi {
    pub(crate) fn new(supported: HashSet<HostOperation>) -> Self {
        Self {
            peer: OnceLock::new(),
            supported,
        }
    }

    pub(crate) fn set_peer(&self, peer: PeerHandle) {
        let _ = self.peer.set(peer);
    }

    fn ready_peer(&self) -> Result<&PeerHandle, ErrorPayload> {
        self.peer.get().ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::HostNotReady,
                "host calls during startup must run inside ctx.tasks().spawn(...) after activation",
            )
        })
    }
}

#[async_trait]
impl HostApi for DeferredPeerHostApi {
    fn host_supports(&self, operation: HostOperation) -> bool {
        self.supported.contains(&operation)
    }

    async fn call(&self, capability: &str, input: Value) -> Result<Value, ErrorPayload> {
        self.ready_peer()?
            .invoke(capability, input)
            .await
            .map_err(ErrorPayload::from)
    }

    async fn open_stream(
        &self,
        capability: &str,
        input: Value,
    ) -> Result<ModelStream, ErrorPayload> {
        let stream = self
            .ready_peer()?
            .invoke_stream(capability, input)
            .await
            .map_err(ErrorPayload::from)?;
        Ok(ModelStream::from_stream(stream, CancellationToken::new()))
    }
}

struct WorkerHostInvoker {
    api: Arc<dyn HostApi>,
}

#[async_trait]
impl HostInvoker for WorkerHostInvoker {
    async fn invoke(&self, operation: HostOperation, input: Value) -> Result<Value, HostError> {
        self.api
            .call(operation.wire_name(), input)
            .await
            .map_err(HostError::from)
    }

    async fn invoke_stream(
        &self,
        operation: HostOperation,
        input: Value,
    ) -> Result<ModelStream, HostError> {
        self.api
            .open_stream(operation.wire_name(), input)
            .await
            .map_err(HostError::from)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct WorkerCustomEventSink {
    api: Arc<dyn HostApi>,
}

#[async_trait]
impl CustomEventSink for WorkerCustomEventSink {
    async fn emit(
        &self,
        event_type: &str,
        schema_version: u32,
        _delivery: CustomEventDelivery,
        payload: Value,
    ) -> Result<EventDeliveryReceipt, EventSendError> {
        if !self.api.host_supports(HostOperation::EventEmit) {
            return Err(EventSendError::PublishFailed(
                "host does not support astrcode.event.emit".into(),
            ));
        }
        let request = HostEventEmitRequest {
            event_type: event_type.to_owned(),
            schema_version,
            payload,
        };
        let input = serde_json::to_value(request)
            .map_err(|error| EventSendError::PublishFailed(error.to_string()))?;
        let raw = self
            .api
            .call(HostOperation::EventEmit.wire_name(), input)
            .await
            .map_err(|error| EventSendError::PublishFailed(error.message))?;
        let output: HostEventEmitOutput = serde_json::from_value(raw)
            .map_err(|error| EventSendError::PublishFailed(format!("invalid emit ack: {error}")))?;
        Ok(match output {
            HostEventEmitOutput::Accepted => EventDeliveryReceipt::Accepted,
            HostEventEmitOutput::LiveAccepted { event_id } => EventDeliveryReceipt::LiveAccepted {
                event_id: EventId::new(event_id),
            },
            HostEventEmitOutput::Persisted { event_id, seq } => EventDeliveryReceipt::Persisted {
                event_id: EventId::new(event_id),
                seq,
            },
        })
    }

    fn try_emit(
        &self,
        _event_type: &str,
        _schema_version: u32,
        _delivery: CustomEventDelivery,
        _payload: Value,
    ) -> Result<(), EventSendError> {
        Err(EventSendError::PublishFailed(
            "synchronous try_emit is unsupported over S5R; use async emit".into(),
        ))
    }
}

pub(crate) fn parse_host_operations(names: &[String]) -> Vec<HostOperation> {
    names
        .iter()
        .filter_map(|name| HostOperation::from_wire_name(name))
        .collect()
}

pub(crate) fn build_call_context(
    compiled: &crate::manifest::CompiledWorker,
    available_operations: &[HostOperation],
    api: Arc<dyn HostApi>,
    cancellation: CancellationToken,
    session_context_available: bool,
    workspace_context_available: bool,
) -> ExtensionCallContext {
    let scope = HostScope::new(
        compiled.capabilities.iter().copied(),
        available_operations.iter().copied(),
        session_context_available,
        workspace_context_available,
    );
    let host = extension_host(
        Arc::new(WorkerHostInvoker {
            api: Arc::clone(&api),
        }),
        scope,
    );
    let sink = (!compiled.custom_event_declarations.is_empty())
        .then(|| Arc::new(WorkerCustomEventSink { api }) as Arc<dyn CustomEventSink>);
    let events = custom_event_emitter(compiled.custom_event_declarations.iter().cloned(), sink);
    let paths = extension_paths(&compiled.extension_id, None, None);
    extension_call_context(&compiled.extension_id, paths, host, events, cancellation)
}

/// Builds a scoped [`ExtensionHost`] backed by an injected [`HostApi`] for tests.
#[cfg(any(test, feature = "testing"))]
pub fn host_from_api(
    capabilities: impl IntoIterator<Item = ExtensionCapability>,
    api: Arc<dyn HostApi>,
    session_context_available: bool,
    workspace_context_available: bool,
) -> astrcode_extension_sdk::host::ExtensionHost {
    let available = astrcode_extension_sdk::host::internal::HOST_OPERATION_SPECS
        .iter()
        .map(|spec| spec.operation)
        .filter(|op| api.host_supports(*op));
    let scope = HostScope::new(
        capabilities,
        available,
        session_context_available,
        workspace_context_available,
    );
    extension_host(Arc::new(WorkerHostInvoker { api }), scope)
}

/// Invokes a raw host capability through the worker transport behind an [`ExtensionHost`].
#[cfg(any(test, feature = "testing"))]
pub async fn invoke_host(
    host: &astrcode_extension_sdk::host::ExtensionHost,
    capability: &str,
    input: Value,
) -> Result<Value, ErrorPayload> {
    let invoker = astrcode_extension_sdk::host::internal::invoker(host)
        .as_any()
        .downcast_ref::<WorkerHostInvoker>()
        .ok_or_else(|| {
            ErrorPayload::new(
                WireErrorCode::ContextUnavailable,
                "ExtensionHost is not backed by astrcode-extension-worker transport",
            )
        })?;
    invoker.api.call(capability, input).await
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{WireErrorCode, extension::CustomEventDeclaration};
    use serde_json::json;

    use super::*;

    struct MockHost;

    struct DummyExt;
    impl astrcode_extension_sdk::extension::Extension for DummyExt {
        fn manifest(&self) -> astrcode_extension_sdk::extension::ExtensionManifest {
            astrcode_extension_sdk::builder::manifest("worker-ext")
                .version("1.0.0")
                .capability(ExtensionCapability::EmitCustomEvents)
                .build()
        }

        fn register(&self, registrar: &mut astrcode_extension_sdk::extension::Registrar) {
            registrar.declare_custom_event(CustomEventDeclaration {
                event_type: "worker.probe".into(),
                schema_version: 1,
                delivery: CustomEventDelivery::SessionDurable,
                max_payload_bytes: 1024,
            });
        }
    }

    #[async_trait]
    impl HostApi for MockHost {
        fn host_supports(&self, operation: HostOperation) -> bool {
            matches!(
                operation,
                HostOperation::StorageGet | HostOperation::EventEmit | HostOperation::LlmChat
            )
        }

        async fn call(&self, capability: &str, input: Value) -> Result<Value, ErrorPayload> {
            match capability {
                "astrcode.storage.get" => Ok(json!({ "value": input["key"] })),
                "astrcode.event.emit" => Ok(json!({
                    "status": "persisted",
                    "publication": { "event_id": "evt-1", "seq": 9 }
                })),
                other => Ok(json!({ "echo": other, "input": input })),
            }
        }
    }

    #[tokio::test]
    async fn host_from_api_and_event_sink_bridge_sdk_contracts() {
        let api: Arc<dyn HostApi> = Arc::new(MockHost);
        let host = host_from_api(
            [
                ExtensionCapability::Model,
                ExtensionCapability::EmitCustomEvents,
            ],
            Arc::clone(&api),
            true,
            true,
        );

        assert_eq!(
            host.storage().unwrap().get("prefs").await.unwrap(),
            Some(json!("prefs"))
        );
        let echo = invoke_host(&host, "astrcode.custom.probe", json!({ "v": 1 }))
            .await
            .unwrap();
        assert_eq!(echo["echo"], "astrcode.custom.probe");

        let compiled = crate::manifest::compile_extension(&DummyExt).unwrap();
        let call = build_call_context(
            &compiled,
            &[HostOperation::EventEmit],
            api,
            CancellationToken::new(),
            true,
            true,
        );
        let receipt = call
            .events()
            .emit("worker.probe", &json!({ "ok": true }))
            .await
            .unwrap();
        assert_eq!(
            receipt,
            EventDeliveryReceipt::Persisted {
                event_id: EventId::new("evt-1"),
                seq: 9,
            }
        );

        let err = call
            .events()
            .try_emit("worker.probe", &json!({ "ok": true }))
            .unwrap_err();
        assert!(err.to_string().contains("try_emit is unsupported"));
    }

    #[tokio::test]
    async fn deferred_host_api_blocks_calls_until_activation_completes() {
        let deferred = DeferredPeerHostApi::new(HashSet::from([HostOperation::StorageGet]));
        assert!(deferred.host_supports(HostOperation::StorageGet));
        assert!(!deferred.host_supports(HostOperation::WorkspaceRead));

        let err = deferred
            .call("astrcode.storage.get", json!({ "key": "k" }))
            .await
            .unwrap_err();
        assert_eq!(err.code_enum(), Some(WireErrorCode::HostNotReady));
    }
}
