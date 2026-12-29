use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::mach_port::CFMachPortRef;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_foundation::string::CFString;
use core_graphics::display::{CGDisplay, CGPoint};
use core_graphics::event::{
    CallbackResult, CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventType, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use noborder_core::{DisplayInfo, KeyCode, Modifiers, MouseBtn};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::{LocalInputEvent, Screenshot, NOBORDER_EVENT_TAG};

static LAST_INJECTED_POS: Mutex<(f64, f64)> = Mutex::new((0.0, 0.0));
static TAP_RUN_LOOP: Mutex<Option<CFRunLoop>> = Mutex::new(None);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// The running event tap, so its own callback can switch it back on.
static TAP_PORT: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

pub fn stop_capture() {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
    if let Some(rl) = TAP_RUN_LOOP.lock().take() {
        rl.stop();
    }
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

pub fn has_input_permissions() -> bool {
    unsafe { AXIsProcessTrusted() || CGPreflightPostEventAccess() }
}

/// Triggers the native macOS Accessibility & Input Monitoring permission prompts
/// so NoBorder appears in System Settings → Privacy & Security.
pub fn request_input_permissions() -> bool {
    unsafe {
        if AXIsProcessTrusted() && CGPreflightPostEventAccess() {
            return true;
        }
        let key = CFString::new("AXTrustedCheckOptionPrompt");
        let val = CFBoolean::true_value();
        let opts = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), val.as_CFType())]);
        let ax = AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef());
        let post = CGRequestPostEventAccess();
        let _ = CGRequestListenEventAccess();
        ax || post
    }
}

pub fn is_screen_locked() -> bool {
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::CFString;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
    }

    unsafe {
        let dict_ref = CGSessionCopyCurrentDictionary();
        if dict_ref.is_null() {
            return false;
        }
        let dict: CFDictionary<CFString, CFType> = CFDictionary::wrap_under_create_rule(dict_ref);
        let key = CFString::new("CGSSessionScreenIsLocked");
        if let Some(val) = dict.find(&key) {
            if let Some(b) = val.downcast::<CFBoolean>() {
                return bool::from(b);
            }
        }
        false
    }
}

pub fn get_displays() -> Vec<DisplayInfo> {
    let Ok(ids) = CGDisplay::active_displays() else {
        return vec![];
    };
    let main_id = CGDisplay::main().id;
    ids.into_iter()
        .enumerate()
        .map(|(idx, id)| {
            let disp = CGDisplay::new(id);
            let bounds = disp.bounds();
            let scale = disp
                .display_mode()
                .map(|m| (m.pixel_width() as f32 / bounds.size.width as f32).max(1.0))
                .unwrap_or(1.0);
            DisplayInfo {
                id: (idx + 1) as u32,
                name: format!("Display {}", idx + 1),
                x: bounds.origin.x as f32,
                y: bounds.origin.y as f32,
                width: bounds.size.width as f32,
                height: bounds.size.height as f32,
                scale_factor: scale,
                diagonal_mm: {
                    let size = disp.screen_size();
                    size.width.hypot(size.height) as f32
                },
                is_primary: id == main_id,
            }
        })
        .collect()
}

/// Detaches the cursor from the mouse. Dropping mouse events in the tap is not
/// enough: the window server has already moved the cursor by then. Motion is
/// still reported to the tap while detached.
pub fn park_cursor() {
    let bounds = CGDisplay::main().bounds();
    let corner = CGPoint::new(
        bounds.origin.x + bounds.size.width - 1.0,
        bounds.origin.y + bounds.size.height - 1.0,
    );
    let _ = CGDisplay::warp_mouse_cursor_position(corner);
    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(false);
}

pub fn unpark_cursor() {
    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(true);
}

pub fn cursor_position() -> Option<(f32, f32)> {
    let src = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
    let at = CGEvent::new(src).ok()?.location();
    Some((at.x as f32, at.y as f32))
}

