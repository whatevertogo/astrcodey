//! astrcode-protocol：HTTP/SSE 外部契约线缆（wire）类型 crate。
//!
//! 定义 Web/桌面前端消费的 REST 请求/响应 DTO 与 SSE 增量，
//! TypeScript 绑定由 `examples/generate-typescript.rs` 生成。
//!
//! 本 crate 仅包含协议数据类型定义，不包含任何业务逻辑。

pub mod agent_session_link;
pub mod http;
pub mod wire;
