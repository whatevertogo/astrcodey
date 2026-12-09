//! Authenticated HTTP API for the `astrcode-automation` workbench console.

use std::sync::Arc;

use astrcode_extension_sdk::extension::{
    ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse, HttpContext,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    db::{CreateRuleInput, UpdateRuleInput},
    scheduler::AutomationRuntime,
};

pub(crate) struct AutomationHttpHandler {
    pub runtime: Arc<AutomationRuntime>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for AutomationHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        let req = ctx.request();
        match (req.method, req.path.as_str()) {
            (ExtensionHttpMethod::Get, "/overview") => self.handle_overview().await,
            (ExtensionHttpMethod::Get, "/rules") => self.handle_list_rules().await,
            (ExtensionHttpMethod::Post, "/rules") => {
                self.handle_create_rule(req.body.clone()).await
            },
            (ExtensionHttpMethod::Get, "/runs") => self.handle_list_runs().await,
            (ExtensionHttpMethod::Patch, path) if path.starts_with("/rules/") => {
                let id = req
                    .path_params
                    .get("id")
                    .map(String::as_str)
                    .unwrap_or_else(|| path.trim_start_matches("/rules/"));
                self.handle_update_rule(id, req.body.clone()).await
            },
            (ExtensionHttpMethod::Delete, path) if path.starts_with("/rules/") => {
                let id = req
                    .path_params
                    .get("id")
                    .map(String::as_str)
                    .unwrap_or_else(|| path.trim_start_matches("/rules/"));
                self.handle_delete_rule(id).await
            },
            (ExtensionHttpMethod::Post, path)
                if path.starts_with("/rules/") && path.ends_with("/run") =>
            {
                let id = req
                    .path_params
                    .get("id")
                    .map(String::as_str)
                    .unwrap_or_else(|| path.trim_start_matches("/rules/").trim_end_matches("/run"));
                self.handle_run_now(id).await
            },
            _ => Ok(ExtensionHttpResponse::error(
                404,
                "not_found",
                format!("unknown automation route: {:?} {}", req.method, req.path),
            )),
        }
    }
}

impl AutomationHttpHandler {
    async fn handle_overview(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.runtime.db()?;
        let (rules, runs) = tokio::task::spawn_blocking(move || {
            let rules = db.list_rules()?;
            let runs = db.list_runs(30)?;
            Ok::<_, String>((rules, runs))
        })
        .await
        .map_err(|err| ExtensionError::Internal(err.to_string()))?
        .map_err(ExtensionError::Internal)?;
        Ok(ExtensionHttpResponse::json(
            200,
            json!({ "rules": rules, "runs": runs }),
        ))
    }

    async fn handle_list_rules(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.runtime.db()?;
        let rules = tokio::task::spawn_blocking(move || db.list_rules())
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(ExtensionError::Internal)?;
        Ok(ExtensionHttpResponse::json(200, json!({ "rules": rules })))
    }

    async fn handle_list_runs(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.runtime.db()?;
        let runs = tokio::task::spawn_blocking(move || db.list_runs(50))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(ExtensionError::Internal)?;
        Ok(ExtensionHttpResponse::json(200, json!({ "runs": runs })))
    }

    async fn handle_create_rule(
        &self,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Body {
            name: String,
            cron_expr: String,
            working_dir: String,
            prompt: String,
            #[serde(default)]
            model_preference: Option<String>,
            #[serde(default = "default_true")]
            enabled: bool,
        }
        fn default_true() -> bool {
            true
        }

        let parsed: Body = match serde_json::from_value(body) {
            Ok(v) => v,
            Err(err) => {
                return Ok(ExtensionHttpResponse::error(
                    400,
                    "invalid_request",
                    err.to_string(),
                ));
            },
        };
        let name = parsed.name.trim().to_owned();
        let cron_expr = parsed.cron_expr.trim().to_owned();
        let working_dir = parsed.working_dir.trim().to_owned();
        let prompt = parsed.prompt.trim().to_owned();
        if name.is_empty() || working_dir.is_empty() || prompt.is_empty() {
            return Ok(ExtensionHttpResponse::error(
                400,
                "invalid_request",
                "name, workingDir, and prompt are required",
            ));
        }

        let db = self.runtime.db()?;
        let input = CreateRuleInput {
            name,
            cron_expr,
            working_dir,
            prompt,
            model_preference: parsed
                .model_preference
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            enabled: parsed.enabled,
        };
        match tokio::task::spawn_blocking(move || db.create_rule(input))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
        {
            Ok(rule) => {
                self.runtime.notify_schedule_changed();
                Ok(ExtensionHttpResponse::json(201, json!({ "rule": rule })))
            },
            Err(message) => Ok(ExtensionHttpResponse::error(400, "invalid_rule", message)),
        }
    }

    async fn handle_update_rule(
        &self,
        id: &str,
        body: Value,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Body {
            name: Option<String>,
            cron_expr: Option<String>,
            working_dir: Option<String>,
            prompt: Option<String>,
            model_preference: Option<Option<String>>,
            enabled: Option<bool>,
        }
        let parsed: Body = match serde_json::from_value(body) {
            Ok(v) => v,
            Err(err) => {
                return Ok(ExtensionHttpResponse::error(
                    400,
                    "invalid_request",
                    err.to_string(),
                ));
            },
        };
        let patch = UpdateRuleInput {
            name: parsed
                .name
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            cron_expr: parsed
                .cron_expr
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            working_dir: parsed
                .working_dir
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            prompt: parsed
                .prompt
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            model_preference: parsed.model_preference,
            enabled: parsed.enabled,
        };
        let db = self.runtime.db()?;
        let id_owned = id.to_owned();
        match tokio::task::spawn_blocking(move || db.update_rule(&id_owned, patch))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
        {
            Ok(Some(rule)) => {
                self.runtime.notify_schedule_changed();
                Ok(ExtensionHttpResponse::json(200, json!({ "rule": rule })))
            },
            Ok(None) => Ok(ExtensionHttpResponse::error(
                404,
                "not_found",
                format!("automation rule `{id}` not found"),
            )),
            Err(message) => Ok(ExtensionHttpResponse::error(400, "invalid_rule", message)),
        }
    }

    async fn handle_delete_rule(&self, id: &str) -> Result<ExtensionHttpResponse, ExtensionError> {
        let db = self.runtime.db()?;
        let id_owned = id.to_owned();
        let deleted = tokio::task::spawn_blocking(move || db.delete_rule(&id_owned))
            .await
            .map_err(|err| ExtensionError::Internal(err.to_string()))?
            .map_err(ExtensionError::Internal)?;
        if !deleted {
            return Ok(ExtensionHttpResponse::error(
                404,
                "not_found",
                format!("automation rule `{id}` not found"),
            ));
        }
        self.runtime.notify_schedule_changed();
        Ok(ExtensionHttpResponse::json(200, json!({ "deleted": true })))
    }

    async fn handle_run_now(&self, id: &str) -> Result<ExtensionHttpResponse, ExtensionError> {
        match self.runtime.trigger_rule_now(id) {
            Ok(run) => Ok(ExtensionHttpResponse::json(202, json!({ "run": run }))),
            Err(ExtensionError::InvalidInput { message, .. }) => {
                Ok(ExtensionHttpResponse::error(404, "not_found", message))
            },
            Err(error) => Err(error),
        }
    }
}
