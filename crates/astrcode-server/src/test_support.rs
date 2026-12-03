//! 集成测试构造内部编排组件（需 `testing` feature）。

use std::sync::Arc;

pub use astrcode_runtime::test_support::*;
use axum::Router;

use crate::{ServerEventBus, http::HttpServerError};

pub fn router_with_event_bus(
    server_app: Arc<crate::bootstrap::ServerApp>,
) -> Result<(Router, Arc<ServerEventBus>), HttpServerError> {
    let event_bus = Arc::clone(server_app.event_bus());
    let router = crate::http::router_with_token(server_app, None)?;
    Ok((router, event_bus))
}

pub fn router_with_http_token(
    server_app: Arc<crate::bootstrap::ServerApp>,
    token: Option<&str>,
) -> Result<Router, HttpServerError> {
    crate::http::router_with_token(server_app, token)
}
