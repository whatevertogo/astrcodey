//! WebSocket server entrypoint for remote S5R 3.0 extensions.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use astrcode_extension_sdk::{extension::Extension, wire::WireErrorCode};
use astrcode_s5r_runtime::wire::{WsAcceptConfig, accept_ws, protocol::ErrorPayload};
use tokio::{net::TcpListener, sync::Semaphore, task::JoinSet};
use tokio_util::sync::CancellationToken;

use crate::dispatch::run_transport_until;

const DEFAULT_MAX_CONNECTIONS: usize = 4;
const CONNECTION_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Configuration for [`serve_ws`] and [`serve_ws_listener`].
#[derive(Debug, Clone)]
pub struct WsServerOptions {
    /// Inbound WebSocket upgrade validation settings (path, Bearer auth, handshake timeout).
    pub accept: WsAcceptConfig,
    /// Maximum concurrent host connections accepted at once (default: `4`).
    pub max_connections: usize,
}

impl Default for WsServerOptions {
    fn default() -> Self {
        Self {
            accept: WsAcceptConfig::default(),
            max_connections: DEFAULT_MAX_CONNECTIONS,
        }
    }
}

impl WsServerOptions {
    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.accept.path = path.into();
        self
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.accept.bearer_token = Some(token.into());
        self
    }

    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = max_connections;
        self
    }

    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.accept.handshake_timeout = timeout;
        self
    }
}

/// Binds a TCP listener at `bind_addr` and serves S5R 3.0 extensions over WebSocket until
/// `shutdown` is cancelled.
pub async fn serve_ws<F, E>(
    bind_addr: SocketAddr,
    options: WsServerOptions,
    shutdown: CancellationToken,
    make_extension: F,
) -> Result<(), ErrorPayload>
where
    F: Fn() -> E + Send + Sync + 'static,
    E: Extension + 'static,
{
    let listener = TcpListener::bind(bind_addr).await.map_err(|error| {
        ErrorPayload::new(
            WireErrorCode::Transport,
            format!("bind S5R WebSocket listener on {bind_addr}: {error}"),
        )
    })?;
    serve_ws_listener(listener, options, shutdown, make_extension).await
}

