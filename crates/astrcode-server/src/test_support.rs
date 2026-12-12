//! 集成测试构造内部编排组件（需 `testing` feature）。

use std::sync::Arc;

use astrcode_runtime::RuntimeEventBus;
pub use astrcode_runtime::test_support::*;
use axum::Router;

pub fn router_with_event_bus(
    server_app: Arc<crate::bootstrap::RuntimeApp>,
) -> (Router, Arc<RuntimeEventBus>) {
    let event_bus = Arc::clone(server_app.event_bus());
    let router = crate::http::router(server_app);
    (router, event_bus)
}
