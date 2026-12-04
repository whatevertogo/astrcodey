//! Host-side S5R 3.0 process session.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    pin::Pin,
    process::Stdio,
    sync::{Arc, atomic::AtomicU32},
    task::{Context, Poll},
    time::Duration,
};

use astrcode_extension_sdk::{
    extension::{ExtensionConfigUpdate, ExtensionError},
    host::HostError,
    tool::ExecutionMode,
    wire::WireErrorCode,
};
use astrcode_s5r_runtime::{
    HostInitialization, HostInitialized, InboundInvoke, InvocationResponse, InvokeError, Peer,
    PeerHandle, PeerInvokeHandler,
    wire::{
        ConfigUpdateRequest, ConfigUpdateResponse, ConfigViewRequest, ConfigViewResponse,
        ErrorPayload, FeatureName, HandlerId, HandlerInvokeRequest, HandlerResult,
        ModelStreamEvent, PeerInfo, StdioFrameTransport,
        protocol::{
            CAP_CONFIG_UPDATE, CAP_CONFIG_VIEW, CAP_HANDLER_INVOKE, CAP_RUNTIME_PING, S5R_STACK,
        },
    },
};
use futures_util::Stream;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::{process::Command, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::session_support::{
    HostInvokeState, ReentrancyGuard, StderrTaskGuard, drain_stderr, prepare_host_invoke,
};
use crate::{
    extension_manifest::{registration_from_s5r_manifest, validate_registration_features},
    host_router::{HostRouter, InvokeContext, supported_operation_catalog},
    process_supervision::{SupervisedChild, SupervisedCommand},
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(30);
const CONFIG_HOOK_TIMEOUT: Duration = Duration::from_secs(10);
const PROCESS_TERMINATION_GRACE: Duration = Duration::from_secs(2);
const MAX_PARALLEL_INVOKES: u32 = 8;

struct InvokeContextGuard<'a> {
    id: String,
    contexts: &'a RwLock<HashMap<String, InvokeContext>>,
}

impl<'a> InvokeContextGuard<'a> {
    fn insert(
        id: String,
        context: InvokeContext,
        contexts: &'a RwLock<HashMap<String, InvokeContext>>,
    ) -> Self {
        contexts.write().insert(id.clone(), context);
        Self { id, contexts }
    }
}

impl Drop for InvokeContextGuard<'_> {
    fn drop(&mut self) {
        self.contexts.write().remove(&self.id);
    }
}

struct V3HostInvokeHandler {
    state: Arc<HostInvokeState>,
}

struct GuardedModelStream {
    stream: astrcode_s5r_runtime::ModelEventStream,
    _reentrancy: ReentrancyGuard,
}

impl Stream for GuardedModelStream {
    type Item = ModelStreamEvent;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.stream.as_mut().poll_next(context)
    }
}

#[async_trait::async_trait]
impl PeerInvokeHandler for V3HostInvokeHandler {
    async fn invoke(&self, invocation: InboundInvoke) -> Result<InvocationResponse, ErrorPayload> {
        let request = invocation.request;
        let (reentrancy, context) = prepare_host_invoke(
            &self.state,
            &request.operation,
            request.parent_invoke_id.as_deref(),
            &invocation.cancellation,
        )?;
        if request.stream {
            let stream = self
                .state
                .router
                .invoke_event_stream(&request.operation, request.input, &context)
                .await?;
            return Ok(InvocationResponse::Stream(Box::pin(GuardedModelStream {
                stream,
                _reentrancy: reentrancy,
            })));
        }
        let output = self
            .state
            .router
            .invoke(&request.operation, request.input, &context)
            .await?;
        drop(reentrancy);
        Ok(InvocationResponse::Unary(output))
    }
}

/// One S5R 3.0 process generation.
pub(crate) struct S5rV3Session {
    child: Mutex<Option<SupervisedChild>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
    driver_task: Mutex<Option<JoinHandle<Result<(), astrcode_s5r_runtime::PeerError>>>>,
    driver_shutdown: CancellationToken,
    failure: tokio::sync::watch::Sender<Option<String>>,
    negotiated_features: BTreeSet<FeatureName>,
    initialized_peer: Mutex<Option<Peer<StdioFrameTransport, HostInitialized>>>,
    handle: RwLock<Option<PeerHandle>>,
    host_invoke: Arc<HostInvokeState>,
    admission: Arc<tokio::sync::Semaphore>,
}

