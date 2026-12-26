//! Host-side S5R 3.0 process session.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
        ClientWsTransport, ConfigUpdateRequest, ConfigUpdateResponse, ConfigViewRequest,
        ConfigViewResponse, ErrorPayload, FeatureName, FrameTransport, HandlerId, HandlerResult,
        PeerInfo, StdioFrameTransport, WsClientConfig, connect_ws,
        protocol::{
            CAP_CONFIG_UPDATE, CAP_CONFIG_VIEW, CAP_HANDLER_INVOKE, CAP_RUNTIME_PING, S5R_STACK,
        },
    },
};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::{process::Command, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::session_support::{
    ActiveInvokeContext, HostInvokeState, StderrTaskGuard, current_call_chain_depth, drain_stderr,
    prepare_host_invoke, with_call_chain_depth,
};
use crate::{
    extension_manifest::{registration_from_s5r_manifest, validate_registration_features},
    host_router::{HostRouter, InvokeContext, supported_operation_catalog},
    process_supervision::{SupervisedChild, SupervisedCommand},
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const CONFIG_HOOK_TIMEOUT: Duration = Duration::from_secs(10);
const PROCESS_TERMINATION_GRACE: Duration = Duration::from_secs(2);
const WS_PING_INTERVAL: Duration = Duration::from_secs(30);
const MAX_PARALLEL_INVOKES: u32 = 8;

struct InvokeContextGuard<'a> {
    id: String,
    contexts: &'a RwLock<HashMap<String, ActiveInvokeContext>>,
}

impl<'a> InvokeContextGuard<'a> {
    fn insert(
        id: String,
        entry: ActiveInvokeContext,
        contexts: &'a RwLock<HashMap<String, ActiveInvokeContext>>,
    ) -> Self {
        contexts.write().insert(id.clone(), entry);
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

#[async_trait::async_trait]
impl PeerInvokeHandler for V3HostInvokeHandler {
    async fn invoke(&self, invocation: InboundInvoke) -> Result<InvocationResponse, ErrorPayload> {
        let request = invocation.request;
        let (call_depth, context) = prepare_host_invoke(
            &self.state,
            &request.operation,
            request.parent_invoke_id.as_deref(),
            &invocation.cancellation,
        )?;
        if request.stream {
            let stream = with_call_chain_depth(
                call_depth,
                self.state
                    .router
                    .invoke_event_stream(&request.operation, request.input, &context),
            )
            .await?;
            return Ok(InvocationResponse::Stream(stream));
        }
        let output = with_call_chain_depth(
            call_depth,
            self.state
                .router
                .invoke(&request.operation, request.input, &context),
        )
        .await?;
        Ok(InvocationResponse::Unary(output))
    }
}

enum SessionResources {
    Subprocess {
        child: Box<SupervisedChild>,
        stderr_task: JoinHandle<()>,
    },
    Remote {
        transport: Arc<ClientWsTransport>,
        keepalive_task: Option<JoinHandle<()>>,
    },
}

impl SessionResources {
    fn abort_background_tasks(&mut self) {
        match self {
            Self::Subprocess { stderr_task, .. } => stderr_task.abort(),
            Self::Remote { keepalive_task, .. } => {
                if let Some(task) = keepalive_task.take() {
                    task.abort();
                }
            },
        }
    }

    async fn shutdown(self, allow_voluntary_exit: bool) {
        match self {
            Self::Subprocess {
                mut child,
                stderr_task,
            } => {
                // stdin 随 peer/driver 结束而关闭;正常关停时先给 worker 一个窗口自愿退出
                // (运行其 shutdown 钩子),超时后再 terminate 整个进程树。
                let voluntary_exit = allow_voluntary_exit
                    && matches!(
                        tokio::time::timeout(PROCESS_TERMINATION_GRACE, child.wait()).await,
                        Ok(Ok(_))
                    );
                if !voluntary_exit
                    && let Err(error) = child.terminate(PROCESS_TERMINATION_GRACE).await
                {
                    tracing::warn!(%error, "failed to terminate S5R 3.0 process tree");
                }
                let mut stderr_task = StderrTaskGuard::new(Some(stderr_task));
                stderr_task.wait().await;
            },
            Self::Remote {
                transport,
                keepalive_task,
            } => {
                if let Some(mut task) = keepalive_task {
                    match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
                        Ok(Ok(())) => {},
                        Ok(Err(error)) if !error.is_cancelled() => {
                            tracing::warn!(%error, "S5R remote keepalive task failed");
                        },
                        Ok(Err(_)) => {},
                        Err(_) => {
                            task.abort();
                            let _ = task.await;
                        },
                    }
                }
                transport.close().await;
            },
        }
    }
}

enum SessionState {
    Initialized {
        peer: Peer<Arc<dyn FrameTransport>, HostInitialized>,
        resources: SessionResources,
    },
    Activating {
        resources: SessionResources,
    },
    Active {
        handle: PeerHandle,
        driver_task: JoinHandle<Result<(), astrcode_s5r_runtime::PeerError>>,
        resources: SessionResources,
    },
    Stopped,
}

/// One S5R 3.0 extension generation (local subprocess or remote WebSocket).
pub(crate) struct S5rV3Session {
    state: Mutex<SessionState>,
    driver_shutdown: CancellationToken,
    failure: tokio::sync::watch::Sender<Option<String>>,
    negotiated_features: BTreeSet<FeatureName>,
    host_invoke: Arc<HostInvokeState>,
    admission: Arc<tokio::sync::Semaphore>,
    config_view_unsupported: AtomicBool,
    config_update_unsupported: AtomicBool,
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
        let stdin = child
            .take_stdin()
            .and_then(crate::process_supervision::ChildInput::into_pipe)
            .ok_or("S5R 3.0 child missing stdin")?;
        let stdout = child
            .take_stdout()
            .and_then(crate::process_supervision::ChildOutput::into_stdout)
            .ok_or("S5R 3.0 child missing stdout")?;
        let stderr = child.take_stderr().ok_or("S5R 3.0 child missing stderr")?;
        let stderr_task = tokio::spawn(drain_stderr(stderr, extension_id.to_owned()));

        let transport: Arc<dyn FrameTransport> = Arc::new(StdioFrameTransport::new(stdin, stdout));
        let resources = SessionResources::Subprocess {
            child: Box::new(child),
            stderr_task,
        };
        Self::initialize_peer(transport, resources, extension_id, router).await
    }

    pub(crate) async fn connect_ws(
        config: &WsClientConfig,
        extension_id: &str,
        router: Arc<HostRouter>,
    ) -> Result<Arc<Self>, String> {
        let ws = connect_ws(config)
            .await
            .map_err(|error| format!("connect S5R 3.0 remote extension: {error}"))?;
        let ws = Arc::new(ws);
        let transport: Arc<dyn FrameTransport> = Arc::clone(&ws) as Arc<dyn FrameTransport>;
        let resources = SessionResources::Remote {
            transport: ws,
            keepalive_task: None,
        };
        Self::initialize_peer(transport, resources, extension_id, router).await
    }

    async fn initialize_peer(
        transport: Arc<dyn FrameTransport>,
        resources: SessionResources,
        extension_id: &str,
        router: Arc<HostRouter>,
    ) -> Result<Arc<Self>, String> {
        let peer = Peer::new(
            transport,
            PeerInfo {
                name: "astrcode-host".into(),
                version: Some(S5R_STACK.into()),
            },
        );
        let features = BTreeSet::from([
            FeatureName::nested_invoke_v1(),
            FeatureName::extension_services_v1(),
            FeatureName::model_stream_v1(),
            FeatureName::config_api_v1(),
            FeatureName::provider_rewrite_v1(),
        ]);
        let mut initialization = HostInitialization::new("initialize-1", extension_id);
        initialization.supported_features = features;
        // 仅 nested_invoke_v1 是所有 worker 的硬依赖（invoke context 经
        // parent_invoke_id 解析）。model stream 在调用时校验；扩展 manifest
        // 特性在握手完成后、发布注册前校验。
        initialization.required_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
        initialization.host_operations = supported_operation_catalog();
        let (peer, worker_peer, worker_manifest) =
            match tokio::time::timeout(INITIALIZE_TIMEOUT, peer.initialize(initialization)).await {
                Ok(Ok(peer)) => peer,
                Ok(Err(error)) => {
                    resources.shutdown(false).await;
                    return Err(format!("S5R 3.0 initialize: {error}"));
                },
                Err(_) => {
                    resources.shutdown(false).await;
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
                // Drop `peer` before cleanup so pipes/sockets close promptly.
                drop(peer);
                resources.shutdown(false).await;
                return Err(error);
            },
        };
        let host_invoke = Arc::new(HostInvokeState {
            router,
            registration,
            invoke_contexts: RwLock::new(HashMap::new()),
            detached_invoke_context: RwLock::new(None),
        });
        let driver_shutdown = CancellationToken::new();

        Ok(Arc::new(Self {
            state: Mutex::new(SessionState::Initialized { peer, resources }),
            driver_shutdown,
            failure: tokio::sync::watch::channel(None).0,
            negotiated_features,
            host_invoke,
            admission: Arc::new(tokio::sync::Semaphore::new(MAX_PARALLEL_INVOKES as usize)),
            config_view_unsupported: AtomicBool::new(false),
            config_update_unsupported: AtomicBool::new(false),
        }))
    }

    pub(crate) fn runtime_failure(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.failure.subscribe()
    }

    pub(crate) fn supports_config_api(&self) -> bool {
        self.negotiated_features
            .contains(&FeatureName::config_api_v1())
    }

    pub(crate) fn may_support_config_view(&self) -> bool {
        !self.config_view_unsupported.load(Ordering::Acquire)
    }

    pub(crate) fn mark_config_view_unsupported(&self) {
        self.config_view_unsupported.store(true, Ordering::Release);
    }

    pub(crate) fn may_support_config_update(&self) -> bool {
        !self.config_update_unsupported.load(Ordering::Acquire)
    }

    pub(crate) fn mark_config_update_unsupported(&self) {
        self.config_update_unsupported
            .store(true, Ordering::Release);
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
        let peer = {
            let mut state = self.state.lock();
            match std::mem::replace(&mut *state, SessionState::Stopped) {
                SessionState::Initialized { peer, resources } => {
                    *state = SessionState::Activating { resources };
                    peer
                },
                other => {
                    *state = other;
                    return Err(ExtensionError::Internal(
                        "S5R 3.0 session is not awaiting activation".into(),
                    ));
                },
            }
        };
        let active_peer =
            match tokio::time::timeout(ACTIVATE_TIMEOUT, peer.activate("activate-1", config)).await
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

        let mut state = self.state.lock();
        if self.driver_shutdown.is_cancelled() {
            drop(active_peer);
            return Err(self.draining_error());
        }
        let mut resources = match std::mem::replace(&mut *state, SessionState::Stopped) {
            SessionState::Activating { resources } => resources,
            other => {
                *state = other;
                drop(active_peer);
                return Err(self.draining_error());
            },
        };
        let (handle, driver) = active_peer.into_runtime();
        let host_state = Arc::clone(&self.host_invoke);
        let shutdown = self.driver_shutdown.clone();
        let failure = self.failure.clone();
        if let SessionResources::Remote {
            transport,
            keepalive_task,
        } = &mut resources
        {
            *keepalive_task = Some(spawn_ws_keepalive(
                Arc::clone(transport),
                shutdown.clone(),
                self.host_invoke.registration.extension_id.clone(),
            ));
        }
        let driver_task = tokio::spawn(async move {
            let result = driver
                .run_until(
                    Arc::new(V3HostInvokeHandler { state: host_state }),
                    shutdown.clone(),
                )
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
        *state = SessionState::Active {
            handle,
            driver_task,
            resources,
        };
        Ok(())
    }

    fn active_handle(&self) -> Result<PeerHandle, ExtensionError> {
        match &*self.state.lock() {
            SessionState::Active { handle, .. } => Ok(handle.clone()),
            _ => Err(ExtensionError::Internal(
                "S5R 3.0 session is not active".into(),
            )),
        }
    }

    async fn invoke_config_hook<Req, Resp>(
        &self,
        capability: &str,
        request: Req,
        request_label: &str,
        response_label: &str,
    ) -> Result<Resp, ExtensionError>
    where
        Req: serde::Serialize,
        Resp: serde::de::DeserializeOwned,
    {
        let handle = self.active_handle()?;
        let input = serde_json::to_value(request).map_err(|error| {
            ExtensionError::Internal(format!("serialize {request_label}: {error}"))
        })?;
        let output = run_with_cancellation(
            handle.invoke(capability, input),
            None,
            Some(&self.driver_shutdown),
            Some(CONFIG_HOOK_TIMEOUT),
        )
        .await
        .map_err(map_config_hook_error)?;
        serde_json::from_value(output)
            .map_err(|error| ExtensionError::Internal(format!("parse {response_label}: {error}")))
    }

    pub(crate) async fn ping(&self) -> Result<(), ExtensionError> {
        let handle = self.active_handle()?;
        let output = run_with_cancellation(
            handle.invoke(CAP_RUNTIME_PING, Value::Null),
            None,
            Some(&self.driver_shutdown),
            Some(PING_TIMEOUT),
        )
        .await?;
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
        let response: ConfigViewResponse = self
            .invoke_config_hook(
                CAP_CONFIG_VIEW,
                ConfigViewRequest {
                    raw: raw.clone(),
                    enabled,
                },
                "config view request",
                "ConfigViewResponse",
            )
            .await?;
        Ok(response.view)
    }

    pub(crate) async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Result<ExtensionConfigUpdate, ExtensionError> {
        let response: ConfigUpdateResponse = self
            .invoke_config_hook(
                CAP_CONFIG_UPDATE,
                ConfigUpdateRequest {
                    current: current.clone(),
                    patch: patch.clone(),
                    currently_enabled,
                },
                "config update request",
                "ConfigUpdateResponse",
            )
            .await?;
        *current = response.updated;
        Ok(ExtensionConfigUpdate {
            enabled: response.enabled,
            warning: response.warning,
        })
    }

    pub(crate) async fn invoke_sequential(
        &self,
        handler_id: &HandlerId,
        event: Value,
        invoke_context: &InvokeContext,
        timeout: Duration,
    ) -> Result<HandlerResult, ExtensionError> {
        self.invoke_handler(
            handler_id,
            event,
            invoke_context,
            ExecutionMode::Sequential,
            Some(timeout),
        )
        .await
    }

    async fn acquire_admission(
        &self,
        permits: u32,
        cancellation: Option<&CancellationToken>,
        extension_cancellation: Option<&CancellationToken>,
        timeout: Option<Duration>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, ExtensionError> {
        if self.driver_shutdown.is_cancelled() {
            return Err(self.draining_error());
        }
        if cancellation.is_some_and(CancellationToken::is_cancelled)
            || extension_cancellation.is_some_and(CancellationToken::is_cancelled)
        {
            return Err(ExtensionError::Cancelled);
        }
        let acquire = async {
            tokio::select! {
                biased;
                () = self.driver_shutdown.cancelled() => Err(self.draining_error()),
                () = wait_cancelled(cancellation, extension_cancellation) => {
                    Err(ExtensionError::Cancelled)
                },
                permit = Arc::clone(&self.admission).acquire_many_owned(permits) => {
                    permit.map_err(|_| self.draining_error())
                },
            }
        };
        if let Some(timeout) = timeout {
            tokio::time::timeout(timeout, acquire).await.map_err(|_| {
                ExtensionError::Timeout(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX))
            })?
        } else {
            acquire.await
        }
    }

    pub(crate) async fn invoke_handler(
        &self,
        handler_id: &HandlerId,
        event: Value,
        invoke_context: &InvokeContext,
        execution_mode: ExecutionMode,
        timeout: Option<Duration>,
    ) -> Result<HandlerResult, ExtensionError> {
        let extension_cancellation = invoke_context
            .tasks
            .as_ref()
            .map(astrcode_extension_sdk::extension::ExtensionTasks::cancellation);
        let permits = invocation_permit_count(execution_mode);
        let started = tokio::time::Instant::now();
        let _permit = self
            .acquire_admission(
                permits,
                invoke_context.cancel_token.as_ref(),
                extension_cancellation.as_ref(),
                timeout,
            )
            .await?;
        let remaining_timeout = timeout.map(|total| total.saturating_sub(started.elapsed()));
        let handle = self.active_handle()?;
        let request_id = handle.allocate_request_id();
        let _context = InvokeContextGuard::insert(
            request_id.clone(),
            ActiveInvokeContext {
                context: invoke_context.clone(),
                depth: current_call_chain_depth(),
            },
            &self.host_invoke.invoke_contexts,
        );
        let mut payload = serde_json::Map::with_capacity(2);
        payload.insert(
            "handler_id".into(),
            Value::String(handler_id.as_str().to_owned()),
        );
        payload.insert("event".into(), event);
        let invoke = handle.invoke_with_id(request_id, CAP_HANDLER_INVOKE, Value::Object(payload));
        let output = run_with_cancellation(
            invoke,
            invoke_context.cancel_token.as_ref(),
            extension_cancellation.as_ref(),
            remaining_timeout,
        )
        .await
        .map_err(|error| match (error, timeout) {
            (ExtensionError::Timeout(_), Some(total)) => {
                ExtensionError::Timeout(u64::try_from(total.as_millis()).unwrap_or(u64::MAX))
            },
            (other, _) => other,
        })?;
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
        let previous = std::mem::replace(&mut *self.state.lock(), SessionState::Stopped);
        let resources = match previous {
            SessionState::Initialized { peer, resources } => {
                drop(peer);
                resources
            },
            SessionState::Activating { resources } => resources,
            SessionState::Active {
                handle,
                mut driver_task,
                resources,
            } => {
                drop(handle);
                match tokio::time::timeout(Duration::from_secs(2), &mut driver_task).await {
                    Ok(Ok(Err(error))) => {
                        tracing::debug!(%error, "S5R 3.0 peer driver stopped");
                    },
                    Ok(Err(error)) if !error.is_cancelled() => {
                        tracing::warn!(%error, "S5R 3.0 peer driver task failed");
                    },
                    Err(_) => {
                        tracing::warn!(
                            "S5R 3.0 peer driver did not stop within reap timeout; aborting \
                             driver task"
                        );
                        driver_task.abort();
                        let _ = driver_task.await;
                    },
                    _ => {},
                }
                resources
            },
            SessionState::Stopped => return,
        };
        resources.shutdown(true).await;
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
        self.admission.close();
        self.driver_shutdown.cancel();
        let previous = std::mem::replace(&mut *self.state.lock(), SessionState::Stopped);
        match previous {
            SessionState::Initialized {
                peer,
                mut resources,
            } => {
                drop(peer);
                resources.abort_background_tasks();
            },
            SessionState::Activating { mut resources } => {
                resources.abort_background_tasks();
            },
            SessionState::Active {
                handle,
                driver_task,
                mut resources,
            } => {
                drop(handle);
                driver_task.abort();
                resources.abort_background_tasks();
            },
            SessionState::Stopped => {},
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

fn spawn_ws_keepalive(
    transport: Arc<ClientWsTransport>,
    shutdown: CancellationToken,
    extension_id: String,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(WS_PING_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        let mut pending_ping_baseline: Option<u64> = None;

        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    let latest = transport.inbound_activity_count();
                    if let Some(baseline) = pending_ping_baseline
                        && latest <= baseline
                    {
                        tracing::warn!(
                            %extension_id,
                            "remote S5R WebSocket keepalive timed out; closing stale connection"
                        );
                        transport.close().await;
                        break;
                    }
                    pending_ping_baseline = Some(latest);
                    if let Err(error) = transport.send_ping().await {
                        tracing::warn!(
                            %extension_id,
                            %error,
                            "remote S5R WebSocket keepalive ping failed; closing connection"
                        );
                        transport.close().await;
                        break;
                    }
                },
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use astrcode_extension_sdk::wire::WireErrorCode;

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
}