/// Uses the system's own tools, which keep working as Apple retires the
/// screen capture functions one macOS version after another.
pub fn capture_display(index: usize, width: u32, height: u32) -> Result<Screenshot> {
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        unsafe { CGRequestScreenCaptureAccess() };
        bail!(
            "This Mac has not allowed NoBorder to see its screen. Turn it on in System Settings, \
             Privacy & Security, Screen Recording, then restart NoBorder there"
        );
    }
    let displays = get_displays();
    if index >= displays.len() {
        bail!("There is no display {}", index + 1);
    }
    let file = ScratchFile::new("bmp");
    // `screencapture` numbers displays from 1 in the same order, main one first.
    run_tool("/usr/sbin/screencapture", &["-x", "-t", "bmp", "-D", &(index + 1).to_string()], &file)?;
    run_tool("/usr/bin/sips", &["-s", "format", "bmp", "-z", &height.to_string(), &width.to_string()], &file)?;
    let bmp = std::fs::read(&file.0).context("The screenshot could not be read")?;
    let shot = crate::bmp::decode(&bmp)?;
    if (shot.width, shot.height) != (width, height) {
        bail!("The screenshot came out as {}x{}", shot.width, shot.height);
    }
    Ok(shot)
}

struct ScratchFile(std::path::PathBuf);

