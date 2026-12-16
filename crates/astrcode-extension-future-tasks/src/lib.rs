//! First-party scheduled and one-time Future Tasks authored as a normal AstrCode extension.

mod db;
mod http_api;
mod schedule;
mod scheduler;
mod tool;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::{ExtensionToolDefinition, manifest},
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionConfig, ExtensionError,
        ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpRoute, ExtensionManifest,
        ExtensionStartContext, ExtensionStopContext, Registrar, WorkbenchAsset, WorkbenchPlacement,
        WorkbenchView,
    },
};

use crate::{
    db::FutureTaskDb,
    http_api::FutureTasksHttpHandler,
    scheduler::FutureTaskRuntime,
    tool::{FutureTaskToolHandler, future_task_tool_definition, future_task_tool_prompt},
};

pub(crate) const EXTENSION_ID: &str = "astrcode-future-tasks";
const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(FutureTasksExtension {
        runtime: Arc::new(FutureTaskRuntime::default()),
    })
}

pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    if config.is_empty() {
        Ok(())
    } else {
        Err(ExtensionError::invalid_input(
            "astrcode-future-tasks does not accept configuration fields",
            None,
        ))
    }
}

struct FutureTasksExtension {
    runtime: Arc<FutureTaskRuntime>,
}

#[async_trait::async_trait]
impl Extension for FutureTasksExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::InputDelivery)
            .capability(ExtensionCapability::AuthenticatedHttp)
            .build()
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let data_dir = ctx.paths().global_data_dir().ok_or_else(|| {
            ExtensionError::Internal("future tasks extension data directory is unavailable".into())
        })?;
        let db_path = data_dir.join("future_tasks.db");
        let db = tokio::task::spawn_blocking(move || FutureTaskDb::open(&db_path))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(ExtensionError::Internal)?;
        self.runtime
            .start(Arc::new(db), ctx.host().clone(), ctx.tasks().clone());
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.runtime.stop();
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        reg.tool(
            ExtensionToolDefinition::from_definition(future_task_tool_definition())
                .with_prompt(future_task_tool_prompt()),
            Arc::new(FutureTaskToolHandler {
                runtime: Arc::clone(&self.runtime),
            }),
        );

        let handler: Arc<dyn ExtensionHttpHandler> = Arc::new(FutureTasksHttpHandler {
            runtime: Arc::clone(&self.runtime),
        });
        for (method, path) in [
            (ExtensionHttpMethod::Get, "/overview"),
            (ExtensionHttpMethod::Get, "/tasks"),
            (ExtensionHttpMethod::Post, "/tasks"),
            (ExtensionHttpMethod::Patch, "/tasks/{id}"),
            (ExtensionHttpMethod::Delete, "/tasks/{id}"),
            (ExtensionHttpMethod::Post, "/tasks/{id}/run"),
            (ExtensionHttpMethod::Get, "/runs"),
        ] {
            reg.http_route(
                ExtensionHttpRoute::authenticated(method, path),
                Arc::clone(&handler),
            );
        }

        reg.workbench_view(
            WorkbenchView::webview("future-tasks", "Future Tasks", "/index.html")
                .icon("clock")
                .order(10)
                .placement(WorkbenchPlacement::PrimaryNav),
        );
        reg.workbench_asset(WorkbenchAsset::html("/index.html", UI_INDEX_HTML));
        reg.workbench_asset(WorkbenchAsset::js("/app.js", UI_APP_JS));
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use astrcode_extension_sdk::{
        WireErrorCode,
        extension::{
            ExtensionCapability, ExtensionHttpMethod, ExtensionHttpRequest, ExtensionHttpRoute,
            Registrar, StopReason,
            internal::{
                extension_call_context, extension_config, extension_paths, extension_start_context,
                extension_stop_context, extension_tasks,
            },
        },
        host::{
            HostError, HostOperation,
            internal::{HostInvoker, HostScope, extension_host},
        },
        testing::HttpContextBuilder,
        wire::session::HostSubmitTurnOutput,
    };
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct RootSessionInvoker {
        creates: AtomicUsize,
        submits: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl HostInvoker for RootSessionInvoker {
        async fn invoke(
            &self,
            operation: HostOperation,
            _input: Value,
        ) -> Result<Value, HostError> {
            match operation {
                HostOperation::SessionRootCreate => {
                    let id = self.creates.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(json!({ "session_id": format!("root-session-{id}") }))
                },
                HostOperation::SessionRootSubmitTurn => {
                    self.submits.fetch_add(1, Ordering::SeqCst);
                    serde_json::to_value(HostSubmitTurnOutput::Completed {
                        content: "done".to_owned(),
                        user_message_id: None,
                        assistant_message_id: None,
                    })
                    .map_err(|err| {
                        HostError::new(WireErrorCode::SerializationFailed, err.to_string())
                    })
                },
                other => Err(HostError::new(
                    WireErrorCode::InternalError,
                    format!("unexpected op: {}", other.wire_name()),
                )),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn start_scoped_manifest_can_create_and_submit_root_task_session() {
        let ext = extension();
        let manifest = ext.manifest();
        assert!(
            manifest
                .capabilities()
                .contains(&ExtensionCapability::InputDelivery),
            "future tasks runs root sessions from start-scoped background tasks and must declare \
             InputDelivery"
        );
        assert!(
            !manifest
                .capabilities()
                .contains(&ExtensionCapability::SessionControl),
            "future tasks does not use session-scoped SessionControl operations"
        );

        let store_dir = tempfile::tempdir().unwrap();
        let invoker = Arc::new(RootSessionInvoker {
            creates: AtomicUsize::new(0),
            submits: AtomicUsize::new(0),
        });
        let host = extension_host(
            invoker.clone(),
            HostScope::new(
                manifest.capabilities().iter().copied(),
                [
                    HostOperation::SessionRootCreate,
                    HostOperation::SessionRootSubmitTurn,
                ],
                false,
                false,
            ),
        );
        let tasks = extension_tasks(EXTENSION_ID);
        let call = extension_call_context(
            EXTENSION_ID,
            extension_paths(EXTENSION_ID, Some(store_dir.path()), None),
            host,
            CancellationToken::new(),
        );
        let start_ctx = extension_start_context(
            call,
            tasks.clone(),
            extension_config(EXTENSION_ID, Value::Null),
            None,
        );
        ext.start(start_ctx).await.unwrap();

        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar.finish(manifest).unwrap();
        let dispatch_http = |method: ExtensionHttpMethod,
                             route_path: &str,
                             req_path: String,
                             id: Option<&str>,
                             body: Value| {
            let handler = registrations
                .http_routes()
                .iter()
                .find(|entry| entry.route.method == method && entry.route.path == route_path)
                .unwrap()
                .handler
                .clone();
            let mut path_params = BTreeMap::new();
            if let Some(id) = id {
                path_params.insert("id".to_owned(), id.to_owned());
            }
            let ctx = HttpContextBuilder::new(
                EXTENSION_ID,
                ExtensionHttpRoute::authenticated(method, route_path),
                ExtensionHttpRequest {
                    method,
                    path: req_path,
                    path_params,
                    query: None,
                    body,
                },
            )
            .build();
            async move { handler.handle(ctx).await.unwrap() }
        };

        let created = dispatch_http(
            ExtensionHttpMethod::Post,
            "/tasks",
            "/tasks".to_owned(),
            None,
            json!({
                "name": "Daily check",
                "prompt": "Check CI status",
                "workingDir": "/repo",
                "runOnce": false,
                "cronExpr": "0 10 * * *",
                "timezone": "UTC",
                "enabled": true
            }),
        )
        .await;
        assert_eq!(created.status, 201);
        let task_id = created.body["task"]["id"].as_str().unwrap().to_owned();

        let triggered = dispatch_http(
            ExtensionHttpMethod::Post,
            "/tasks/{id}/run",
            format!("/tasks/{task_id}/run"),
            Some(&task_id),
            Value::Null,
        )
        .await;
        assert_eq!(triggered.status, 202);
        let run_id = triggered.body["run"]["id"].as_str().unwrap().to_owned();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let final_run = loop {
            let res = dispatch_http(
                ExtensionHttpMethod::Get,
                "/runs",
                "/runs".to_owned(),
                None,
                Value::Null,
            )
            .await;
            let run = res.body["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == run_id)
                .cloned()
                .unwrap();
            if run["status"] != "running" {
                break run;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for future task run to finish"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert_eq!(final_run["status"], "completed", "{final_run}");
        assert_eq!(final_run["sessionId"], "root-session-1");
        assert!(final_run.get("error").is_none());
        assert_eq!(invoker.creates.load(Ordering::SeqCst), 1);
        assert_eq!(invoker.submits.load(Ordering::SeqCst), 1);

        ext.stop(extension_stop_context(StopReason::Shutdown))
            .await
            .unwrap();
        tasks.cancellation().cancel();
    }
}