impl S5rV3Session {
    pub(crate) async fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        env: &[(String, String)],
        extension_id: &str,
        router: Arc<HostRouter>,
    ) -> Result<Arc<Self>, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in env {
            command.env(name, value);
        }
        let mut child = SupervisedCommand::new(command)
            .spawn()
            .map_err(|error| format!("spawn S5R 3.0 extension {program}: {error}"))?;
        let stdin = child.take_stdin().ok_or("S5R 3.0 child missing stdin")?;
        let stdout = child.take_stdout().ok_or("S5R 3.0 child missing stdout")?;
        let stderr = child.take_stderr().ok_or("S5R 3.0 child missing stderr")?;
        let stderr_task = tokio::spawn(drain_stderr(stderr, extension_id.to_owned()));

        let peer = Peer::new(
            StdioFrameTransport::new(stdin, stdout),
            PeerInfo {
                name: "astrcode-host".into(),
                version: Some(S5R_STACK.into()),
            },
        );
        let features = BTreeSet::from([
            FeatureName::nested_invoke_v1(),
            FeatureName::extension_services_v1(),
            FeatureName::model_stream_v1(),
            FeatureName::custom_event_v1(),
            FeatureName::config_api_v1(),
            FeatureName::provider_rewrite_v1(),
        ]);
        let mut initialization = HostInitialization::new("initialize-1", extension_id);
        initialization.supported_features = features;
        // 仅 nested_invoke_v1 是所有 worker 的硬依赖（invoke context 经
        // parent_invoke_id 解析）。model stream 在调用时校验；custom-event
        // manifest 在握手完成后、发布注册前校验。
        initialization.required_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
        initialization.host_operations = supported_operation_catalog();
        let (peer, worker_peer, worker_manifest) =
            match tokio::time::timeout(INITIALIZE_TIMEOUT, peer.initialize(initialization)).await {
                Ok(Ok(peer)) => peer,
                Ok(Err(error)) => {
                    terminate_failed_start(&mut child, stderr_task).await;
                    return Err(format!("S5R 3.0 initialize: {error}"));
                },
                Err(_) => {
                    terminate_failed_start(&mut child, stderr_task).await;
                    return Err("S5R 3.0 initialize timed out".into());
                },
            };

        let negotiated_features = peer.negotiated_features().clone();
        let registration = match registration_from_s5r_manifest(&worker_peer, worker_manifest)
            .and_then(|registration| {
                validate_registration_features(&registration, &negotiated_features)?;
                Ok(registration)
            }) {
            Ok(registration) => registration,
            Err(error) => {
                terminate_failed_start(&mut child, stderr_task).await;
                return Err(error);
            },
        };
        let host_invoke = Arc::new(HostInvokeState {
            router,
            registration,
            reentrancy: Arc::new(AtomicU32::new(0)),
            invoke_contexts: RwLock::new(HashMap::new()),
            detached_invoke_context: RwLock::new(None),
        });
        let driver_shutdown = CancellationToken::new();

        Ok(Arc::new(Self {
            child: Mutex::new(Some(child)),
            stderr_task: Mutex::new(Some(stderr_task)),
            driver_task: Mutex::new(None),
            driver_shutdown,
            failure: tokio::sync::watch::channel(None).0,
            negotiated_features,
            initialized_peer: Mutex::new(Some(peer)),
            handle: RwLock::new(None),
            host_invoke,
            admission: Arc::new(tokio::sync::Semaphore::new(MAX_PARALLEL_INVOKES as usize)),
        }))
    }

    pub(crate) fn runtime_failure(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.failure.subscribe()
    }

    pub(crate) fn supports_config_api(&self) -> bool {
        self.negotiated_features
            .contains(&FeatureName::config_api_v1())
    }

    pub(crate) fn supports_provider_rewrite(&self) -> bool {
        self.negotiated_features
            .contains(&FeatureName::provider_rewrite_v1())
    }

    pub(crate) fn registration(&self) -> &crate::extension_manifest::ExtensionRegistration {
        &self.host_invoke.registration
    }

    pub(crate) fn set_detached_invoke_context(&self, context: InvokeContext) {
        *self.host_invoke.detached_invoke_context.write() = Some(context);
    }

    pub(crate) async fn activate(&self, config: Value) -> Result<(), ExtensionError> {
        let peer = self.initialized_peer.lock().take().ok_or_else(|| {
            ExtensionError::Internal("S5R 3.0 session is not awaiting activation".into())
        })?;
        let peer = match tokio::time::timeout(ACTIVATE_TIMEOUT, peer.activate("activate-1", config))
            .await
        {
            Ok(Ok(peer)) => peer,
            Ok(Err(error)) => {
                self.shutdown().await;
                return Err(ExtensionError::Internal(format!(
                    "S5R 3.0 activate: {error}"
                )));
            },
            Err(_) => {
                self.shutdown().await;
                return Err(ExtensionError::Timeout(ACTIVATE_TIMEOUT.as_millis() as u64));
            },
        };
        let (handle, driver) = peer.into_runtime();
        *self.handle.write() = Some(handle);
        let state = Arc::clone(&self.host_invoke);
        let shutdown = self.driver_shutdown.clone();
        let failure = self.failure.clone();
        let driver_task = tokio::spawn(async move {
            let result = driver
                .run_until(Arc::new(V3HostInvokeHandler { state }), shutdown.clone())
                .await;
            if !shutdown.is_cancelled() {
                let message = match &result {
                    Ok(()) => "worker connection closed".to_owned(),
                    Err(error) => error.to_string(),
                };
                tracing::warn!(%message, "S5R worker terminated unexpectedly");
                failure.send_replace(Some(message));
            }
            result
        });
        *self.driver_task.lock() = Some(driver_task);
        Ok(())
    }

    pub(crate) async fn ping(&self) -> Result<(), ExtensionError> {
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("S5R 3.0 session is not active".into()))?;
        let output = handle
            .invoke(CAP_RUNTIME_PING, Value::Null)
            .await
            .map_err(|error| ExtensionError::Internal(error.to_string()))?;
        if output == json!({ "ok": true }) {
            Ok(())
        } else {
            Err(ExtensionError::Internal(
                "S5R 3.0 worker returned an invalid ping response".into(),
            ))
        }
    }

    pub(crate) async fn config_view(
        &self,
        raw: &Value,
        enabled: bool,
    ) -> Result<Value, ExtensionError> {
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("S5R 3.0 session is not active".into()))?;
        let input = serde_json::to_value(ConfigViewRequest {
            raw: raw.clone(),
            enabled,
        })
        .map_err(|error| {
            ExtensionError::Internal(format!("serialize config view request: {error}"))
        })?;
        let output = run_with_cancellation(
            handle.invoke(CAP_CONFIG_VIEW, input),
            None,
            None,
            Some(CONFIG_HOOK_TIMEOUT),
        )
        .await
        .map_err(map_config_hook_error)?;
        let response: ConfigViewResponse = serde_json::from_value(output).map_err(|error| {
            ExtensionError::Internal(format!("parse ConfigViewResponse: {error}"))
        })?;
        Ok(response.view)
    }

    pub(crate) async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Result<ExtensionConfigUpdate, ExtensionError> {
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("S5R 3.0 session is not active".into()))?;
        let input = serde_json::to_value(ConfigUpdateRequest {
            current: current.clone(),
            patch: patch.clone(),
            currently_enabled,
        })
        .map_err(|error| {
            ExtensionError::Internal(format!("serialize config update request: {error}"))
        })?;
        let output = run_with_cancellation(
            handle.invoke(CAP_CONFIG_UPDATE, input),
            None,
            None,
            Some(CONFIG_HOOK_TIMEOUT),
        )
        .await
        .map_err(map_config_hook_error)?;
        let response: ConfigUpdateResponse = serde_json::from_value(output).map_err(|error| {
            ExtensionError::Internal(format!("parse ConfigUpdateResponse: {error}"))
        })?;
        *current = response.updated;
        Ok(ExtensionConfigUpdate {
            enabled: response.enabled,
            warning: response.warning,
        })
    }

    pub(crate) async fn invoke_handler(
        &self,
        handler_id: &HandlerId,
        event: Value,
        invoke_context: &InvokeContext,
        execution_mode: ExecutionMode,
        timeout: Option<Duration>,
    ) -> Result<HandlerResult, ExtensionError> {
        let permits = invocation_permit_count(execution_mode);
        let _permit = Arc::clone(&self.admission)
            .acquire_many_owned(permits)
            .await
            .map_err(|_| self.draining_error())?;
        let handle = self
            .handle
            .read()
            .clone()
            .ok_or_else(|| ExtensionError::Internal("S5R 3.0 session is not active".into()))?;
        let request_id = handle.allocate_request_id();
        let _context = InvokeContextGuard::insert(
            request_id.clone(),
            invoke_context.clone(),
            &self.host_invoke.invoke_contexts,
        );
        let invoke = handle.invoke_with_id(
            request_id,
            CAP_HANDLER_INVOKE,
            serde_json::to_value(HandlerInvokeRequest {
                handler_id: handler_id.clone(),
                event,
            })
            .map_err(|error| {
                ExtensionError::Internal(format!("serialize handler request: {error}"))
            })?,
        );
        let extension_cancellation = invoke_context
            .tasks
            .as_ref()
            .map(astrcode_extension_sdk::extension::ExtensionTasks::cancellation);
        let output = run_with_cancellation(
            invoke,
            invoke_context.cancel_token.as_ref(),
            extension_cancellation.as_ref(),
            timeout,
        )
        .await?;
        serde_json::from_value(output)
            .map_err(|error| ExtensionError::Internal(format!("parse HandlerResult: {error}")))
    }

    fn draining_error(&self) -> ExtensionError {
        let extension_id = self.host_invoke.registration.extension_id.clone();
        ExtensionError::Draining { extension_id }
    }

    pub(crate) async fn shutdown(&self) {
        *self.host_invoke.detached_invoke_context.write() = None;
        self.admission.close();
        self.driver_shutdown.cancel();
        self.initialized_peer.lock().take();
        self.handle.write().take();
        let driver_task = self.driver_task.lock().take();
        if let Some(driver_task) = driver_task {
            match tokio::time::timeout(Duration::from_secs(2), driver_task).await {
                Ok(Ok(Err(error))) => tracing::debug!(%error, "S5R 3.0 peer driver stopped"),
                Ok(Err(error)) if !error.is_cancelled() => {
                    tracing::warn!(%error, "S5R 3.0 peer driver task failed");
                },
                Err(_) => tracing::warn!("S5R 3.0 peer driver did not stop within reap timeout"),
                _ => {},
            }
        }
        let mut child = self.child.lock().take();
        if let Some(child) = &mut child {
            // stdin 随 driver 结束而关闭;先给 worker 一个窗口自愿退出(运行其 shutdown
            // 钩子),超时后再 terminate 整个进程树。
            let voluntary_exit = matches!(
                tokio::time::timeout(PROCESS_TERMINATION_GRACE, child.wait()).await,
                Ok(Ok(_))
            );
            if !voluntary_exit && let Err(error) = child.terminate(PROCESS_TERMINATION_GRACE).await
            {
                tracing::warn!(%error, "failed to terminate S5R 3.0 process tree");
            }
        }
        let mut stderr_task = StderrTaskGuard::new(self.stderr_task.lock().take());
        stderr_task.wait().await;
    }
}