impl ScratchFile {
    fn new(extension: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("noborder-shot-{}-{n}.{extension}", std::process::id());
        // The per-user temporary folder: other accounts cannot read it.
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for ScratchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_tool(tool: &str, args: &[&str], file: &ScratchFile) -> Result<()> {
    let output = std::process::Command::new(tool)
        .args(args)
        .arg(&file.0)
        .output()
        .with_context(|| format!("{tool} did not start"))?;
    if !output.status.success() {
        bail!("{tool} failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

static DISPLAY_CHANGES: std::sync::OnceLock<mpsc::UnboundedSender<()>> = std::sync::OnceLock::new();

extern "C" fn display_reconfigured(_display: u32, flags: u32, _user_info: *mut std::ffi::c_void) {
    const BEGIN_CONFIGURATION: u32 = 1;
    if flags & BEGIN_CONFIGURATION == 0 {
        if let Some(tx) = DISPLAY_CHANGES.get() {
            let _ = tx.send(());
        }
    }
}

pub fn watch_displays(tx: mpsc::UnboundedSender<()>) {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGDisplayRegisterReconfigurationCallback(
            callback: extern "C" fn(u32, u32, *mut std::ffi::c_void),
            user_info: *mut std::ffi::c_void,
        ) -> i32;
    }
    if DISPLAY_CHANGES.set(tx).is_ok() {
        unsafe { CGDisplayRegisterReconfigurationCallback(display_reconfigured, std::ptr::null_mut()) };
    }
}

pub fn start_capture(
    swallow_events: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<LocalInputEvent>,
) -> Result<()> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    // Never pop the macOS system modal automatically on startup; the UI banner
    // lets the user trigger `request_input_permissions()` when needed.
    std::thread::Builder::new()
        .name("noborder-mac-tap".into())
        .spawn(move || {
            while !has_input_permissions() {
                if STOP_REQUESTED.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                return;
            }

            let events_of_interest = vec![
                CGEventType::MouseMoved,
                CGEventType::LeftMouseDown,
                CGEventType::LeftMouseUp,
                CGEventType::RightMouseDown,
                CGEventType::RightMouseUp,
                CGEventType::OtherMouseDown,
                CGEventType::OtherMouseUp,
                CGEventType::LeftMouseDragged,
                CGEventType::RightMouseDragged,
                CGEventType::OtherMouseDragged,
                CGEventType::ScrollWheel,
                CGEventType::KeyDown,
                CGEventType::KeyUp,
                CGEventType::FlagsChanged,
            ];

            let tap = CGEventTap::new(
                CGEventTapLocation::Session,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                events_of_interest,
                move |_proxy, etype, event| {
                    // macOS switches off a tap that answered too slowly once, and
                    // sends nothing more until it is switched on again.
                    if matches!(etype, CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput) {
                        let port = TAP_PORT.load(Ordering::SeqCst);
                        if !port.is_null() && !STOP_REQUESTED.load(Ordering::SeqCst) {
                            warn!("macOS paused the input tap; resuming it");
                            unsafe { CGEventTapEnable(port as CFMachPortRef, true) };
                        }
                        return CallbackResult::Keep;
                    }
                    if STOP_REQUESTED.load(Ordering::Relaxed) {
                        return CallbackResult::Keep;
                    }
                    let user_data = event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
                    if user_data == NOBORDER_EVENT_TAG as i64 {
                        return CallbackResult::Keep;
                    }

                    let swallow = swallow_events.load(Ordering::Relaxed);
                    match etype {
                        CGEventType::MouseMoved
                        | CGEventType::LeftMouseDragged
                        | CGEventType::RightMouseDragged
                        | CGEventType::OtherMouseDragged => {
                            let loc = event.location();
                            let dx = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_X) as f32;
                            let dy = event.get_double_value_field(EventField::MOUSE_EVENT_DELTA_Y) as f32;
                            let _ = tx.send(LocalInputEvent::MouseMove {
                                x: loc.x as f32,
                                y: loc.y as f32,
                                dx,
                                dy,
                            });
                        }
                        CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => {
                            let _ = tx.send(LocalInputEvent::MouseButton {
                                button: MouseBtn::Left,
                                pressed: matches!(etype, CGEventType::LeftMouseDown),
                            });
                        }
                        CGEventType::RightMouseDown | CGEventType::RightMouseUp => {
                            let _ = tx.send(LocalInputEvent::MouseButton {
                                button: MouseBtn::Right,
                                pressed: matches!(etype, CGEventType::RightMouseDown),
                            });
                        }
                        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
                            let number = event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
                            let _ = tx.send(LocalInputEvent::MouseButton {
                                button: button_from_number(number),
                                pressed: matches!(etype, CGEventType::OtherMouseDown),
                            });
                        }
                        CGEventType::ScrollWheel => {
                            let dy = event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) as f32;
                            let dx = event.get_double_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2) as f32;
                            let _ = tx.send(LocalInputEvent::MouseScroll {
                                dx: dx / 10.0,
                                dy: dy / 10.0,
                                is_pixel: true,
                            });
                        }
                        CGEventType::KeyDown | CGEventType::KeyUp => {
                            let code = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                            let flags = event.get_flags();
                            let _ = tx.send(LocalInputEvent::Key {
                                key: mac_keycode_to_keycode(code),
                                pressed: matches!(etype, CGEventType::KeyDown),
                                modifiers: flags_to_modifiers(flags),
                            });
                        }
                        CGEventType::FlagsChanged => {
                            let code = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                            let flags = event.get_flags();
                            let mods = flags_to_modifiers(flags);
                            let key = mac_keycode_to_keycode(code);
                            if key == KeyCode::CapsLock {
                                // Reported once per toggle, not as a press and a release.
                                for pressed in [true, false] {
                                    let _ = tx.send(LocalInputEvent::Key { key, pressed, modifiers: mods });
                                }
                                return if swallow { CallbackResult::Drop } else { CallbackResult::Keep };
                            }
                            let pressed = match key {
                                KeyCode::ShiftLeft | KeyCode::ShiftRight => mods.shift,
                                KeyCode::ControlLeft | KeyCode::ControlRight => mods.ctrl,
                                KeyCode::AltLeft | KeyCode::AltRight => mods.alt,
                                KeyCode::MetaLeft | KeyCode::MetaRight => mods.meta,
                                _ => false,
                            };
                            let _ = tx.send(LocalInputEvent::Key {
                                key,
                                pressed,
                                modifiers: mods,
                            });
                        }
                        _ => {}
                    }

                    if swallow {
                        CallbackResult::Drop
                    } else {
                        CallbackResult::Keep
                    }
                },
            );
            let Ok(tap) = tap else {
                error!("Failed to create macOS CGEventTap — grant Accessibility & Input Monitoring permissions");
                return;
            };
            let Ok(source) = tap.mach_port().create_runloop_source(0) else {
                error!("Failed to attach the macOS CGEventTap");
                return;
            };
            let run_loop = CFRunLoop::get_current();
            run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
            let port = tap.mach_port().as_concrete_TypeRef() as *mut std::ffi::c_void;
            TAP_PORT.store(port, Ordering::SeqCst);
            tap.enable();
            *TAP_RUN_LOOP.lock() = Some(run_loop);
            info!("macOS CGEventTap active");
            if !STOP_REQUESTED.load(Ordering::SeqCst) {
                CFRunLoop::run_current();
            }
            *TAP_RUN_LOOP.lock() = None;
            // Unless a newer tap has taken over already.
            let _ = TAP_PORT.compare_exchange(port, std::ptr::null_mut(), Ordering::SeqCst, Ordering::SeqCst);
        })
        .map_err(|e| anyhow!("Failed to spawn macOS tap thread: {}", e))?;

    Ok(())
}

