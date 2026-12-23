mod autostart;
mod coordinator;
mod updater;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use coordinator::{AppSettings, Coordinator, DashboardStateDto};
use noborder_core::PeerId;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager, State,
};
use uuid::Uuid;

struct AppState {
    coord: Arc<Coordinator>,
}

#[tauri::command]
fn request_permissions(state: State<'_, AppState>) -> DashboardStateDto {
    let granted = noborder_input::request_input_permissions();
    #[cfg(target_os = "macos")]
    if !granted {
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = granted;
    state.coord.snapshot()
}

#[tauri::command]
fn get_dashboard_state(state: State<'_, AppState>) -> DashboardStateDto {
    state.coord.snapshot()
}

#[tauri::command]
async fn pair_peer(
    state: State<'_, AppState>,
    addr: String,
    pin: Option<String>,
) -> Result<String, String> {
    let sock: SocketAddr = addr.parse().map_err(|e| format!("Invalid address: {}", e))?;
    state
        .coord
        .pair_with_peer(sock, pin)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn disconnect_peer(
    state: State<'_, AppState>,
    peer_id: String,
) -> Result<DashboardStateDto, String> {
    let uuid = Uuid::parse_str(&peer_id).map_err(|e| e.to_string())?;
    state.coord.disconnect_peer(PeerId(uuid));
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn respond_to_pair(
    state: State<'_, AppState>,
    peer_id: String,
    accept: bool,
) -> Result<DashboardStateDto, String> {
    let uuid = Uuid::parse_str(&peer_id).map_err(|e| e.to_string())?;
    state.coord.respond_to_pair(PeerId(uuid), accept);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn move_layout_node(
    state: State<'_, AppState>,
    peer_id: String,
    offset_x: f32,
    offset_y: f32,
) -> Result<DashboardStateDto, String> {
    let uuid = Uuid::parse_str(&peer_id).map_err(|e| e.to_string())?;
    state
        .coord
        .move_layout_node(PeerId(uuid), offset_x, offset_y);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn arrange_layout(state: State<'_, AppState>) -> DashboardStateDto {
    state.coord.arrange_layout();
    state.coord.snapshot()
}

#[tauri::command]
fn set_device_alias(
    state: State<'_, AppState>,
    peer_id: String,
    alias: String,
) -> Result<DashboardStateDto, String> {
    let uuid = Uuid::parse_str(&peer_id).map_err(|e| e.to_string())?;
    state.coord.set_device_alias(PeerId(uuid), alias);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn update_settings(
    state: State<'_, AppState>,
    settings: AppSettings,
) -> DashboardStateDto {
    state.coord.update_settings(settings);
    state.coord.snapshot()
}

#[tauri::command]
fn regenerate_pin(state: State<'_, AppState>) -> String {
    state.coord.regenerate_pin()
}

#[tauri::command]
async fn send_file_to_peer(
    state: State<'_, AppState>,
    peer_id: String,
    file_path: String,
) -> Result<(), String> {
    let uuid = Uuid::parse_str(&peer_id).map_err(|e| e.to_string())?;
    state
        .coord
        .send_file(PeerId(uuid), PathBuf::from(file_path))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn check_for_updates() -> Result<updater::UpdateInfo, String> {
    updater::check_github_release().await
}

#[tauri::command]
async fn install_update(
    app: tauri::AppHandle,
    asset_url: String,
    asset_name: String,
) -> Result<(), String> {
    updater::download_and_install_update(app, asset_url, asset_name).await
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter("info,noborder=debug")
        .init();

    tauri::Builder::default()
        // Windows skips our low-level keyboard hook while a window of this process
        // is focused and registered for raw input, which tao does by default.
        .device_event_filter(tauri::DeviceEventFilter::Always)
        .setup(|app| {
            let handle = app.handle().clone();
            let coord = tauri::async_runtime::block_on(Coordinator::init(handle))
                .expect("Failed to initialize NoBorder coordinator");
            app.manage(AppState { coord });

            if std::env::args().any(|a| a == "--minimized") {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }

            // System tray setup
            let show_item = MenuItem::with_id(app, "show", "Open NoBorder", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(win) = tray.app_handle().get_webview_window("main") {
                            let _ = win.unminimize();
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                })
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.unminimize();
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .build(app)?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_dashboard_state,
            request_permissions,
            pair_peer,
            disconnect_peer,
            respond_to_pair,
            move_layout_node,
            arrange_layout,
            set_device_alias,
            update_settings,
            regenerate_pin,
            send_file_to_peer,
            check_for_updates,
            install_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building NoBorder")
        .run(|app, event| match event {
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } if label == "main" => {
                api.prevent_close();
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Resized(_),
                ..
            } if label == "main" => {
                if let Some(win) = app.get_webview_window("main") {
                    if win.is_minimized().unwrap_or(false) {
                        let _ = win.hide();
                    }
                }
            }
            tauri::RunEvent::Exit => {
                noborder_input::stop_capture();
                noborder_input::release_all_modifiers();
            }
            _ => {}
        });
}
