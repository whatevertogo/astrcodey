#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod commands;
mod external_url;
mod instance;
#[cfg(target_os = "macos")]
mod startup;
mod tray;

use std::sync::Arc;

use anyhow::Context;
use instance::{InstanceBootstrap, InstanceCoordinator};
use tauri::Manager;
use tray::TrayController;

fn main() {
    if let Err(e) = run() {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

#[cfg(debug_assertions)]
fn wait_for_dev_server() {
    use std::net::{SocketAddr, TcpStream};

    const DEV_ADDR: &str = "127.0.0.1:5173";
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);
    const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

    let Ok(addr) = DEV_ADDR.parse::<SocketAddr>() else {
        tracing::warn!("invalid dev server address {DEV_ADDR}, showing window anyway");
        return;
    };
    let deadline = std::time::Instant::now() + MAX_WAIT;

    tracing::info!("waiting for Vite dev server at {DEV_ADDR}...");
    loop {
        if TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).is_ok() {
            tracing::info!("Vite dev server ready");
            return;
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!("timed out waiting for Vite dev server, showing window anyway");
            return;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn build_main_window(
    app: &tauri::App,
    daemon: Arc<commands::DaemonConnectionState>,
) -> tauri::Result<tauri::WebviewWindow> {
    let main_config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .ok_or_else(|| {
            tauri::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "main window config not found in tauri.conf.json",
            ))
        })?;

    tauri::WebviewWindowBuilder::from_config(app.handle(), main_config)?
        .on_new_window(|url, _features| {
            match external_url::classify_new_window(&url) {
                external_url::NewWindowDecision::OpenExternal(validated) => {
                    external_url::open_url_in_background(validated, "new_window");
                },
                external_url::NewWindowDecision::Deny => {
                    tracing::debug!(
                        scheme = url.scheme(),
                        "blocked disallowed WebView new-window request"
                    );
                },
            }
            tauri::webview::NewWindowResponse::Deny
        })
        .on_navigation(move |url| {
            match external_url::classify_navigation(url, daemon.current_port()) {
                external_url::NavigationDecision::AllowInWebview => true,
                external_url::NavigationDecision::OpenExternal(validated) => {
                    external_url::open_url_in_background(validated, "navigation");
                    false
                },
                external_url::NavigationDecision::Block => {
                    tracing::warn!(
                        scheme = url.scheme(),
                        "blocked disallowed WebView navigation"
                    );
                    false
                },
            }
        })
        .build()
}

fn run() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    startup::normalize_tmp_launch()?;

    let _log_guard = astrcode_infra::log::init();

    let coordinator = match InstanceCoordinator::bootstrap()? {
        InstanceBootstrap::Primary(c) => c,
        InstanceBootstrap::ActivatedExisting => return Ok(()),
    };

    let coord_setup = Arc::clone(&coordinator);
    let coord_run = Arc::clone(&coordinator);
    let tray_controller = Arc::new(TrayController::new());
    let tray_setup = Arc::clone(&tray_controller);
    let tray_window = Arc::clone(&tray_controller);
    let tray_run = Arc::clone(&tray_controller);

    let daemon_state = Arc::new(commands::DaemonConnectionState::new());
    let daemon_setup = Arc::clone(&daemon_state);

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(daemon_state)
        .manage(tray_controller)
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event
                && window.label() == "main"
                && tray_window.is_available()
                && !tray_window.is_quitting()
            {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(move |app| {
            let main_window = build_main_window(app, daemon_setup)?;
            coord_setup.attach_app_handle(app.handle().clone());
            tray_setup.setup(app.handle());

            #[cfg(debug_assertions)]
            {
                let coord_win = Arc::clone(&coord_setup);
                std::thread::spawn(move || {
                    wait_for_dev_server();
                    let _ = main_window.show();
                    coord_win.mark_main_window_ready();
                });
            }

            #[cfg(not(debug_assertions))]
            {
                let _ = main_window.show();
                let coord_win = Arc::clone(&coord_setup);
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    coord_win.mark_main_window_ready();
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::start_server,
            commands::select_directory,
            commands::open_external_url,
            commands::minimize_window,
            commands::maximize_window,
            commands::close_window,
        ])
        .build(tauri::generate_context!())
        .context("error building tauri application")?
        .run(move |app_handle, event| match event {
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => {
                let _ = tray::show_main_window(app_handle);
            },
            tauri::RunEvent::ExitRequested { api, .. }
                if tray_run.is_available() && !tray_run.is_quitting() =>
            {
                api.prevent_exit();
            },
            tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
                coord_run.shutdown();
                if let Some(state) = app_handle.try_state::<Arc<commands::DaemonConnectionState>>()
                {
                    state.release_lease();
                }
            },
            _ => {},
        });

    Ok(())
}

#[cfg(test)]
mod tests {
    fn csp_directive_sources<'a>(csp: &'a str, directive: &str) -> Vec<&'a str> {
        let prefix = format!("{directive} ");
        csp.split(';')
            .map(str::trim)
            .find_map(|entry| entry.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("tauri.conf.json CSP missing `{directive}`: {csp}"))
            .split_whitespace()
            .collect()
    }

    #[test]
    fn tauri_csp_allows_extension_frames_images_and_fonts() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = config["app"]["security"]["csp"].as_str().unwrap();

        let frame_src = csp_directive_sources(csp, "frame-src");
        assert!(
            frame_src.contains(&"'self'"),
            "frame-src missing 'self': {csp}"
        );
        assert!(
            frame_src.contains(&"http://127.0.0.1:*"),
            "frame-src missing local daemon origin: {csp}"
        );

        let img_src = csp_directive_sources(csp, "img-src");
        for required in ["'self'", "data:", "blob:", "http:", "https:"] {
            assert!(
                img_src.contains(&required),
                "img-src missing `{required}`: {csp}"
            );
        }

        let font_src = csp_directive_sources(csp, "font-src");
        assert!(
            font_src.contains(&"'self'"),
            "font-src missing 'self': {csp}"
        );
        assert!(font_src.contains(&"data:"), "font-src missing data:: {csp}");
    }

    #[test]
    fn tauri_main_window_defers_creation_to_setup_handlers() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let windows = config["app"]["windows"].as_array().unwrap();
        let main = windows
            .iter()
            .find(|window| window["label"].as_str() == Some("main"))
            .expect("tauri.conf.json must explicitly declare the `main` window");
        assert_eq!(
            main["create"].as_bool(),
            Some(false),
            "main window must set `create: false` so `build_main_window` attaches external-link \
             handlers"
        );
    }
}
