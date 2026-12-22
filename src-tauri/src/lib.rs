pub mod backup;
pub mod codex;
pub mod converter;
pub mod db;
pub mod error;
pub mod http;
pub mod interceptor;
pub mod key;
pub mod logging;
pub mod mcp;
pub mod provider;
pub mod routing;
pub mod server;
pub mod skill;
pub mod sync;
pub mod usage;
pub mod virtual_model;

#[cfg(feature = "desktop")]
pub mod apps;
#[cfg(all(feature = "desktop", target_os = "linux"))]
mod tray_linux;
#[cfg(feature = "desktop")]
mod update;
#[cfg(feature = "desktop")]
mod update_timer;

#[cfg(feature = "server")]
pub mod auth;

use crate::logging::layer::BroadcastLayer;

static LOG_LAYER: std::sync::OnceLock<BroadcastLayer> = std::sync::OnceLock::new();

pub fn get_log_layer() -> &'static BroadcastLayer {
    LOG_LAYER.get_or_init(BroadcastLayer::new)
}

#[cfg(feature = "desktop")]
use once_cell::sync::Lazy;
#[cfg(feature = "desktop")]
use std::sync::Mutex;
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
use tauri::menu::{Menu, MenuItem};
#[cfg(all(feature = "desktop", not(target_os = "linux")))]
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
#[cfg(feature = "desktop")]
use tauri::Emitter;
#[cfg(feature = "desktop")]
use tauri::Manager;

#[cfg(feature = "desktop")]
const DEFAULT_PROXY_HOST: &str = "0.0.0.0";

#[cfg(feature = "desktop")]
static APP_RUNTIME: Lazy<Mutex<Option<tokio::runtime::Runtime>>> = Lazy::new(|| Mutex::new(None));

#[cfg(feature = "desktop")]
struct ProxyControl {
    running: bool,
    port: u16,
    host: String,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
}

#[cfg(feature = "desktop")]
static PROXY_CONTROL: Lazy<Mutex<ProxyControl>> = Lazy::new(|| {
    Mutex::new(ProxyControl {
        running: false,
        port: server::default_http_port(),
        host: DEFAULT_PROXY_HOST.to_string(),
        shutdown_tx: None,
    })
});

#[cfg(feature = "desktop")]
async fn get_proxy_config() -> (String, u16) {
    let pool = db::get_pool().await;
    let port_str: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'http_port'")
        .fetch_one(pool)
        .await
        .unwrap_or_else(|_| server::default_http_port().to_string());
    (
        DEFAULT_PROXY_HOST.to_string(),
        port_str
            .parse()
            .unwrap_or_else(|_| server::default_http_port()),
    )
}

#[cfg(feature = "desktop")]
fn to_connect_host(host: &str) -> String {
    if host == "0.0.0.0" {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    }
}

#[tauri::command]
#[cfg(feature = "desktop")]
async fn get_api_config() -> String {
    let (host, port) = get_proxy_config().await;
    format!("http://{}:{}", to_connect_host(&host), port)
}

#[tauri::command]
#[cfg(feature = "desktop")]
async fn apply_proxy_config() -> String {
    stop_proxy();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    start_proxy();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    get_api_config().await
}

#[tauri::command]
#[cfg(feature = "desktop")]
async fn reset_all_data(app: tauri::AppHandle) -> Result<(), String> {
    let base_data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let app_data_dir = if cfg!(debug_assertions) {
        base_data_dir.with_file_name("com.aiproxy.app-dev")
    } else {
        base_data_dir
    };

    stop_proxy();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    if app_data_dir.exists() {
        std::fs::remove_dir_all(&app_data_dir)
            .map_err(|e| format!("Failed to remove data: {}", e))?;
    }
    std::fs::create_dir_all(&app_data_dir)
        .map_err(|e| format!("Failed to recreate data dir: {}", e))?;

    app.restart();
    #[allow(unreachable_code)]
    Ok(())
}

#[tauri::command]
#[cfg(feature = "desktop")]
async fn set_window_theme(app: tauri::AppHandle, dark: bool) {
    if let Some(window) = app.get_webview_window("main") {
        let theme = if dark {
            tauri::Theme::Dark
        } else {
            tauri::Theme::Light
        };
        let _ = window.set_theme(Some(theme));
    }
}

#[cfg(feature = "desktop")]
fn start_proxy() -> (String, u16) {
    {
        let ctrl = PROXY_CONTROL.lock().unwrap();
        if ctrl.running {
            let host = ctrl.host.clone();
            let port = ctrl.port;
            return (host, port);
        }
    }

    let handle = {
        let guard = APP_RUNTIME.lock().unwrap();
        guard
            .as_ref()
            .expect("runtime not initialized")
            .handle()
            .clone()
    };

    let (tx, rx) = tokio::sync::watch::channel(false);

    handle.spawn(async move {
        let (host, port) = get_proxy_config().await;

        {
            let mut ctrl = PROXY_CONTROL.lock().unwrap();
            ctrl.running = true;
            ctrl.host = host.clone();
            ctrl.port = port;
            ctrl.shutdown_tx = Some(tx);
        }

        server::start_server(&host, port, rx).await;

        let mut ctrl = PROXY_CONTROL.lock().unwrap();
        ctrl.running = false;
    });

    (DEFAULT_PROXY_HOST.to_string(), server::default_http_port())
}