/// Serves S5R 3.0 extensions over WebSocket on an already-bound [`TcpListener`] until `shutdown`
/// is cancelled.
///
/// Each accepted connection invokes `make_extension` to obtain an isolated [`Extension`] instance
/// with its own `Initialize -> Activate -> stop(Shutdown)` lifecycle. Share cross-connection state
/// (such as connection pools) via `Arc` captured inside the closure.
pub async fn serve_ws_listener<F, E>(
    listener: TcpListener,
    options: WsServerOptions,
    shutdown: CancellationToken,
    make_extension: F,
) -> Result<(), ErrorPayload>
where
    F: Fn() -> E + Send + Sync + 'static,
    E: Extension + 'static,
{
    if options.max_connections == 0 {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "WsServerOptions.max_connections must be at least 1",
        ));
    }
    let accept_config = Arc::new(options.accept);
    let make_extension = Arc::new(make_extension);
    let permits = Arc::new(Semaphore::new(options.max_connections));
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            Some(joined) = connections.join_next(), if !connections.is_empty() => {
                if let Err(error) = joined {
                    tracing::warn!(%error, "S5R WebSocket worker task panicked");
                }
            },
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::warn!(%error, "S5R WebSocket listener accept failed");
                        continue;
                    },
                };
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    tracing::warn!(
                        %peer_addr,
                        max_connections = options.max_connections,
                        "rejecting S5R WebSocket connection: max_connections reached"
                    );
                    drop(stream);
                    continue;
                };
                let accept_config = Arc::clone(&accept_config);
                let make_extension = Arc::clone(&make_extension);
                let conn_shutdown = shutdown.child_token();
                connections.spawn(async move {
                    let _permit = permit;
                    let transport = match tokio::select! {
                        biased;
                        () = conn_shutdown.cancelled() => return,
                        result = accept_ws(stream, &accept_config) => result,
                    } {
                        Ok(transport) => Arc::new(transport),
                        Err(error) => {
                            tracing::warn!(
                                %peer_addr,
                                %error,
                                "S5R WebSocket upgrade failed"
                            );
                            return;
                        },
                    };
                    let extension = make_extension();
                    let result = run_transport_until(
                        Arc::clone(&transport),
                        extension,
                        conn_shutdown,
                    )
                    .await;
                    transport.close().await;
                    if let Err(error) = result {
                        tracing::warn!(
                            %peer_addr,
                            code = %error.code,
                            message = %error.message,
                            "S5R WebSocket connection ended with error"
                        );
                    }
                });
            },
        }
    }

    // Wait briefly so active connections finish `Extension::stop(Shutdown)` cleanly.
    let drain = async {
        while let Some(joined) = connections.join_next().await {
            if let Err(error) = joined {
                tracing::warn!(%error, "S5R WebSocket worker task failed during shutdown");
            }
        }
    };
    if tokio::time::timeout(CONNECTION_SHUTDOWN_GRACE, drain)
        .await
        .is_err()
    {
        tracing::warn!("S5R WebSocket server shutdown timed out; aborting remaining connections");
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use astrcode_extension_sdk::{
        builder::{manifest, tool, tool_handler},
        extension::{
            Extension, ExtensionError, ExtensionManifest, ExtensionStopContext, Registrar,
        },
        tool::{ToolPlan, ToolResult},
    };
    use astrcode_s5r_runtime::{
        HostInitialization, Peer,
        wire::{
            FeatureName, PeerInfo, WsClientConfig, connect_ws,
            protocol::{CAP_HANDLER_INVOKE, CAP_RUNTIME_PING},
        },
    };

    use super::*;

    struct CounterExtension {
        stops: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Extension for CounterExtension {
        fn manifest(&self) -> ExtensionManifest {
            manifest("ws-demo").version("0.1.0").build()
        }

        fn register(&self, reg: &mut Registrar) {
            reg.tool(
                tool("ping")
                    .description("Return pong")
                    .parameters(serde_json::json!({ "type": "object" }))
                    .build(),
                tool_handler(
                    |_ctx| async { Ok(ToolPlan::default()) },
                    |_ctx| async { Ok(ToolResult::success("pong")) },
                ),
            );
        }

        async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn serve_ws_listener_handles_reconnects_auth_and_graceful_shutdown() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let stops = Arc::new(AtomicUsize::new(0));
        let stops_for_server = Arc::clone(&stops);

        let server_task = tokio::spawn(serve_ws_listener(
            listener,
            WsServerOptions::default()
                .with_path("/s5r")
                .with_bearer_token("secret-key"),
            shutdown.clone(),
            move || CounterExtension {
                stops: Arc::clone(&stops_for_server),
            },
        ));

        let url = format!("ws://{addr}/s5r");

        // Connect twice sequentially to verify factory lifecycle across reconnects.
        for _ in 0..2 {
            let transport = Arc::new(
                connect_ws(&WsClientConfig {
                    url: url.clone(),
                    headers: BTreeMap::from([("Authorization".into(), "Bearer secret-key".into())]),
                    connect_timeout: Duration::from_secs(5),
                })
                .await
                .expect("connect to ws worker"),
            );

            let mut init = HostInitialization::new("init-1", "ws-demo");
            init.supported_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);
            init.required_features = BTreeSet::from([FeatureName::nested_invoke_v1()]);

            let (peer, worker_peer, _manifest) = Peer::new(
                Arc::clone(&transport),
                PeerInfo {
                    name: "test-host".into(),
                    version: Some("3.0".into()),
                },
            )
            .initialize(init)
            .await
            .expect("initialize");
            assert_eq!(worker_peer.name, "ws-demo");

            let ready = peer
                .activate("act-1", serde_json::json!({}))
                .await
                .expect("activate");
            let (handle, driver) = ready.into_runtime();
            let driver_shutdown = CancellationToken::new();
            let driver_task =
                tokio::spawn(driver.run_until(Arc::new(NoopHostHandler), driver_shutdown.clone()));

            let ping = handle
                .invoke(CAP_RUNTIME_PING, serde_json::Value::Null)
                .await
                .expect("ping");
            assert_eq!(ping, serde_json::json!({ "ok": true }));

            let invoke = handle
                .invoke(
                    CAP_HANDLER_INVOKE,
                    serde_json::json!({
                        "handler_id": "ws-demo:tool:ping",
                        "event": {
                            "phase": "execute",
                            "arguments": {},
                            "scope": {
                                "session_id": "s-1",
                                "working_dir": "/tmp"
                            }
                        }
                    }),
                )
                .await
                .expect("invoke ping tool");
            assert_eq!(invoke["effect"], "tool_outcome");
            assert_eq!(invoke["data"]["content"], "pong");

            driver_shutdown.cancel();
            let _ = driver_task.await;
            transport.close().await;
        }

        shutdown.cancel();
        server_task.await.unwrap().expect("clean server shutdown");
        assert_eq!(stops.load(Ordering::SeqCst), 2);
    }

    struct NoopHostHandler;

    #[async_trait::async_trait]
    impl astrcode_s5r_runtime::PeerInvokeHandler for NoopHostHandler {
        async fn invoke(
            &self,
            _invocation: astrcode_s5r_runtime::InboundInvoke,
        ) -> Result<astrcode_s5r_runtime::InvocationResponse, ErrorPayload> {
            Err(ErrorPayload::new(
                WireErrorCode::UnknownCapability,
                "not implemented in test",
            ))
        }
    }
}