pub fn inject_mouse_move_abs(x: f32, y: f32, dragging: Option<MouseBtn>) {
    *LAST_INJECTED_POS.lock() = (x as f64, y as f64);
    let pt = CGPoint::new(x as f64, y as f64);
    let _ = CGDisplay::warp_mouse_cursor_position(pt);
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
        return;
    };
    let (etype, cg_btn) = match dragging {
        None => (CGEventType::MouseMoved, core_graphics::event::CGMouseButton::Left),
        Some(MouseBtn::Left) => (CGEventType::LeftMouseDragged, core_graphics::event::CGMouseButton::Left),
        Some(MouseBtn::Right) => (CGEventType::RightMouseDragged, core_graphics::event::CGMouseButton::Right),
        Some(_) => (CGEventType::OtherMouseDragged, core_graphics::event::CGMouseButton::Center),
    };
    if let Ok(ev) = CGEvent::new_mouse_event(src, etype, pt, cg_btn) {
        if let Some(button) = dragging {
            ev.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button_number(button));
        }
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, NOBORDER_EVENT_TAG as i64);
        ev.post(CGEventTapLocation::HID);
    }
}

pub fn inject_mouse_button(button: MouseBtn, pressed: bool, click_count: i64) {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
        return;
    };
    let (x, y) = *LAST_INJECTED_POS.lock();
    let cur = CGPoint::new(x, y);
    let (etype, cg_btn) = match (button, pressed) {
        (MouseBtn::Left, true) => (CGEventType::LeftMouseDown, core_graphics::event::CGMouseButton::Left),
        (MouseBtn::Left, false) => (CGEventType::LeftMouseUp, core_graphics::event::CGMouseButton::Left),
        (MouseBtn::Right, true) => (CGEventType::RightMouseDown, core_graphics::event::CGMouseButton::Right),
        (MouseBtn::Right, false) => (CGEventType::RightMouseUp, core_graphics::event::CGMouseButton::Right),
        (_, true) => (CGEventType::OtherMouseDown, core_graphics::event::CGMouseButton::Center),
        (_, false) => (CGEventType::OtherMouseUp, core_graphics::event::CGMouseButton::Center),
    };
    if let Ok(ev) = CGEvent::new_mouse_event(src, etype, cur, cg_btn) {
        ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_count);
        ev.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button_number(button));
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, NOBORDER_EVENT_TAG as i64);
        ev.post(CGEventTapLocation::HID);
    }
}

fn button_number(button: MouseBtn) -> i64 {
    match button {
        MouseBtn::Left => 0,
        MouseBtn::Right => 1,
        MouseBtn::Middle => 2,
        MouseBtn::Back => 3,
        MouseBtn::Forward => 4,
    }
}

fn button_from_number(number: i64) -> MouseBtn {
    match number {
        3 => MouseBtn::Back,
        4 => MouseBtn::Forward,
        _ => MouseBtn::Middle,
    }
}

pub fn inject_text(text: &str) {
    for pressed in [true, false] {
        let Ok(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
            return;
        };
        if let Ok(ev) = CGEvent::new_keyboard_event(src, 0, pressed) {
            ev.set_flags(CGEventFlags::CGEventFlagNull);
            ev.set_string(text);
            ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, NOBORDER_EVENT_TAG as i64);
            ev.post(CGEventTapLocation::HID);
        }
    }
}

