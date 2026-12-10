//! 服务器引导模块 — 桥接 `astrcode-runtime` 引导与网关级 [`ServerApp`]。

#[cfg(any(test, feature = "testing"))]
pub use astrcode_runtime::bootstrap::bind_runtime_change_publisher_for_test;
pub use astrcode_runtime::bootstrap::{
    BootstrapError, BootstrapOptions, RuntimeApp, ServerRuntime, bootstrap_with, load_merged_config,
};

/// 兼容网关层类型别名：HTTP/SSE 与 ACP 网关直接使用 [`RuntimeApp`]。
pub type ServerApp = RuntimeApp;