#[cfg(feature = "desktop")]
fn stop_proxy() {
    let mut ctrl = PROXY_CONTROL.lock().unwrap();
    if !ctrl.running {
        return;
    }
    if let Some(tx) = ctrl.shutdown_tx.take() {
        let _ = tx.send(true);
    }
    ctrl.running = false;
}

#[cfg(feature = "desktop")]
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[cfg(feature = "desktop")]
fn spawn_update_check(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    let handle = {
        let guard = APP_RUNTIME.lock().unwrap();
        guard
            .as_ref()
            .expect("runtime not initialized")
            .handle()
            .clone()
    };
    handle.spawn(async move {
        match update::check_update(&app_handle).await {
            Ok(Some(info)) => {
                let _ = app_handle.emit("update-available", &info);
            }
            Ok(None) => {
                let _ = app_handle.emit("up-to-date", ());
            }
            Err(e) => {
                tracing::warn!("Manual update check failed: {}", e);
            }
        }
    });
}

/// macOS treats Control+left click as a context click.
#[cfg(all(feature = "desktop", target_os = "macos"))]
fn macos_control_pressed() -> bool {
    use objc2::msg_send;
    use objc2::runtime::AnyClass;
    use std::ffi::CStr;

    const NS_EVENT_MODIFIER_FLAG_CONTROL: usize = 1 << 18;
    unsafe {
        let Some(class) = AnyClass::get(CStr::from_bytes_with_nul(b"NSEvent\0").unwrap()) else {
            return false;
        };
        let flags: usize = msg_send![class, modifierFlags];
        flags & NS_EVENT_MODIFIER_FLAG_CONTROL != 0
    }
}

#[cfg(all(feature = "desktop", target_os = "macos"))]
fn set_dock_visibility(visible: bool) {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};
    use std::ffi::CStr;

    unsafe {
        let ns_app_class = AnyClass::get(CStr::from_bytes_with_nul(b"NSApplication\0").unwrap())
            .expect("NSApplication not found");
        let ns_app: *mut AnyObject = msg_send![ns_app_class, sharedApplication];
        let policy: i64 = if visible { 0 } else { 1 };
        let _: () = msg_send![ns_app, setActivationPolicy: policy];

        if visible {
            let _: () =
                msg_send![ns_app, setApplicationIconImage: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![ns_app, activateIgnoringOtherApps: 1i8];
        }
    }
}

