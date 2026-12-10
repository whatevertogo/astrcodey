//! Cross-platform system tray integration (Windows tray, macOS menu bar, Linux AppIndicator).

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use tauri::{
    AppHandle, Emitter, Manager, Wry,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
};

use crate::commands::{DAEMON_RECONNECTED_EVENT, DaemonConnectionState};

const TRAY_ID: &str = "astrcode-tray";
const MENU_SHOW_ID: &str = "tray_show";
const MENU_STATUS_ID: &str = "tray_status";
const MENU_RECONNECT_ID: &str = "tray_reconnect";
const MENU_QUIT_CLIENT_ID: &str = "tray_quit_client";
const MENU_QUIT_STOP_DAEMON_ID: &str = "tray_quit_stop_daemon";

pub struct TrayController {
    available: AtomicBool,
    quitting: AtomicBool,
    tray_icon: Mutex<Option<TrayIcon<Wry>>>,
    status_item: Mutex<Option<MenuItem<Wry>>>,
}

impl TrayController {
    pub fn new() -> Self {
        Self {
            available: AtomicBool::new(false),
            quitting: AtomicBool::new(false),
            tray_icon: Mutex::new(None),
            status_item: Mutex::new(None),
        }
    }

    pub fn is_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub fn mark_quitting(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }

    pub fn set_connected(&self, addr: &str, mode_label: &str, active_leases: Option<usize>) {
        let label = match active_leases {
            Some(count) => format!("后台服务: 运行中 ({addr} · {mode_label} · {count} 客户端)"),
            None => format!("后台服务: 运行中 ({addr} · {mode_label})"),
        };
        let tooltip = format!("AstrCode — 后台服务运行中 ({addr})");
        self.set_daemon_status(&label, &tooltip);
    }

    pub fn set_disconnected(&self, label: &str) {
        self.set_daemon_status(label, "AstrCode — 后台服务未连接");
    }

    fn set_daemon_status(&self, status_label: &str, tooltip: &str) {
        if let Some(item) = self
            .status_item
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = item.set_text(status_label);
        }
        if let Some(tray) = self
            .tray_icon
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            let _ = tray.set_tooltip(Some(tooltip));
        }
    }

    pub fn setup(self: &Arc<Self>, app: &AppHandle) {
        if let Err(error) = self.try_setup(app) {
            tracing::warn!(%error, "system tray unavailable; window close will exit directly");
            self.available.store(false, Ordering::SeqCst);
        }
    }

    fn try_setup(self: &Arc<Self>, app: &AppHandle) -> tauri::Result<()> {
        let show_item = MenuItem::with_id(app, MENU_SHOW_ID, "显示 AstrCode", true, None::<&str>)?;
        let status_item = MenuItem::with_id(
            app,
            MENU_STATUS_ID,
            "后台服务: 正在连接...",
            false,
            None::<&str>,
        )?;
        let sep1 = PredefinedMenuItem::separator(app)?;
        let reconnect_item = MenuItem::with_id(
            app,
            MENU_RECONNECT_ID,
            "重连 / 启动后台服务",
            true,
            None::<&str>,
        )?;
        let sep2 = PredefinedMenuItem::separator(app)?;
        let quit_client_item = MenuItem::with_id(
            app,
            MENU_QUIT_CLIENT_ID,
            "退出 AstrCode",
            true,
            None::<&str>,
        )?;
        let quit_stop_item = MenuItem::with_id(
            app,
            MENU_QUIT_STOP_DAEMON_ID,
            "停止后台服务并退出",
            true,
            None::<&str>,
        )?;

        let menu = Menu::with_items(
            app,
            &[
                &show_item,
                &status_item,
                &sep1,
                &reconnect_item,
                &sep2,
                &quit_client_item,
                &quit_stop_item,
            ],
        )?;

        let mut builder = TrayIconBuilder::with_id(TRAY_ID)
            .menu(&menu)
            .tooltip("AstrCode — 后台服务")
            .on_menu_event({
                let controller = Arc::clone(self);
                move |app_handle, event| {
                    handle_menu_event(app_handle, &controller, event.id().as_ref());
                }
            })
            .on_tray_icon_event(|tray, event| {
                #[cfg(not(target_os = "macos"))]
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    show_main_window(tray.app_handle());
                }
                #[cfg(target_os = "macos")]
                {
                    let _ = (tray, event);
                }
            });

        #[cfg(not(target_os = "macos"))]
        {
            builder = builder.show_menu_on_left_click(false);
        }

        if let Ok(icon) = Image::from_bytes(include_bytes!("../icons/icon.png")) {
            builder = builder.icon(icon);
        } else if let Some(icon) = app.default_window_icon().cloned() {
            builder = builder.icon(icon);
        }

        let tray = builder.build(app)?;
        *self.status_item.lock().unwrap_or_else(|e| e.into_inner()) = Some(status_item);
        *self.tray_icon.lock().unwrap_or_else(|e| e.into_inner()) = Some(tray);
        self.available.store(true, Ordering::SeqCst);
        Ok(())
    }
}

pub fn show_main_window(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    });
}

fn handle_menu_event(app: &AppHandle, tray: &Arc<TrayController>, menu_id: &str) {
    match menu_id {
        MENU_SHOW_ID => {
            show_main_window(app);
        },
        MENU_RECONNECT_ID => {
            let app_handle = app.clone();
            if let Some(daemon) = app.try_state::<Arc<DaemonConnectionState>>() {
                let daemon = Arc::clone(&daemon);
                tauri::async_runtime::spawn(async move {
                    match daemon.attach_or_spawn(&app_handle).await {
                        Ok(response) => {
                            if let Err(error) = app_handle.emit(DAEMON_RECONNECTED_EVENT, &response)
                            {
                                tracing::warn!(
                                    %error,
                                    "failed to notify frontend of reconnected daemon port"
                                );
                            }
                        },
                        Err(error) => {
                            tracing::warn!(%error, "tray reconnect to shared daemon failed");
                        },
                    }
                });
            }
        },
        MENU_QUIT_CLIENT_ID => {
            tray.mark_quitting();
            if let Some(daemon) = app.try_state::<Arc<DaemonConnectionState>>() {
                daemon.release_lease();
            }
            app.exit(0);
        },
        MENU_QUIT_STOP_DAEMON_ID => {
            tray.mark_quitting();
            if let Some(daemon) = app.try_state::<Arc<DaemonConnectionState>>() {
                daemon.shutdown_daemon_blocking();
            }
            app.exit(0);
        },
        _ => {},
    }
}
