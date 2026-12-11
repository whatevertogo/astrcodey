//! Authenticated HTTP API for the `astrcode-future-tasks` workbench console.

use std::sync::Arc;

use astrcode_extension_sdk::extension::{
    ExtensionError, ExtensionHttpHandler, ExtensionHttpMethod, ExtensionHttpResponse, HttpContext,
};
use jiff::Timestamp;
use serde_json::json;

use crate::{
    db::{CreateTaskInput, UpdateTaskInput},
    schedule::system_timezone_name,
    scheduler::FutureTaskRuntime,
};

pub(crate) struct FutureTasksHttpHandler {
    pub runtime: Arc<FutureTaskRuntime>,
}

#[async_trait::async_trait]
impl ExtensionHttpHandler for FutureTasksHttpHandler {
    async fn handle(&self, ctx: HttpContext) -> Result<ExtensionHttpResponse, ExtensionError> {
        if !self.runtime.is_active() {
            return Ok(runtime_unavailable_response());
        }
        let req = ctx.request();
        let route_path = ctx.route().path.as_str();
        let result = match (req.method, route_path) {
            (ExtensionHttpMethod::Get, "/overview") => self.handle_overview().await,
            (ExtensionHttpMethod::Get, "/tasks") => self.handle_list_tasks().await,
            (ExtensionHttpMethod::Post, "/tasks") => self.handle_create_task(&ctx).await,
            (ExtensionHttpMethod::Patch, "/tasks/{id}") => {
                let id = require_path_id(&ctx)?;
                self.handle_update_task(&ctx, id).await
            },
            (ExtensionHttpMethod::Delete, "/tasks/{id}") => {
                let id = require_path_id(&ctx)?;
                self.handle_delete_task(id).await
            },
            (ExtensionHttpMethod::Post, "/tasks/{id}/run") => {
                let id = require_path_id(&ctx)?;
                self.handle_run_now(id).await
            },
            (ExtensionHttpMethod::Get, "/runs") => self.handle_list_runs().await,
            _ => Err(ExtensionError::NotFound(format!(
                "unknown future-tasks route: {:?} {}",
                req.method, req.path
            ))),
        };
        match result {
            Err(ExtensionError::Draining { .. }) => Ok(runtime_unavailable_response()),
            other => other,
        }
    }
}

fn runtime_unavailable_response() -> ExtensionHttpResponse {
    ExtensionHttpResponse::error(
        503,
        "future_tasks_not_running",
        "future tasks runtime is not active",
    )
}

impl FutureTasksHttpHandler {
    async fn handle_overview(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let (tasks, runs) = self
            .runtime
            .with_db(|db| Ok((db.list_tasks()?, db.list_runs(50)?)))
            .await?;
        Ok(ExtensionHttpResponse::json(
            200,
            json!({
                "tasks": tasks,
                "runs": runs,
                "systemTimezone": system_timezone_name(),
            }),
        ))
    }

    async fn handle_list_tasks(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let tasks = self.runtime.with_db(|db| db.list_tasks()).await?;
        Ok(ExtensionHttpResponse::json(200, json!({ "tasks": tasks })))
    }

    async fn handle_create_task(
        &self,
        ctx: &HttpContext,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let input: CreateTaskInput = ctx.json()?;
        let task = self
            .runtime
            .with_db(move |db| db.create_task(input, Timestamp::now()))
            .await?;
        self.runtime.notify_schedule_changed();
        Ok(ExtensionHttpResponse::json(201, json!({ "task": task })))
    }

    async fn handle_update_task(
        &self,
        ctx: &HttpContext,
        id: String,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let patch: UpdateTaskInput = ctx.json()?;
        let task = self
            .runtime
            .with_db(move |db| db.update_task(&id, patch, Timestamp::now()))
            .await?;
        self.runtime.notify_schedule_changed();
        Ok(ExtensionHttpResponse::json(200, json!({ "task": task })))
    }

    async fn handle_delete_task(
        &self,
        id: String,
    ) -> Result<ExtensionHttpResponse, ExtensionError> {
        let deleted = self.runtime.delete_task(&id).await?;
        if !deleted {
            return Err(ExtensionError::NotFound(format!(
                "future task `{id}` not found"
            )));
        }
        Ok(ExtensionHttpResponse::json(200, json!({ "deleted": true })))
    }

    async fn handle_run_now(&self, id: String) -> Result<ExtensionHttpResponse, ExtensionError> {
        let run = self.runtime.trigger_task_now(&id).await?;
        Ok(ExtensionHttpResponse::json(202, json!({ "run": run })))
    }

