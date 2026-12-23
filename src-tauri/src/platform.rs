use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::Result;
use noborder_clipboard::ClipboardContent;
use noborder_core::{DisplayInfo, KeyCode, Modifiers, MouseBtn};
use noborder_input::LocalInputEvent;
use tokio::sync::mpsc;

/// Everything the coordinator asks of the operating system. The app runs on
/// [`OsPlatform`]; tests run two coordinators against in-memory fakes.
pub trait Platform: Send + Sync + 'static {
    fn displays(&self) -> Vec<DisplayInfo>;
    fn watch_displays(&self, tx: mpsc::UnboundedSender<()>);
    fn has_input_permissions(&self) -> bool;
    fn is_screen_locked(&self) -> bool;

    fn start_capture(
        &self,
        swallow: Arc<AtomicBool>,
        tx: mpsc::UnboundedSender<LocalInputEvent>,
    ) -> Result<()>;
    fn stop_capture(&self);

    fn park_cursor(&self);
    fn move_cursor(&self, x: f32, y: f32);
    fn mouse_button(&self, button: MouseBtn, pressed: bool);
    fn scroll(&self, dx: f32, dy: f32, is_pixel: bool);
    fn key(&self, key: KeyCode, pressed: bool, modifiers: Modifiers);
    fn release_modifiers(&self);
    fn release_buttons(&self);

    fn clipboard_change_count(&self) -> u64;
    fn read_clipboard(&self) -> Option<ClipboardContent>;
    fn write_clipboard(&self, content: ClipboardContent) -> Result<()>;

    fn set_autostart(&self, enabled: bool) -> Result<(), String>;
}

pub struct OsPlatform;

impl Platform for OsPlatform {
    fn displays(&self) -> Vec<DisplayInfo> {
        noborder_input::get_displays()
    }

    fn watch_displays(&self, tx: mpsc::UnboundedSender<()>) {
        noborder_input::watch_displays(tx);
    }

    fn has_input_permissions(&self) -> bool {
        noborder_input::has_input_permissions()
    }

    fn is_screen_locked(&self) -> bool {
        noborder_input::is_screen_locked()
    }

    fn start_capture(
        &self,
        swallow: Arc<AtomicBool>,
        tx: mpsc::UnboundedSender<LocalInputEvent>,
    ) -> Result<()> {
        noborder_input::start_capture(swallow, tx)
    }

    fn stop_capture(&self) {
        noborder_input::stop_capture();
    }

    fn park_cursor(&self) {
        noborder_input::park_cursor();
    }

    fn move_cursor(&self, x: f32, y: f32) {
        noborder_input::inject_mouse_move_abs(x, y);
    }

    fn mouse_button(&self, button: MouseBtn, pressed: bool) {
        noborder_input::inject_mouse_button(button, pressed);
    }

    fn scroll(&self, dx: f32, dy: f32, is_pixel: bool) {
        noborder_input::inject_mouse_scroll(dx, dy, is_pixel);
    }

    fn key(&self, key: KeyCode, pressed: bool, modifiers: Modifiers) {
        noborder_input::inject_key(key, pressed, modifiers);
    }

    fn release_modifiers(&self) {
        noborder_input::release_all_modifiers();
    }

    fn release_buttons(&self) {
        noborder_input::release_injected_buttons();
    }

    fn clipboard_change_count(&self) -> u64 {
        noborder_clipboard::change_count()
    }

    fn read_clipboard(&self) -> Option<ClipboardContent> {
        noborder_clipboard::read()
    }

    fn write_clipboard(&self, content: ClipboardContent) -> Result<()> {
        noborder_clipboard::write(content)
    }

    fn set_autostart(&self, enabled: bool) -> Result<(), String> {
        crate::autostart::set_autostart(enabled)
    }
}
