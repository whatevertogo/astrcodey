//! First-party scheduled and manual session automations authored as a normal AstrCode extension.

mod cron;
mod db;
mod http_api;
mod scheduler;

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::manifest,
    extension::{
        Extension, ExtensionCall, ExtensionCapability, ExtensionConfig, ExtensionError,
        ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpRoute, ExtensionManifest,
        ExtensionStartContext, ExtensionStopContext, Registrar, WorkbenchAsset, WorkbenchPlacement,
        WorkbenchView,
    },
};

use crate::{db::AutomationDb, http_api::AutomationHttpHandler, scheduler::AutomationRuntime};

const EXTENSION_ID: &str = "astrcode-automation";
const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(AutomationExtension {
        runtime: Arc::new(AutomationRuntime::default()),
    })
}

pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    if config.is_empty() {
        Ok(())
    } else {
        Err(ExtensionError::invalid_input(
            "astrcode-automation does not accept configuration fields",
            None,
        ))
    }
}

struct AutomationExtension {
    runtime: Arc<AutomationRuntime>,
}

#[async_trait::async_trait]
impl Extension for AutomationExtension {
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
            ExtensionError::Internal("automation extension data directory is unavailable".into())
        })?;
        let db_path = data_dir.join("automation.db");
        let db = tokio::task::spawn_blocking(move || AutomationDb::open(&db_path))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(ExtensionError::Internal)?;
        self.runtime
            .start(Arc::new(db), ctx.host().clone(), ctx.tasks().clone())?;
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        self.runtime.stop();
        Ok(())
    }

    fn register(&self, reg: &mut Registrar) {
        let handler: Arc<dyn ExtensionHttpHandler> = Arc::new(AutomationHttpHandler {
            runtime: Arc::clone(&self.runtime),
        });
        for (method, path) in [
            (ExtensionHttpMethod::Get, "/overview"),
            (ExtensionHttpMethod::Get, "/rules"),
            (ExtensionHttpMethod::Post, "/rules"),
            (ExtensionHttpMethod::Patch, "/rules/{id}"),
            (ExtensionHttpMethod::Delete, "/rules/{id}"),
            (ExtensionHttpMethod::Post, "/rules/{id}/run"),
            (ExtensionHttpMethod::Get, "/runs"),
        ] {
            reg.http_route(
                ExtensionHttpRoute::authenticated(method, path),
                Arc::clone(&handler),
            );
        }

        reg.workbench_view(
            WorkbenchView::webview("automations", "Automations", "/index.html")
                .icon("clock")
                .order(10)
                .placement(WorkbenchPlacement::PrimaryNav),
        );
        reg.workbench_asset(WorkbenchAsset::html("/index.html", UI_INDEX_HTML));
        reg.workbench_asset(WorkbenchAsset::js("/app.js", UI_APP_JS));
    }
}