pub fn inject_mouse_scroll(dx: f32, dy: f32, _is_pixel: bool) {
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
        return;
    };
    if let Ok(ev) = CGEvent::new_scroll_event(
        src,
        ScrollEventUnit::PIXEL,
        2,
        (dy * 12.0).round() as i32,
        (dx * 12.0).round() as i32,
        0,
    ) {
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, NOBORDER_EVENT_TAG as i64);
        ev.post(CGEventTapLocation::HID);
    }
}

/// macOS has no virtual keycode for media keys: they are `NX_SYSDEFINED` events
/// carrying an `NX_KEYTYPE_*` code (IOKit `ev_keymap.h`).
fn media_key_type(key: KeyCode) -> Option<isize> {
    Some(match key {
        KeyCode::VolumeUp => 0,
        KeyCode::VolumeDown => 1,
        KeyCode::VolumeMute => 7,
        KeyCode::MediaPlayPause => 16,
        KeyCode::MediaNext => 17,
        KeyCode::MediaPrev => 18,
        _ => return None,
    })
}

fn inject_media_key(key_type: isize, pressed: bool) {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    use objc2_core_graphics::{CGEvent, CGEventTapLocation};
    use objc2_foundation::NSPoint;

    const NX_SUBTYPE_AUX_CONTROL_BUTTONS: i16 = 8;
    let state: isize = if pressed { 0xA } else { 0xB };

    objc2::rc::autoreleasepool(|_| {
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::SystemDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags(state as usize * 0x100),
            0.0,
            0,
            None,
            NX_SUBTYPE_AUX_CONTROL_BUTTONS,
            (key_type << 16) | (state << 8),
            -1,
        );
        if let Some(cg_event) = event.and_then(|e| e.CGEvent()) {
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&cg_event));
        }
    });
}

pub fn inject_key(key: KeyCode, pressed: bool, modifiers: Modifiers) {
    if let Some(key_type) = media_key_type(key) {
        inject_media_key(key_type, pressed);
        return;
    }
    let Some(mac_code) = keycode_to_mac(key) else {
        return;
    };
    let Ok(src) = CGEventSource::new(CGEventSourceStateID::CombinedSessionState) else {
        return;
    };
    if let Ok(ev) = CGEvent::new_keyboard_event(src, mac_code, pressed) {
        let mut flags = CGEventFlags::CGEventFlagNull;
        if modifiers.shift {
            flags |= CGEventFlags::CGEventFlagShift;
        }
        if modifiers.ctrl {
            flags |= CGEventFlags::CGEventFlagControl;
        }
        if modifiers.alt {
            flags |= CGEventFlags::CGEventFlagAlternate;
        }
        if modifiers.meta {
            flags |= CGEventFlags::CGEventFlagCommand;
        }
        ev.set_flags(flags);
        ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, NOBORDER_EVENT_TAG as i64);
        ev.post(CGEventTapLocation::HID);
    }
}

fn flags_to_modifiers(flags: CGEventFlags) -> Modifiers {
    Modifiers {
        shift: flags.contains(CGEventFlags::CGEventFlagShift),
        ctrl: flags.contains(CGEventFlags::CGEventFlagControl),
        alt: flags.contains(CGEventFlags::CGEventFlagAlternate),
        meta: flags.contains(CGEventFlags::CGEventFlagCommand),
    }
}