#[cfg(feature = "desktop")]
fn should_show_main_window_for_run_event(event: &tauri::RunEvent) -> bool {
    #[cfg(target_os = "macos")]
    {
        matches!(event, tauri::RunEvent::Reopen { .. })
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = event;
        false
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(feature = "desktop")]
    {
        use tracing_subscriber::prelude::*;

        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::Layer::default()
                    .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
            )
            .with(
                get_log_layer()
                    .clone()
                    .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
            )
            .init();

        tauri::Builder::default()
            .plugin(tauri_plugin_opener::init())
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                // Auto-start launches run hidden to tray; see setup below.
                Some(vec!["--hidden"]),
            ))
            .plugin(
                tauri_plugin_window_state::Builder::new()
                    // Never persist visibility: a session that ends hidden
                    // (close = hide-to-tray) must not restore hidden on launch.
                    .with_state_flags(
                        tauri_plugin_window_state::StateFlags::all()
                            & !tauri_plugin_window_state::StateFlags::VISIBLE,
                    )
                    .build(),
            )
            .plugin(tauri_plugin_fs::init())
            .setup(|app| {
                // Auto-start passes --hidden: begin in tray without a window.
                if std::env::args().any(|arg| arg == "--hidden") {
                    #[cfg(target_os = "macos")]
                    set_dock_visibility(false);
                } else {
                    show_main_window(app.app_handle());
                }

                let base_data_dir = app
                    .path()
                    .app_data_dir()
                    .expect("failed to get app data dir");
                let app_data_dir = if cfg!(debug_assertions) {
                    base_data_dir.with_file_name("com.aiproxy.app-dev")
                } else {
                    base_data_dir
                };
                std::fs::create_dir_all(&app_data_dir).expect("failed to create app data dir");

                if cfg!(debug_assertions) {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.set_title("AI Proxy [DEV]");
                        let _ = window.set_title_bar_style(tauri::TitleBarStyle::Visible);
                    }
                }

                let db_path = app_data_dir.join("ai-proxy.db");
                let rt = tokio::runtime::Runtime::new().expect("failed to create runtime");
                rt.block_on(async {
                    db::init::init_db(db_path.to_str().unwrap())
                        .await
                        .expect("failed to initialize database");
                });

                {
                    let mut guard = APP_RUNTIME.lock().unwrap();
                    *guard = Some(rt);
                }

                start_proxy();
                {
                    // Spawn the auto-sync scheduler on the app runtime — the
                    // Tauri setup closure has no thread-local Tokio reactor, so
                    // we must hand the scheduler an explicit handle.
                    let guard = APP_RUNTIME.lock().unwrap();
                    let handle = guard
                        .as_ref()
                        .expect("runtime not initialized")
                        .handle()
                        .clone();
                    crate::sync::scheduler::start_scheduler(handle);
                }
                update_timer::start_update_timer(app.handle().clone());

                // Linux uses a direct StatusNotifierItem (ksni) tray so that
                // left-click on the icon can restore the hidden window;
                // tauri's libappindicator backend never emits click events.
                #[cfg(target_os = "linux")]
                tray_linux::spawn_tray(app.handle().clone());

                #[cfg(not(target_os = "linux"))]
                {
                    let check_update_item =
                        MenuItem::with_id(app, "check-update", "检查更新", true, None::<&str>)?;
                    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
                    let show_item =
                        MenuItem::with_id(app, "show-window", "显示主窗口", true, None::<&str>)?;
                    let menu =
                        Menu::with_items(app, &[&show_item, &check_update_item, &quit_item])?;

                    let icon =
                        tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?;

                    let tray = TrayIconBuilder::with_id("main-tray")
                        .icon(icon)
                        .tooltip("AI Proxy");

                    // macOS 27 opens an attached status-item menu on every click,
                    // including left click, and swallows the click event. Keep the
                    // menu detached there and present it ourselves on right click.
                    #[cfg(not(target_os = "macos"))]
                    let tray = tray.menu(&menu).show_menu_on_left_click(false);

                    #[cfg(target_os = "macos")]
                    let popup_menu = menu.clone();

                    tray.on_menu_event(move |app, event| {
                        if event.id() == "show-window" {
                            #[cfg(target_os = "macos")]
                            set_dock_visibility(true);
                            show_main_window(app);
                        } else if event.id() == "quit" {
                            stop_proxy();
                            app.exit(0);
                        } else if event.id() == "check-update" {
                            spawn_update_check(app);
                        }
                    })
                    .on_tray_icon_event(move |tray, event| {
                        if let TrayIconEvent::Click {
                            button,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            #[cfg(target_os = "macos")]
                            {
                                let context_click = button == MouseButton::Right
                                    || (button == MouseButton::Left && macos_control_pressed());
                                if context_click {
                                    if let Some(window) =
                                        tray.app_handle().get_webview_window("main")
                                    {
                                        if let Err(e) = window.popup_menu(&popup_menu) {
                                            tracing::warn!("Failed to show tray menu: {}", e);
                                        }
                                    }
                                    return;
                                }
                            }

                            if button == MouseButton::Left {
                                let app = tray.app_handle();
                                #[cfg(target_os = "macos")]
                                set_dock_visibility(true);
                                show_main_window(app);
                            }
                        }
                    })
                    .build(app)?;
                }

                Ok(())
            })
            .invoke_handler(tauri::generate_handler![
                get_api_config,
                apply_proxy_config,
                reset_all_data,
                set_window_theme,
                update::check_for_update,
                update::download_update,
                update::open_update_file
            ])
            .on_window_event(|window, event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                    #[cfg(target_os = "macos")]
                    set_dock_visibility(false);
                }
            })
            .build(tauri::generate_context!())
            .expect("error while building tauri application")
            .run(|app_handle, event| {
                if should_show_main_window_for_run_event(&event) {
                    show_main_window(app_handle);
                }
            });
    }

    #[cfg(not(feature = "desktop"))]
    {
        eprintln!("No runtime feature selected. Enable 'desktop' or 'server'.");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "desktop")]
    use super::should_show_main_window_for_run_event;

    #[cfg(feature = "desktop")]
    #[test]
    fn ready_event_does_not_request_window_restore() {
        assert!(!should_show_main_window_for_run_event(
            &tauri::RunEvent::Ready
        ));
    }
}

// ===== 服务版入口辅助函数 =====

#[cfg(feature = "server")]
pub async fn init_database(db_path: &str) {
    db::init::init_db(db_path)
        .await
        .expect("failed to initialize database");
}

#[cfg(feature = "server")]
pub async fn ensure_default_admin(password: Option<String>) {
    let pool = db::get_pool().await;

    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap_or(0);

    if count == 0 {
        let admin_password = password.unwrap_or_else(|| {
            let generated = uuid::Uuid::new_v4().to_string();
            tracing::info!("Generated admin password (set AI_PROXY_ADMIN_PASSWORD to override)");
            generated
        });

        let password_hash =
            bcrypt::hash(&admin_password, bcrypt::DEFAULT_COST).expect("failed to hash password");

        let user_id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO users (id, username, password_hash, role) VALUES (?, ?, ?, ?)")
            .bind(&user_id)
            .bind("admin")
            .bind(&password_hash)
            .bind("admin")
            .execute(pool)
            .await
            .expect("failed to create default admin");

        tracing::info!("Created default admin user: admin / {}", admin_password);
    }
}
