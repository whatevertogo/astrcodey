//! 服务器引导模块 — 桥接 `astrcode-runtime` 引导与网关级 [`ServerApp`]。

mod server_system;

#[cfg(any(test, feature = "testing"))]
pub use astrcode_runtime::bootstrap::bind_runtime_change_publisher_for_test;
pub use astrcode_runtime::bootstrap::{
    BootstrapError, BootstrapOptions, RuntimeApp, ServerRuntime, bind_extension_host_router,
    bootstrap_with, load_merged_config,
};
pub use server_system::ServerApp;

#[cfg(all(test, feature = "testing"))]
mod tests {
    use std::{path::PathBuf, sync::Arc};

    use super::*;

    fn isolated_test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("astrcode-server-{name}-{}", uuid::Uuid::new_v4()))
    }

    #[tokio::test]
    async fn server_app_shutdown_releases_extension_runner_and_event_bus_cycles() {
        for init_command_actor in [false, true] {
            let root = isolated_test_dir("arc-cycle-release");
            let workspace = root.join("workspace");
            let config_path = root.join("config.toml");
            std::fs::create_dir_all(&workspace).unwrap();
            std::fs::write(&config_path, "version = \"1\"\n").unwrap();

            let runtime = bootstrap_with(BootstrapOptions {
                config_path: Some(config_path),
                working_dir: Some(workspace),
                ..BootstrapOptions::default()
            })
            .await
            .expect("bootstrap should succeed");
            let runner_weak = Arc::downgrade(runtime.extension_runner());
            let runtime_bus_weak = Arc::downgrade(runtime.session_manager().event_bus());

            let app = ServerApp::new(Arc::new(runtime));
            let server_bus_weak = Arc::downgrade(app.event_bus());
            if init_command_actor {
                let _ = app.command_handle();
            }
            app.shutdown().await;
            drop(app);

            assert!(
                runner_weak.upgrade().is_none(),
                "ExtensionRunner must be released after ServerApp shutdown and drop"
            );
            assert!(
                runtime_bus_weak.upgrade().is_none(),
                "RuntimeEventBus must be released after ServerApp shutdown and drop"
            );
            assert!(
                server_bus_weak.upgrade().is_none(),
                "ServerEventBus must be released after ServerApp shutdown and drop"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}
