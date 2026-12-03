//! astrcode-extensions: 扩展/钩子系统。
//!
//! 负责生命周期事件分发、扩展加载、钩子模式强制执行以及扩展上下文提供。
//! 磁盘扩展为 s5r 子进程（stdio 长度前缀帧）；内置扩展为进程内 Rust crate。

mod extension_manifest;
pub mod host_router;
pub mod loader;
mod process_supervision;
pub mod runner;
pub mod s5r_ext;
mod s5r_handler;
#[cfg(feature = "testing")]
pub mod testing;

pub use astrcode_extension_sdk::extension::Extension;
pub use host_router::{
    HostBackends, HostRouter, PublicHttpDispatcher, build_host_router_with_public_http_dispatcher,
};

pub(crate) fn encode_lower_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}
