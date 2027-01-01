mod agent;
mod autostart;
mod coordinator;
mod mcp;
mod notify;
mod platform;
mod send_to;
mod tray_update;
mod updater;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use coordinator::{AppSettings, Config, Coordinator, DashboardStateDto, UiEvent};
use noborder_core::PeerId;
use noborder_net::DEFAULT_PORT;
use platform::OsPlatform;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State, WebviewWindowBuilder,
};
use uuid::Uuid;

const MAIN_WINDOW: &str = "main";
const AGENT_WINDOW: &str = "agent";
/// Next to the UDP port the machines talk to each other on.
const AGENT_PORT: u16 = DEFAULT_PORT + 1;
/// Strangers on the network must not be able to keep popping the window open.
const PAIR_WINDOW_COOLDOWN: Duration = Duration::from_secs(30);

struct AppState {
    coord: Arc<Coordinator>,
}

fn peer_id(raw: &str) -> Result<PeerId, String> {
    Uuid::parse_str(raw).map(PeerId).map_err(|e| e.to_string())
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
fn disconnect_peer(state: State<'_, AppState>, peer_id: String) -> Result<DashboardStateDto, String> {
    state.coord.disconnect_peer(self::peer_id(&peer_id)?);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn forget_peer(state: State<'_, AppState>, peer_id: String) -> Result<DashboardStateDto, String> {
    state.coord.forget_peer(self::peer_id(&peer_id)?);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn respond_to_pair(
    state: State<'_, AppState>,
    peer_id: String,
    accept: bool,
) -> Result<DashboardStateDto, String> {
    state.coord.respond_to_pair(self::peer_id(&peer_id)?, accept);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn move_layout_node(
    state: State<'_, AppState>,
    peer_id: String,
    offset_x: f32,
    offset_y: f32,
) -> Result<DashboardStateDto, String> {
    state
        .coord
        .move_layout_node(self::peer_id(&peer_id)?, offset_x, offset_y);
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
    state.coord.set_device_alias(self::peer_id(&peer_id)?, alias);
    Ok(state.coord.snapshot())
}

#[tauri::command]
async fn update_settings(state: State<'_, AppState>, settings: AppSettings) -> Result<DashboardStateDto, String> {
    state.coord.update_settings(settings);
    state.coord.apply_agent_server().await;
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn set_agent_allowed(
    state: State<'_, AppState>,
    peer_id: String,
    allowed: bool,
) -> Result<DashboardStateDto, String> {
    state.coord.set_agent_allowed(self::peer_id(&peer_id)?, allowed);
    Ok(state.coord.snapshot())
}

#[tauri::command]
fn stop_agents(state: State<'_, AppState>) {
    state.coord.stop_agents();
}

#[tauri::command]
fn dismiss_notice(state: State<'_, AppState>) -> DashboardStateDto {
    state.coord.dismiss_notice();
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
    state
        .coord
        .send_file(self::peer_id(&peer_id)?, PathBuf::from(file_path))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn check_for_updates() -> Result<updater::UpdateInfo, String> {
    updater::check_github_release().await
}

#[tauri::command]
async fn install_update(
    app: AppHandle,
    asset_url: String,
    asset_name: String,
    signature_url: String,
) -> Result<(), String> {
    updater::download_and_install_update(app, asset_url, asset_name, signature_url).await
}

/// The window, WebView included, only exists while it is on screen. In the tray
/// the app is just the coordinator, which is what keeps it small.
fn open_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window(MAIN_WINDOW) {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return;
    }
    create_main_window(app, true);
}

/// Shows a pairing request even if the app sits in the tray, without taking the
/// keyboard away from whatever the user is typing in.
fn show_pair_request(app: &AppHandle, last_opened: &Mutex<Option<Instant>>) {
    if let Some(win) = app.get_webview_window(MAIN_WINDOW) {
        let _ = win.request_user_attention(Some(tauri::UserAttentionType::Critical));
        return;
    }
    let mut last = last_opened.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|at| at.elapsed() < PAIR_WINDOW_COOLDOWN) {
        return;
    }
    *last = Some(Instant::now());
    create_main_window(app, false);
}

fn create_main_window(app: &AppHandle, focused: bool) {
    let app = app.clone();
    // Off the event-loop thread: creating a WebView from it deadlocks on Windows.
    tauri::async_runtime::spawn(async move {
        let Some(config) = app.config().app.windows.iter().find(|w| w.label == MAIN_WINDOW) else {
            return;
        };
        // Handing the page its state up front lets the first paint be the dashboard.
        let state = serde_json::to_string(&app.state::<AppState>().coord.snapshot())
            .unwrap_or_else(|_| "null".into());
        let built = WebviewWindowBuilder::from_config(&app, config).and_then(|b| {
            b.focused(focused)
                .initialization_script(format!("window.__NOBORDER_STATE__ = {state};"))
                .build()
        });
        match built {
            Ok(win) => {
                if !focused {
                    let _ = win.request_user_attention(Some(tauri::UserAttentionType::Critical));
                }
                app.state::<AppState>().coord.set_ui_visible(true);
            }
            Err(e) => tracing::warn!("Could not open the window: {}", e),
        }
    });
}

/// A small sign on top of everything, with a Stop button, for as long as an AI
/// agent is using this machine. It never takes the keyboard.
fn show_agent_sign(app: &AppHandle, agent: Option<String>) {
    const WIDTH: f64 = 380.0;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let Some(name) = agent else {
            if let Some(win) = app.get_webview_window(AGENT_WINDOW) {
                let _ = win.close();
            }
            return;
        };
        let left = app.primary_monitor().ok().flatten().map_or(0.0, |monitor| {
            let area = monitor.position().to_logical::<f64>(monitor.scale_factor());
            let size = monitor.size().to_logical::<f64>(monitor.scale_factor());
            area.x + (size.width - WIDTH) / 2.0
        });
        let name = serde_json::to_string(&name).unwrap_or_else(|_| "null".into());
        let built = WebviewWindowBuilder::new(&app, AGENT_WINDOW, tauri::WebviewUrl::default())
            .title("NoBorder agent")
            .inner_size(WIDTH, 40.0)
            .position(left, 0.0)
            .resizable(false)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .focusable(false)
            .initialization_script(format!("window.__NOBORDER_AGENT__ = {name};"))
            .build();
        if let Err(e) = built {
            tracing::warn!("Could not show that an agent is active: {}", e);
        }
    });
}

/// NOBORDER_DATA_DIR runs a second, separate instance (development, tests).
fn separate_data_dir() -> Option<PathBuf> {
    std::env::var_os("NOBORDER_DATA_DIR").map(PathBuf::from)
}

fn state_dir() -> PathBuf {
    separate_data_dir().map(|dir| dir.join("state")).unwrap_or_else(|| {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder")
    })
}

/// An installed app has no console, so what happened is also kept in
/// `noborder.log` next to the settings, with the previous run's in `.old`.
fn start_logging() {
    use tracing_subscriber::fmt::writer::MakeWriterExt;

    const KEPT_BYTES: u64 = 2 * 1024 * 1024;
    let dir = state_dir();
    let path = dir.join("noborder.log");
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::metadata(&path).is_ok_and(|log| log.len() > KEPT_BYTES) {
        let _ = std::fs::rename(&path, dir.join("noborder.log.old"));
    }
    let logs = tracing_subscriber::fmt().with_env_filter("info,noborder=debug");
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => logs.with_ansi(false).with_writer(Mutex::new(file).and(std::io::stderr)).init(),
        Err(_) => logs.init(),
    }
}

fn start_coordinator(app: &AppHandle) -> anyhow::Result<Arc<Coordinator>> {
    let data_dir = separate_data_dir();
    let in_data_dir = |name: &str| data_dir.as_ref().map(|dir| dir.join(name));
    let download_dir = in_data_dir("downloads").unwrap_or_else(|| {
        dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("NoBorder")
    });
    let clipboard_dir = in_data_dir("clipboard")
        .unwrap_or_else(|| std::env::temp_dir().join("NoBorder-clipboard"));

    let ui = app.clone();
    let pair_window_opened = Mutex::new(None);
    let notifier = notify::Notifier::default();
    let on_ui_event = Box::new(move |event| {
        if matches!(event, UiEvent::PairRequest) {
            show_pair_request(&ui, &pair_window_opened);
            return;
        }
        if let UiEvent::FileDone(file) = event {
            notifier.add(&ui, file);
            return;
        }
        if let UiEvent::AgentActive(agent) = event {
            show_agent_sign(&ui, agent);
            return;
        }
        // Nobody to tell while we sit in the tray.
        if ui.get_webview_window(MAIN_WINDOW).is_none() {
            return;
        }
        match event {
            UiEvent::StateChanged => {
                if let Some(state) = ui.try_state::<AppState>() {
                    let _ = ui.emit("noborder://state", state.coord.snapshot());
                }
            }
            UiEvent::PairRequest | UiEvent::FileDone(_) | UiEvent::AgentActive(_) => {}
            UiEvent::FileProgress(progress) => {
                let _ = ui.emit("noborder://file-progress", progress);
            }
        }
    });

    tauri::async_runtime::block_on(Coordinator::init(Config {
        state_dir: state_dir(),
        download_dir,
        clipboard_dir,
        port: DEFAULT_PORT,
        discovery: true,
        agent_port: AGENT_PORT,
        platform: Arc::new(OsPlatform),
        on_ui_event,
    }))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if send_to::run_command(&state_dir()) {
        return;
    }
    start_logging();

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        // Windows skips our low-level keyboard hook while a window of this process
        // is focused and registered for raw input, which tao does by default.
        .device_event_filter(tauri::DeviceEventFilter::Always)
        .setup(|app| {
            let coord = start_coordinator(app.handle())?;
            tauri::async_runtime::spawn(send_to::serve(
                Arc::clone(&coord),
                state_dir(),
                separate_data_dir().is_none(),
            ));
            app.manage(AppState { coord });

            if !std::env::args().any(|a| a == "--minimized") {
                open_main_window(app.handle());
            }

            let show_item = MenuItem::with_id(app, "show", "Open NoBorder", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let update_item =
                MenuItem::with_id(app, tray_update::MENU_ID, tray_update::CHECK, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_item, &update_item, &quit_item])?;
            let update_item = tray_update::UpdateItem::new(update_item);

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
                        open_main_window(tray.app_handle());
                    }
                })
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => open_main_window(app),
                    tray_update::MENU_ID => update_item.clicked(app),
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
            forget_peer,
            respond_to_pair,
            move_layout_node,
            arrange_layout,
            set_device_alias,
            update_settings,
            set_agent_allowed,
            stop_agents,
            dismiss_notice,
            regenerate_pin,
            send_file_to_peer,
            check_for_updates,
            install_update,
        ])
        .build(tauri::generate_context!())
        .expect("error while building NoBorder")
        .run(|app, event| match event {
            // Minimizing sends the app to the tray, same as closing the window.
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Resized(_),
                ..
            } if label == MAIN_WINDOW => {
                if let Some(win) = app.get_webview_window(MAIN_WINDOW) {
                    if win.is_minimized().unwrap_or(false) {
                        let _ = win.close();
                    }
                }
            }
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } if label == MAIN_WINDOW => {
                app.state::<AppState>().coord.set_ui_visible(false);
            }
            // Closing the last window is not quitting; only the tray's Quit is.
            tauri::RunEvent::ExitRequested { api, code: None, .. } => api.prevent_exit(),
            tauri::RunEvent::Exit => {
                if separate_data_dir().is_none() {
                    send_to::remove_menu();
                }
                noborder_input::stop_capture();
                noborder_input::unpark_cursor();
                noborder_input::release_all_modifiers();
                let coord = Arc::clone(&app.state::<AppState>().coord);
                tauri::async_runtime::block_on(coord.shutdown());
            }
            _ => {}
        });
}