fn invocation_permit_count(execution_mode: ExecutionMode) -> u32 {
    match execution_mode {
        ExecutionMode::Parallel => 1,
        ExecutionMode::Sequential => MAX_PARALLEL_INVOKES,
    }
}

impl Drop for S5rV3Session {
    fn drop(&mut self) {
        self.driver_shutdown.cancel();
        self.initialized_peer.lock().take();
        self.handle.write().take();
        if let Some(task) = self.driver_task.lock().take() {
            task.abort();
        }
        drop(self.child.lock().take());
        if let Some(task) = self.stderr_task.lock().take() {
            task.abort();
        }
    }
}

async fn wait_cancelled(
    cancellation: Option<&CancellationToken>,
    extension_cancellation: Option<&CancellationToken>,
) {
    match (cancellation, extension_cancellation) {
        (Some(call), Some(ext)) => {
            tokio::select! {
                () = call.cancelled() => {},
                () = ext.cancelled() => {},
            }
        },
        (Some(token), None) | (None, Some(token)) => token.cancelled().await,
        (None, None) => std::future::pending::<()>().await,
    }
}

async fn run_with_cancellation(
    invoke: impl std::future::Future<Output = Result<Value, InvokeError>>,
    cancellation: Option<&CancellationToken>,
    extension_cancellation: Option<&CancellationToken>,
    timeout: Option<Duration>,
) -> Result<Value, ExtensionError> {
    let invoke = async {
        if cancellation.is_some() || extension_cancellation.is_some() {
            tokio::select! {
                biased;
                () = wait_cancelled(cancellation, extension_cancellation) => {
                    Err(ExtensionError::Cancelled)
                },
                result = invoke => result.map_err(invoke_error_to_extension_error),
            }
        } else {
            invoke.await.map_err(invoke_error_to_extension_error)
        }
    };
    if let Some(timeout) = timeout {
        tokio::time::timeout(timeout, invoke)
            .await
            .map_err(|_| ExtensionError::Timeout(timeout.as_millis() as u64))?
    } else {
        invoke.await
    }
}

