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
            .capability(ExtensionCapability::SessionControl)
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