    async fn handle_list_runs(&self) -> Result<ExtensionHttpResponse, ExtensionError> {
        let runs = self.runtime.with_db(|db| db.list_runs(50)).await?;
        Ok(ExtensionHttpResponse::json(200, json!({ "runs": runs })))
    }
}

fn require_path_id(ctx: &HttpContext) -> Result<String, ExtensionError> {
    ctx.request()
        .path_params
        .get("id")
        .cloned()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| ExtensionError::invalid_input("missing task id", None))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use astrcode_extension_sdk::{
        extension::{ExtensionHttpRequest, ExtensionHttpRoute},
        testing::HttpContextBuilder,
    };

    use super::*;
    use crate::db::FutureTaskDb;

    fn test_handler() -> (tempfile::TempDir, FutureTasksHttpHandler) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(FutureTaskDb::open(&dir.path().join("future_tasks.db")).unwrap());
        let runtime = Arc::new(FutureTaskRuntime::with_db_for_test(db));
        (dir, FutureTasksHttpHandler { runtime })
    }

    fn build_ctx(
        method: ExtensionHttpMethod,
        route_path: &str,
        req_path: &str,
        id: Option<&str>,
        body: serde_json::Value,
    ) -> HttpContext {
        let mut path_params = BTreeMap::new();
        if let Some(id) = id {
            path_params.insert("id".to_owned(), id.to_owned());
        }
        let route = ExtensionHttpRoute::authenticated(method, route_path);
        let req = ExtensionHttpRequest {
            method,
            path: req_path.to_owned(),
            path_params,
            query: None,
            body,
        };
        HttpContextBuilder::new("astrcode-future-tasks", route, req).build()
    }

    #[tokio::test]
    async fn http_routes_cover_overview_create_patch_and_delete() {
        let (_dir, handler) = test_handler();

        // Create recurring task.
        let create_ctx = build_ctx(
            ExtensionHttpMethod::Post,
            "/tasks",
            "/tasks",
            None,
            json!({
                "name": "Nightly audit",
                "prompt": "Check CI status",
                "workingDir": "/repo",
                "runOnce": false,
                "cronExpr": "0 9 * * mon-fri",
                "timezone": "UTC",
                "enabled": true
            }),
        );
        let create_res = handler.handle(create_ctx).await.unwrap();
        assert_eq!(create_res.status, 201);
        let task_id = create_res.body["task"]["id"].as_str().unwrap().to_owned();
        assert_eq!(create_res.body["task"]["runOnce"], false);

        // Overview returns created task and systemTimezone.
        let overview_ctx = build_ctx(
            ExtensionHttpMethod::Get,
            "/overview",
            "/overview",
            None,
            serde_json::Value::Null,
        );
        let overview_res = handler.handle(overview_ctx).await.unwrap();
        assert_eq!(overview_res.status, 200);
        assert_eq!(overview_res.body["tasks"].as_array().unwrap().len(), 1);
        assert!(overview_res.body["systemTimezone"].is_string());

        // Patch toggles enabled=false and clears modelPreference via explicit null.
        let patch_ctx = build_ctx(
            ExtensionHttpMethod::Patch,
            "/tasks/{id}",
            &format!("/tasks/{task_id}"),
            Some(&task_id),
            json!({ "enabled": false, "modelPreference": null }),
        );
        let patch_res = handler.handle(patch_ctx).await.unwrap();
        assert_eq!(patch_res.status, 200);
        assert_eq!(patch_res.body["task"]["enabled"], false);
        assert!(patch_res.body["task"].get("nextRunAt").is_none());

        // Delete removes the task cleanly.
        let del_ctx = build_ctx(
            ExtensionHttpMethod::Delete,
            "/tasks/{id}",
            &format!("/tasks/{task_id}"),
            Some(&task_id),
            serde_json::Value::Null,
        );
        let del_res = handler.handle(del_ctx).await.unwrap();
        assert_eq!(del_res.status, 200);
        assert_eq!(del_res.body["deleted"], true);
    }

    #[tokio::test]
    async fn http_routes_return_503_when_runtime_is_stopped() {
        let handler = FutureTasksHttpHandler {
            runtime: Arc::new(FutureTaskRuntime::default()),
        };
        let overview_res = handler
            .handle(build_ctx(
                ExtensionHttpMethod::Get,
                "/overview",
                "/overview",
                None,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(overview_res.status, 503);

        let runs_res = handler
            .handle(build_ctx(
                ExtensionHttpMethod::Get,
                "/runs",
                "/runs",
                None,
                serde_json::Value::Null,
            ))
            .await
            .unwrap();
        assert_eq!(runs_res.status, 503);
    }
}
