use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use noborder_core::{DisplayInfo, KeyCode, Modifiers, MouseBtn};
use parking_lot::Mutex;
use tokio::sync::mpsc;

#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
mod bmp;
mod pointer;

static INJECTED: Mutex<pointer::InjectedPointer> = Mutex::new(pointer::InjectedPointer::new());

/// One display's pixels, RGBA.
pub struct Screenshot {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub const NOBORDER_EVENT_TAG: usize = 0x4E4F_424F;

#[derive(Debug, Clone)]
pub enum LocalInputEvent {
    MouseMove {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    MouseButton {
        button: MouseBtn,
        pressed: bool,
    },
    MouseScroll {
        dx: f32,
        dy: f32,
        is_pixel: bool,
    },
    Key {
        key: KeyCode,
        pressed: bool,
        modifiers: Modifiers,
    },
}

pub fn get_displays() -> Vec<DisplayInfo> {
    #[cfg(target_os = "windows")]
    return windows::get_displays();
    #[cfg(target_os = "macos")]
    return macos::get_displays();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return vec![DisplayInfo {
        id: 1,
        name: "Default".into(),
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
        scale_factor: 1.0,
        diagonal_mm: 0.0,
        is_primary: true,
    }];
}

pub fn has_input_permissions() -> bool {
    #[cfg(target_os = "macos")]
    return macos::has_input_permissions();
    #[cfg(not(target_os = "macos"))]
    return true;
}

pub fn is_screen_locked() -> bool {
    #[cfg(target_os = "windows")]
    return windows::is_screen_locked();
    #[cfg(target_os = "macos")]
    return macos::is_screen_locked();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return false;
}

pub fn request_input_permissions() -> bool {
    #[cfg(target_os = "macos")]
    return macos::request_input_permissions();
    #[cfg(not(target_os = "macos"))]
    return true;
}

pub fn start_capture(
    swallow_events: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<LocalInputEvent>,
) -> Result<()> {
    #[cfg(target_os = "windows")]
    return windows::start_capture(swallow_events, tx);
    #[cfg(target_os = "macos")]
    return macos::start_capture(swallow_events, tx);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (swallow_events, tx);
        Ok(())
    }
}

pub fn stop_capture() {
    #[cfg(target_os = "windows")]
    windows::stop_capture();
    #[cfg(target_os = "macos")]
    macos::stop_capture();
}

pub fn inject_mouse_move_abs(x: f32, y: f32) {
    let _dragging = INJECTED.lock().move_to(x, y);
    #[cfg(target_os = "windows")]
    windows::inject_mouse_move_abs(x, y);
    #[cfg(target_os = "macos")]
    macos::inject_mouse_move_abs(x, y, _dragging);
}

/// Puts the local cursor out of sight while this machine controls another one.
pub fn park_cursor() {
    #[cfg(target_os = "windows")]
    windows::park_cursor();
    #[cfg(target_os = "macos")]
    macos::park_cursor();
}

/// Lets the local mouse move the local cursor again.
pub fn unpark_cursor() {
    #[cfg(target_os = "macos")]
    macos::unpark_cursor();
}

pub fn cursor_position() -> Option<(f32, f32)> {
    #[cfg(target_os = "windows")]
    return windows::cursor_position();
    #[cfg(target_os = "macos")]
    return macos::cursor_position();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return None;
}

/// Pictures the display at `index` in [`get_displays`], scaled to `width` x `height`.
pub fn capture_display(index: usize, width: u32, height: u32) -> Result<Screenshot> {
    #[cfg(target_os = "windows")]
    return windows::capture_display(index, width, height);
    #[cfg(target_os = "macos")]
    return macos::capture_display(index, width, height);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (index, width, height);
        anyhow::bail!("Screenshots are not supported on this system")
    }
}

/// Types text as it is, whatever the keyboard layout. Keep `text` short and
/// free of line breaks and tabs, which are keys.
pub fn inject_text(text: &str) {
    #[cfg(target_os = "windows")]
    windows::inject_text(text);
    #[cfg(target_os = "macos")]
    macos::inject_text(text);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = text;
}

/// Sends `()` on `tx` whenever monitors are added, removed, resized or moved.
pub fn watch_displays(tx: mpsc::UnboundedSender<()>) {
    #[cfg(target_os = "windows")]
    windows::watch_displays(tx);
    #[cfg(target_os = "macos")]
    macos::watch_displays(tx);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = tx;
}

pub fn inject_mouse_button(button: MouseBtn, pressed: bool) {
    let _click_count = INJECTED.lock().button(button, pressed, Instant::now());
    #[cfg(target_os = "windows")]
    windows::inject_mouse_button(button, pressed);
    #[cfg(target_os = "macos")]
    macos::inject_mouse_button(button, pressed, _click_count);
}

/// Releases buttons a remote machine pressed here but never released.
pub fn release_injected_buttons() {
    let held = INJECTED.lock().held();
    for button in held {
        inject_mouse_button(button, false);
    }
}

pub fn inject_mouse_scroll(dx: f32, dy: f32, is_pixel: bool) {
    #[cfg(target_os = "windows")]
    windows::inject_mouse_scroll(dx, dy, is_pixel);
    #[cfg(target_os = "macos")]
    macos::inject_mouse_scroll(dx, dy, is_pixel);
}

pub fn inject_key(key: KeyCode, pressed: bool, modifiers: Modifiers) {
    #[cfg(target_os = "windows")]
    {
        let _ = modifiers;
        windows::inject_key(key, pressed);
    }
    #[cfg(target_os = "macos")]
    macos::inject_key(key, pressed, modifiers);
}

pub fn release_all_modifiers() {
    let empty = Modifiers::default();
    for key in [
        KeyCode::ShiftLeft,
        KeyCode::ShiftRight,
        KeyCode::ControlLeft,
        KeyCode::ControlRight,
        KeyCode::AltLeft,
        KeyCode::AltRight,
        KeyCode::MetaLeft,
        KeyCode::MetaRight,
    ] {
        inject_key(key, false, empty);
    }
}
