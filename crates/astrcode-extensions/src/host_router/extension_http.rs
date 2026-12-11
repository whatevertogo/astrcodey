//! Public extension HTTP dispatch capability.

use std::sync::Arc;

use astrcode_extension_sdk::{
    extension::{ExtensionHttpDispatchRequest, ExtensionHttpRequest, ExtensionHttpResponse},
    host::{
        HostOperation,
        internal::{HostOperationGroup, operations},
    },
    wire::{ErrorPayload, WireErrorCode},
};

use super::{
    HOST_INVOKE_TIMEOUT, HostPayload, InvokeContext, PublicHttpDispatcher, backend_unavailable,
    route_ops,
};

#[derive(Default)]
pub(super) struct ExtensionHttpGroup {
    dispatcher: Option<Arc<dyn PublicHttpDispatcher>>,
}

impl ExtensionHttpGroup {
    pub(super) fn set_dispatcher(&mut self, dispatcher: Arc<dyn PublicHttpDispatcher>) {
        self.dispatcher = Some(dispatcher);
    }

    pub(super) async fn invoke(
        &self,
        operation: HostOperation,
        input: HostPayload,
        context: &InvokeContext,
    ) -> Result<HostPayload, ErrorPayload> {
        route_ops!(
            operation,
            input,
            HostOperationGroup::ExtensionHttp,
            ExtensionHttpPublic => operations::ExtensionHttpPublic => |request| {
                self.dispatch_public(request, context)
            },
        )
    }

    pub(super) fn is_available(
        &self,
        scoped_dispatcher: Option<&Arc<dyn PublicHttpDispatcher>>,
    ) -> bool {
        scoped_dispatcher.is_some() || self.dispatcher.is_some()
    }

    async fn dispatch_public(
        &self,
        request: ExtensionHttpDispatchRequest,
        context: &InvokeContext,
    ) -> Result<ExtensionHttpResponse, ErrorPayload> {
        let extension_id = context.require_extension_id()?;
        let dispatcher = context
            .public_http_dispatcher
            .as_ref()
            .or(self.dispatcher.as_ref())
            .ok_or_else(|| backend_unavailable("public HTTP dispatcher is not configured"))?;
        let request = ExtensionHttpRequest::from(request);
        tokio::time::timeout(
            HOST_INVOKE_TIMEOUT,
            dispatcher.dispatch_public_http(extension_id, request),
        )
        .await
        .map_err(|_| ErrorPayload::new(WireErrorCode::Timeout, "public HTTP dispatch timed out"))?
        .map_err(|error| ErrorPayload::new(WireErrorCode::DispatchFailed, error.to_string()))
    }
}