fn invoke_error_to_extension_error(error: InvokeError) -> ExtensionError {
    ExtensionError::Host(HostError::from(ErrorPayload::from(error)))
}

fn map_config_hook_error(error: ExtensionError) -> ExtensionError {
    match error {
        ExtensionError::Host(host) if host.code_enum() == Some(WireErrorCode::InvalidInput) => {
            ExtensionError::invalid_input(host.message, host.hint)
        },
        other => other,
    }
}

async fn terminate_failed_start(child: &mut SupervisedChild, stderr_task: JoinHandle<()>) {
    let _ = child.terminate(PROCESS_TERMINATION_GRACE).await;
    let mut stderr_task = StderrTaskGuard::new(Some(stderr_task));
    stderr_task.wait().await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use astrcode_extension_sdk::wire::WireErrorCode;
    use tokio::sync::Semaphore;

    use super::*;

    #[tokio::test]
    async fn invoke_errors_preserve_structured_protocol_semantics() {
        for (invoke_error, code, retryable) in [
            (
                InvokeError::Remote(ErrorPayload::new(
                    WireErrorCode::Cancelled,
                    "structured worker error",
                )),
                WireErrorCode::Cancelled,
                false,
            ),
            (
                InvokeError::Local(
                    ErrorPayload::new(WireErrorCode::InvalidInput, "local admission error")
                        .retryable(true),
                ),
                WireErrorCode::InvalidInput,
                true,
            ),
            (
                InvokeError::DriverUnavailable,
                WireErrorCode::HostNotReady,
                false,
            ),
            (InvokeError::PeerClosed, WireErrorCode::PeerClosed, false),
        ] {
            let error = run_with_cancellation(async { Err(invoke_error) }, None, None, None)
                .await
                .unwrap_err();

            match error {
                ExtensionError::Host(host) => {
                    assert_eq!(host.code_enum(), Some(code));
                    assert_eq!(host.retryable, retryable);
                },
                other => panic!("invoke errors must surface as ExtensionError::Host, got {other}"),
            }
        }
    }

    #[tokio::test]
    async fn cancellation_is_distinguishable_from_internal_errors() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let error = run_with_cancellation(
            std::future::pending::<Result<Value, InvokeError>>(),
            Some(&cancellation),
            None,
            None,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(error, ExtensionError::Cancelled),
            "cancellation must not collapse into ExtensionError::Internal, got {error}"
        );
    }

    #[tokio::test]
    async fn transport_timeout_is_reported_with_its_duration() {
        let error = run_with_cancellation(
            std::future::pending::<Result<Value, InvokeError>>(),
            None,
            None,
            Some(Duration::from_millis(10)),
        )
        .await
        .unwrap_err();

        assert!(
            matches!(error, ExtensionError::Timeout(10)),
            "transport timeout must preserve its duration, got {error}"
        );
    }

    #[tokio::test]
    async fn invocation_admission_caps_parallel_calls_and_excludes_sequential_calls() {
        let admission = Arc::new(Semaphore::new(MAX_PARALLEL_INVOKES as usize));
        let mut parallel = Vec::new();
        for _ in 0..MAX_PARALLEL_INVOKES {
            parallel.push(
                Arc::clone(&admission)
                    .acquire_many_owned(invocation_permit_count(ExecutionMode::Parallel))
                    .await
                    .unwrap(),
            );
        }

        assert!(
            tokio::time::timeout(
                Duration::from_millis(20),
                Arc::clone(&admission)
                    .acquire_many_owned(invocation_permit_count(ExecutionMode::Parallel)),
            )
            .await
            .is_err()
        );

        drop(parallel);
        let _sequential = tokio::time::timeout(
            Duration::from_secs(1),
            Arc::clone(&admission)
                .acquire_many_owned(invocation_permit_count(ExecutionMode::Sequential)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(admission.available_permits(), 0);
    }
}
