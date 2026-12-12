//! Worker-side adapters bridging S5R `PeerHandle` to `ExtensionCallContext`.

use std::{
    any::Any,
    collections::HashSet,
    sync::{Arc, OnceLock},
};

#[cfg(any(test, feature = "testing"))]
use astrcode_extension_sdk::extension::ExtensionCapability;
use astrcode_extension_sdk::{
    extension::{
        ExtensionCallContext,
        internal::{extension_call_context, extension_paths},
    },
    host::{
        HostError, HostOperation,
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
    let host = extension_host(Arc::new(WorkerHostInvoker { api }), scope);
    let paths = extension_paths(&compiled.extension_id, None, None);
    extension_call_context(&compiled.extension_id, paths, host, cancellation)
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
    use astrcode_extension_sdk::WireErrorCode;
    use serde_json::json;

    use super::*;

    struct MockHost;

    #[async_trait]
    impl HostApi for MockHost {
        fn host_supports(&self, operation: HostOperation) -> bool {
            matches!(
                operation,
                HostOperation::StorageGet | HostOperation::LlmChat
            )
        }

        async fn call(&self, capability: &str, input: Value) -> Result<Value, ErrorPayload> {
            match capability {
                "astrcode.storage.get" => Ok(json!({ "value": input["key"] })),
                other => Ok(json!({ "echo": other, "input": input })),
            }
        }
    }

    #[tokio::test]
    async fn host_from_api_bridges_sdk_contracts() {
        let api: Arc<dyn HostApi> = Arc::new(MockHost);
        let host = host_from_api([ExtensionCapability::Model], Arc::clone(&api), true, true);

        assert_eq!(
            host.storage().unwrap().get("prefs").await.unwrap(),
            Some(json!("prefs"))
        );
        let echo = invoke_host(&host, "astrcode.custom.probe", json!({ "v": 1 }))
            .await
            .unwrap();
        assert_eq!(echo["echo"], "astrcode.custom.probe");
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