fn mac_keycode_to_keycode(code: u16) -> KeyCode {
    match code {
        0 => KeyCode::KeyA, 11 => KeyCode::KeyB, 8 => KeyCode::KeyC, 2 => KeyCode::KeyD,
        14 => KeyCode::KeyE, 3 => KeyCode::KeyF, 5 => KeyCode::KeyG, 4 => KeyCode::KeyH,
        34 => KeyCode::KeyI, 38 => KeyCode::KeyJ, 40 => KeyCode::KeyK, 37 => KeyCode::KeyL,
        46 => KeyCode::KeyM, 45 => KeyCode::KeyN, 31 => KeyCode::KeyO, 35 => KeyCode::KeyP,
        12 => KeyCode::KeyQ, 15 => KeyCode::KeyR, 1 => KeyCode::KeyS, 17 => KeyCode::KeyT,
        32 => KeyCode::KeyU, 9 => KeyCode::KeyV, 13 => KeyCode::KeyW, 7 => KeyCode::KeyX,
        16 => KeyCode::KeyY, 6 => KeyCode::KeyZ,
        29 => KeyCode::Digit0, 18 => KeyCode::Digit1, 19 => KeyCode::Digit2,
        20 => KeyCode::Digit3, 21 => KeyCode::Digit4, 23 => KeyCode::Digit5,
        22 => KeyCode::Digit6, 26 => KeyCode::Digit7, 28 => KeyCode::Digit8,
        25 => KeyCode::Digit9,
        122 => KeyCode::F1, 120 => KeyCode::F2, 99 => KeyCode::F3, 118 => KeyCode::F4,
        96 => KeyCode::F5, 97 => KeyCode::F6, 98 => KeyCode::F7, 100 => KeyCode::F8,
        101 => KeyCode::F9, 109 => KeyCode::F10, 103 => KeyCode::F11, 111 => KeyCode::F12,
        53 => KeyCode::Escape, 48 => KeyCode::Tab, 57 => KeyCode::CapsLock,
        49 => KeyCode::Space, 36 => KeyCode::Enter, 51 => KeyCode::Backspace,
        117 => KeyCode::Delete, 115 => KeyCode::Home, 119 => KeyCode::End,
        116 => KeyCode::PageUp, 121 => KeyCode::PageDown,
        126 => KeyCode::ArrowUp, 125 => KeyCode::ArrowDown,
        123 => KeyCode::ArrowLeft, 124 => KeyCode::ArrowRight,
        56 => KeyCode::ShiftLeft, 60 => KeyCode::ShiftRight,
        59 => KeyCode::ControlLeft, 62 => KeyCode::ControlRight,
        58 => KeyCode::AltLeft, 61 => KeyCode::AltRight,
        55 => KeyCode::MetaLeft, 54 => KeyCode::MetaRight,
        27 => KeyCode::Minus, 24 => KeyCode::Equal,
        33 => KeyCode::BracketLeft, 30 => KeyCode::BracketRight,
        42 => KeyCode::Backslash, 41 => KeyCode::Semicolon,
        39 => KeyCode::Quote, 50 => KeyCode::Backquote,
        43 => KeyCode::Comma, 47 => KeyCode::Period, 44 => KeyCode::Slash,
        82 => KeyCode::Numpad0, 83 => KeyCode::Numpad1, 84 => KeyCode::Numpad2,
        85 => KeyCode::Numpad3, 86 => KeyCode::Numpad4, 87 => KeyCode::Numpad5,
        88 => KeyCode::Numpad6, 89 => KeyCode::Numpad7, 91 => KeyCode::Numpad8,
        92 => KeyCode::Numpad9,
        65 => KeyCode::NumpadDecimal, 67 => KeyCode::NumpadMultiply,
        69 => KeyCode::NumpadAdd, 75 => KeyCode::NumpadDivide,
        76 => KeyCode::NumpadEnter, 78 => KeyCode::NumpadSubtract,
        105 => KeyCode::PrintScreen, 107 => KeyCode::ScrollLock, 113 => KeyCode::Pause,
        // "Help" on older Mac keyboards sits where PCs have Insert.
        114 => KeyCode::Insert,
        other => KeyCode::Unknown(other as u32),
    }
}

fn keycode_to_mac(key: KeyCode) -> Option<u16> {
    Some(match key {
        KeyCode::KeyA => 0, KeyCode::KeyB => 11, KeyCode::KeyC => 8, KeyCode::KeyD => 2,
        KeyCode::KeyE => 14, KeyCode::KeyF => 3, KeyCode::KeyG => 5, KeyCode::KeyH => 4,
        KeyCode::KeyI => 34, KeyCode::KeyJ => 38, KeyCode::KeyK => 40, KeyCode::KeyL => 37,
        KeyCode::KeyM => 46, KeyCode::KeyN => 45, KeyCode::KeyO => 31, KeyCode::KeyP => 35,
        KeyCode::KeyQ => 12, KeyCode::KeyR => 15, KeyCode::KeyS => 1, KeyCode::KeyT => 17,
        KeyCode::KeyU => 32, KeyCode::KeyV => 9, KeyCode::KeyW => 13, KeyCode::KeyX => 7,
        KeyCode::KeyY => 16, KeyCode::KeyZ => 6,
        KeyCode::Digit0 => 29, KeyCode::Digit1 => 18, KeyCode::Digit2 => 19,
        KeyCode::Digit3 => 20, KeyCode::Digit4 => 21, KeyCode::Digit5 => 23,
        KeyCode::Digit6 => 22, KeyCode::Digit7 => 26, KeyCode::Digit8 => 28,
        KeyCode::Digit9 => 25,
        KeyCode::F1 => 122, KeyCode::F2 => 120, KeyCode::F3 => 99, KeyCode::F4 => 118,
        KeyCode::F5 => 96, KeyCode::F6 => 97, KeyCode::F7 => 98, KeyCode::F8 => 100,
        KeyCode::F9 => 101, KeyCode::F10 => 109, KeyCode::F11 => 103, KeyCode::F12 => 111,
        KeyCode::Escape => 53, KeyCode::Tab => 48, KeyCode::CapsLock => 57,
        KeyCode::Space => 49, KeyCode::Enter => 36, KeyCode::Backspace => 51,
        KeyCode::Delete => 117, KeyCode::Home => 115, KeyCode::End => 119,
        KeyCode::PageUp => 116, KeyCode::PageDown => 121,
        KeyCode::ArrowUp => 126, KeyCode::ArrowDown => 125,
        KeyCode::ArrowLeft => 123, KeyCode::ArrowRight => 124,
        KeyCode::ShiftLeft => 56, KeyCode::ShiftRight => 60,
        KeyCode::ControlLeft => 59, KeyCode::ControlRight => 62,
        KeyCode::AltLeft => 58, KeyCode::AltRight => 61,
        KeyCode::MetaLeft => 55, KeyCode::MetaRight => 54,
        KeyCode::Minus => 27, KeyCode::Equal => 24,
        KeyCode::BracketLeft => 33, KeyCode::BracketRight => 30,
        KeyCode::Backslash => 42, KeyCode::Semicolon => 41,
        KeyCode::Quote => 39, KeyCode::Backquote => 50,
        KeyCode::Comma => 43, KeyCode::Period => 47, KeyCode::Slash => 44,
        KeyCode::Numpad0 => 82, KeyCode::Numpad1 => 83, KeyCode::Numpad2 => 84,
        KeyCode::Numpad3 => 85, KeyCode::Numpad4 => 86, KeyCode::Numpad5 => 87,
        KeyCode::Numpad6 => 88, KeyCode::Numpad7 => 89, KeyCode::Numpad8 => 91,
        KeyCode::Numpad9 => 92,
        KeyCode::NumpadDecimal => 65, KeyCode::NumpadMultiply => 67,
        KeyCode::NumpadAdd => 69, KeyCode::NumpadDivide => 75,
        KeyCode::NumpadEnter => 76, KeyCode::NumpadSubtract => 78,
        // Macs treat these PC keys as F13, F14 and F15.
        KeyCode::PrintScreen => 105, KeyCode::ScrollLock => 107, KeyCode::Pause => 113,
        KeyCode::Insert => 114,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_a_mac_sends_is_the_key_it_types() {
        let known: Vec<_> = (0..128u16)
            .map(|code| (code, mac_keycode_to_keycode(code)))
            .filter(|(_, key)| !matches!(key, KeyCode::Unknown(_)))
            .collect();
        assert!(known.len() > 100, "{}", known.len());
        for (code, key) in known {
            assert_eq!(keycode_to_mac(key), Some(code), "{key:?}");
        }
    }

    #[test]
    fn side_buttons_are_not_middle_clicks() {
        for button in [MouseBtn::Middle, MouseBtn::Back, MouseBtn::Forward] {
            assert_eq!(button_from_number(button_number(button)), button);
        }
    }
}
