use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, OnceLock};
use std::thread::JoinHandle;

use anyhow::{anyhow, Result};
use noborder_core::{DisplayInfo, KeyCode, Modifiers, MouseBtn};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tracing::{error, info};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, HDC, HMONITOR, MONITORINFOEXW, SRCCOPY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI, MDT_RAW_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{LocalInputEvent, Screenshot, NOBORDER_EVENT_TAG};

struct HookState {
    swallow: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<LocalInputEvent>,
    last_pos: Mutex<Option<(i32, i32)>>,
}

static HOOK_STATE: OnceLock<HookState> = OnceLock::new();

struct HookThread {
    id: u32,
    handle: JoinHandle<()>,
}

static HOOK_THREAD: Mutex<Option<HookThread>> = Mutex::new(None);

pub fn is_screen_locked() -> bool {
    unsafe {
        use windows_sys::Win32::System::StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
        };
        let hdesk = OpenInputDesktop(0, 0, 0x0001);
        if hdesk.is_null() {
            return true;
        }
        let mut buf = [0u16; 64];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            hdesk,
            UOI_NAME as i32,
            buf.as_mut_ptr() as *mut _,
            (buf.len() * 2) as u32,
            &mut needed,
        );
        CloseDesktop(hdesk);
        if ok == 0 {
            return false;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let name = String::from_utf16_lossy(&buf[..len]);
        !name.eq_ignore_ascii_case("Default")
    }
}

pub fn get_displays() -> Vec<DisplayInfo> {
    let mut displays: Vec<DisplayInfo> = Vec::new();
    unsafe {
        let ptr = &mut displays as *mut Vec<DisplayInfo> as LPARAM;
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(monitor_enum_proc), ptr);
    }
    if displays.is_empty() {
        displays.push(DisplayInfo {
            id: 1,
            name: "Primary".into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale_factor: 1.0,
            diagonal_mm: 0.0,
            is_primary: true,
        });
    }
    displays
}

unsafe extern "system" fn monitor_enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam as *mut Vec<DisplayInfo>);
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    if GetMonitorInfoW(hmon, &mut info as *mut _ as *mut _) != 0 {
        let mut dpi_x: u32 = 96;
        let mut dpi_y: u32 = 96;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = (dpi_x as f32 / 96.0).max(1.0);

        let r = info.monitorInfo.rcMonitor;
        // WH_MOUSE_LL and SetCursorPos operate in virtual screen coordinates matching rcMonitor directly.
        let w = (r.right - r.left) as f32;
        let h = (r.bottom - r.top) as f32;
        let x = r.left as f32;
        let y = r.top as f32;

        // Raw DPI comes from the size the monitor itself reports.
        let (mut raw_x, mut raw_y) = (0u32, 0u32);
        let known = GetDpiForMonitor(hmon, MDT_RAW_DPI, &mut raw_x, &mut raw_y) == 0 && raw_x > 0 && raw_y > 0;
        let diagonal_mm = if known {
            (w / raw_x as f32).hypot(h / raw_y as f32) * 25.4
        } else {
            0.0
        };

        let name_len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let name = String::from_utf16_lossy(&info.szDevice[..name_len]);
        let is_primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

        list.push(DisplayInfo {
            id: (list.len() + 1) as u32,
            name,
            x,
            y,
            width: w,
            height: h,
            scale_factor: scale,
            diagonal_mm,
            is_primary,
        });
    }
    1
}

pub fn start_capture(
    swallow_events: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<LocalInputEvent>,
) -> Result<()> {
    let mut running = HOOK_THREAD.lock();
    if running.is_some() {
        return Ok(());
    }
    let state = HOOK_STATE.get_or_init(|| HookState {
        swallow: swallow_events,
        tx,
        last_pos: Mutex::new(None),
    });
    *state.last_pos.lock() = None;

    let (ready_tx, ready_rx) = std_mpsc::channel::<u32>();
    let handle = std::thread::Builder::new()
        .name("noborder-win-hook".into())
        .spawn(move || unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let mouse_hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), std::ptr::null_mut(), 0);
            let kbd_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kbd_hook_proc), std::ptr::null_mut(), 0);
            if mouse_hook.is_null() || kbd_hook.is_null() {
                error!("Failed to install Windows low-level input hooks");
                for hook in [mouse_hook, kbd_hook] {
                    if !hook.is_null() {
                        UnhookWindowsHookEx(hook);
                    }
                }
                return;
            }
            info!("Windows low-level mouse & keyboard hooks active");

            let mut msg: MSG = std::mem::zeroed();
            // Creates the message queue, so a WM_QUIT from stop_capture can't get lost.
            PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
            let _ = ready_tx.send(GetCurrentThreadId());
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            UnhookWindowsHookEx(mouse_hook);
            UnhookWindowsHookEx(kbd_hook);
        })
        .map_err(|e| anyhow!("Failed to spawn Windows hook thread: {}", e))?;

    let id = ready_rx
        .recv()
        .map_err(|_| anyhow!("Windows refused the low-level input hooks"))?;
    *running = Some(HookThread { id, handle });
    Ok(())
}

pub fn stop_capture() {
    if let Some(thread) = HOOK_THREAD.lock().take() {
        unsafe { PostThreadMessageW(thread.id, WM_QUIT, 0, 0) };
        let _ = thread.handle.join();
    }
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let ms = &*(lparam as *const MSLLHOOKSTRUCT);
        if ms.dwExtraInfo == NOBORDER_EVENT_TAG {
            if wparam as u32 == WM_MOUSEMOVE {
                if let Some(state) = HOOK_STATE.get() {
                    *state.last_pos.lock() = Some((ms.pt.x, ms.pt.y));
                }
            }
            return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
        }

        if let Some(state) = HOOK_STATE.get() {
            let swallow = state.swallow.load(Ordering::Relaxed);
            let msg = wparam as u32;

            match msg {
                WM_MOUSEMOVE => {
                    let mut last = state.last_pos.lock();
                    let (dx, dy) = if let Some((lx, ly)) = *last {
                        ((ms.pt.x - lx) as f32, (ms.pt.y - ly) as f32)
                    } else {
                        (0.0, 0.0)
                    };

                    if swallow {
                        // Because we return 1, the OS cursor stays at `last` (wherever it was
                        // actually parked). Never drop moves based on a fixed center assumption.
                        if last.is_none() {
                            *last = Some((ms.pt.x, ms.pt.y));
                        }
                        if dx != 0.0 || dy != 0.0 {
                            let _ = state.tx.send(LocalInputEvent::MouseMove {
                                x: ms.pt.x as f32,
                                y: ms.pt.y as f32,
                                dx,
                                dy,
                            });
                        }
                        return 1;
                    }

                    *last = Some((ms.pt.x, ms.pt.y));

                    let _ = state.tx.send(LocalInputEvent::MouseMove {
                        x: ms.pt.x as f32,
                        y: ms.pt.y as f32,
                        dx,
                        dy,
                    });
                }
                WM_LBUTTONDOWN | WM_LBUTTONUP => {
                    let _ = state.tx.send(LocalInputEvent::MouseButton {
                        button: MouseBtn::Left,
                        pressed: msg == WM_LBUTTONDOWN,
                    });
                    if swallow {
                        return 1;
                    }
                }
                WM_RBUTTONDOWN | WM_RBUTTONUP => {
                    let _ = state.tx.send(LocalInputEvent::MouseButton {
                        button: MouseBtn::Right,
                        pressed: msg == WM_RBUTTONDOWN,
                    });
                    if swallow {
                        return 1;
                    }
                }
                WM_MBUTTONDOWN | WM_MBUTTONUP => {
                    let _ = state.tx.send(LocalInputEvent::MouseButton {
                        button: MouseBtn::Middle,
                        pressed: msg == WM_MBUTTONDOWN,
                    });
                    if swallow {
                        return 1;
                    }
                }
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    let xbutton = (ms.mouseData >> 16) as u16;
                    let button = if xbutton == 1 {
                        MouseBtn::Back
                    } else {
                        MouseBtn::Forward
                    };
                    let _ = state.tx.send(LocalInputEvent::MouseButton {
                        button,
                        pressed: msg == WM_XBUTTONDOWN,
                    });
                    if swallow {
                        return 1;
                    }
                }
                WM_MOUSEWHEEL => {
                    let delta = ((ms.mouseData >> 16) as i16) as f32 / WHEEL_DELTA as f32;
                    let _ = state.tx.send(LocalInputEvent::MouseScroll {
                        dx: 0.0,
                        dy: delta,
                        is_pixel: false,
                    });
                    if swallow {
                        return 1;
                    }
                }
                WM_MOUSEHWHEEL => {
                    let delta = ((ms.mouseData >> 16) as i16) as f32 / WHEEL_DELTA as f32;
                    let _ = state.tx.send(LocalInputEvent::MouseScroll {
                        dx: delta,
                        dy: 0.0,
                        is_pixel: false,
                    });
                    if swallow {
                        return 1;
                    }
                }
                _ => {}
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

unsafe extern "system" fn kbd_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kb = &*(lparam as *const KBDLLHOOKSTRUCT);
        if kb.dwExtraInfo == NOBORDER_EVENT_TAG {
            return CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam);
        }

        if let Some(state) = HOOK_STATE.get() {
            let swallow = state.swallow.load(Ordering::Relaxed);
            let msg = wparam as u32;
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let key = vk_to_keycode(kb.vkCode, kb.flags & LLKHF_EXTENDED != 0);

            let mut current_mods = Modifiers {
                shift: (GetAsyncKeyState(VK_SHIFT as i32) as u16 & 0x8000) != 0,
                ctrl: (GetAsyncKeyState(VK_CONTROL as i32) as u16 & 0x8000) != 0,
                alt: (GetAsyncKeyState(VK_MENU as i32) as u16 & 0x8000) != 0,
                meta: ((GetAsyncKeyState(VK_LWIN as i32) | GetAsyncKeyState(VK_RWIN as i32))
                    as u16
                    & 0x8000)
                    != 0,
            };
            match key {
                KeyCode::ShiftLeft | KeyCode::ShiftRight => current_mods.shift = pressed,
                KeyCode::ControlLeft | KeyCode::ControlRight => current_mods.ctrl = pressed,
                KeyCode::AltLeft | KeyCode::AltRight => current_mods.alt = pressed,
                KeyCode::MetaLeft | KeyCode::MetaRight => current_mods.meta = pressed,
                _ => {}
            }

            let _ = state.tx.send(LocalInputEvent::Key {
                key,
                pressed,
                modifiers: current_mods,
            });

            if swallow {
                return 1;
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

/// Parks the cursor on the last pixel of the rightmost monitor, where only one
/// pixel of the arrow shows. The hook swallows local motion while we control
/// another machine, so it stays there, and the hook still reports motion past
/// the screen edge, so no movement is lost. Changing the system cursor instead
/// (`SPI_SETCURSORS`) broadcasts to every window and stalls input for 100ms+.
pub fn park_cursor() {
    let displays = get_displays();
    let Some(rightmost) = displays
        .iter()
        .max_by(|a, b| (a.x + a.width).total_cmp(&(b.x + b.width)))
    else {
        return;
    };
    inject_mouse_move_abs(
        rightmost.x + rightmost.width - 1.0,
        rightmost.y + rightmost.height - 1.0,
    );
}

pub fn cursor_position() -> Option<(f32, f32)> {
    let mut point = POINT { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x as f32, point.y as f32))
}

pub fn capture_display(index: usize, width: u32, height: u32) -> Result<Screenshot> {
    let displays = get_displays();
    let display = displays.get(index).ok_or_else(|| anyhow!("There is no display {}", index + 1))?;
    let (w, h) = (width as i32, height as i32);
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let captured = unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let previous = SelectObject(memory, bitmap);
        SetStretchBltMode(memory, HALFTONE);
        let copied = StretchBlt(
            memory,
            0,
            0,
            w,
            h,
            screen,
            display.x as i32,
            display.y as i32,
            display.width as i32,
            display.height as i32,
            SRCCOPY,
        ) != 0;
        SelectObject(memory, previous);

        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top row first
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let rows = GetDIBits(
            memory,
            bitmap,
            0,
            height,
            pixels.as_mut_ptr() as *mut _,
            &mut info,
            DIB_RGB_COLORS,
        );
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        copied && rows == h
    };
    if !captured {
        return Err(anyhow!("Windows did not allow a screenshot (is the screen locked?)"));
    }
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(Screenshot { width, height, rgba: pixels })
}

static DISPLAY_CHANGES: OnceLock<mpsc::UnboundedSender<()>> = OnceLock::new();
const DISPLAY_WATCHER_CLASS: &str = "NoBorderDisplayWatcher";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn display_watcher_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DISPLAYCHANGE {
        if let Some(tx) = DISPLAY_CHANGES.get() {
            let _ = tx.send(());
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub fn watch_displays(tx: mpsc::UnboundedSender<()>) {
    if DISPLAY_CHANGES.set(tx).is_err() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("noborder-displays".into())
        .spawn(|| unsafe {
            let class = wide(DISPLAY_WATCHER_CLASS);
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(display_watcher_proc);
            wc.lpszClassName = class.as_ptr();
            RegisterClassW(&wc);
            // Never shown, but top-level: message-only windows get no broadcasts.
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                class.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                error!("Could not watch for monitor changes");
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
        });
}

pub fn inject_mouse_move_abs(x: f32, y: f32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN) as f32;
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN) as f32;
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as f32;
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as f32;
        let abs_x = (((x - vx) * 65536.0) / vw).round() as i32;
        let abs_y = (((y - vy) * 65536.0) / vh).round() as i32;
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: abs_x,
                    dy: abs_y,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: NOBORDER_EVENT_TAG,
                },
            },
        };
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}

pub fn inject_mouse_button(button: MouseBtn, pressed: bool) {
    let flags = match (button, pressed) {
        (MouseBtn::Left, true) => MOUSEEVENTF_LEFTDOWN,
        (MouseBtn::Left, false) => MOUSEEVENTF_LEFTUP,
        (MouseBtn::Right, true) => MOUSEEVENTF_RIGHTDOWN,
        (MouseBtn::Right, false) => MOUSEEVENTF_RIGHTUP,
        (MouseBtn::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
        (MouseBtn::Middle, false) => MOUSEEVENTF_MIDDLEUP,
        (MouseBtn::Back | MouseBtn::Forward, true) => MOUSEEVENTF_XDOWN,
        (MouseBtn::Back | MouseBtn::Forward, false) => MOUSEEVENTF_XUP,
    };

    let mouse_data = match button {
        MouseBtn::Back => 1,
        MouseBtn::Forward => 2,
        _ => 0,
    };

    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: NOBORDER_EVENT_TAG,
                },
            },
        };
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}

pub fn inject_mouse_scroll(dx: f32, dy: f32, is_pixel: bool) {
    let mult = if is_pixel { 4.0 } else { WHEEL_DELTA as f32 };
    unsafe {
        if dy.abs() > 0.001 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dy * mult).round() as i32 as u32,
                        dwFlags: MOUSEEVENTF_WHEEL,
                        time: 0,
                        dwExtraInfo: NOBORDER_EVENT_TAG,
                    },
                },
            };
            SendInput(1, &input, size_of::<INPUT>() as i32);
        }
        if dx.abs() > 0.001 {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: (dx * mult).round() as i32 as u32,
                        dwFlags: MOUSEEVENTF_HWHEEL,
                        time: 0,
                        dwExtraInfo: NOBORDER_EVENT_TAG,
                    },
                },
            };
            SendInput(1, &input, size_of::<INPUT>() as i32);
        }
    }
}

pub fn inject_text(text: &str) {
    let inputs: Vec<INPUT> = text
        .encode_utf16()
        .flat_map(|unit| {
            [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0,
                        wScan: unit,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: NOBORDER_EVENT_TAG,
                    },
                },
            })
        })
        .collect();
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
}

pub fn inject_key(key: KeyCode, pressed: bool) {
    let Some(vk) = keycode_to_vk(key) else {
        return;
    };
    let mut flags = if pressed { 0 } else { KEYEVENTF_KEYUP };
    if matches!(
        key,
        KeyCode::ArrowUp
            | KeyCode::ArrowDown
            | KeyCode::ArrowLeft
            | KeyCode::ArrowRight
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Insert
            | KeyCode::Delete
            | KeyCode::MetaLeft
            | KeyCode::MetaRight
            | KeyCode::ControlRight
            | KeyCode::AltRight
            | KeyCode::NumpadDivide
            | KeyCode::NumpadEnter
            | KeyCode::PrintScreen
            | KeyCode::VolumeUp
            | KeyCode::VolumeDown
            | KeyCode::VolumeMute
            | KeyCode::MediaPlayPause
            | KeyCode::MediaNext
            | KeyCode::MediaPrev
    ) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }

    unsafe {
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: NOBORDER_EVENT_TAG,
                },
            },
        };
        SendInput(1, &input, size_of::<INPUT>() as i32);
    }
}

fn vk_to_keycode(vk: u32, extended: bool) -> KeyCode {
    match vk as u16 {
        0x41 => KeyCode::KeyA, 0x42 => KeyCode::KeyB, 0x43 => KeyCode::KeyC, 0x44 => KeyCode::KeyD,
        0x45 => KeyCode::KeyE, 0x46 => KeyCode::KeyF, 0x47 => KeyCode::KeyG, 0x48 => KeyCode::KeyH,
        0x49 => KeyCode::KeyI, 0x4A => KeyCode::KeyJ, 0x4B => KeyCode::KeyK, 0x4C => KeyCode::KeyL,
        0x4D => KeyCode::KeyM, 0x4E => KeyCode::KeyN, 0x4F => KeyCode::KeyO, 0x50 => KeyCode::KeyP,
        0x51 => KeyCode::KeyQ, 0x52 => KeyCode::KeyR, 0x53 => KeyCode::KeyS, 0x54 => KeyCode::KeyT,
        0x55 => KeyCode::KeyU, 0x56 => KeyCode::KeyV, 0x57 => KeyCode::KeyW, 0x58 => KeyCode::KeyX,
        0x59 => KeyCode::KeyY, 0x5A => KeyCode::KeyZ,
        0x30 => KeyCode::Digit0, 0x31 => KeyCode::Digit1, 0x32 => KeyCode::Digit2,
        0x33 => KeyCode::Digit3, 0x34 => KeyCode::Digit4, 0x35 => KeyCode::Digit5,
        0x36 => KeyCode::Digit6, 0x37 => KeyCode::Digit7, 0x38 => KeyCode::Digit8,
        0x39 => KeyCode::Digit9,
        VK_F1 => KeyCode::F1, VK_F2 => KeyCode::F2, VK_F3 => KeyCode::F3, VK_F4 => KeyCode::F4,
        VK_F5 => KeyCode::F5, VK_F6 => KeyCode::F6, VK_F7 => KeyCode::F7, VK_F8 => KeyCode::F8,
        VK_F9 => KeyCode::F9, VK_F10 => KeyCode::F10, VK_F11 => KeyCode::F11, VK_F12 => KeyCode::F12,
        VK_ESCAPE => KeyCode::Escape,
        VK_TAB => KeyCode::Tab,
        VK_CAPITAL => KeyCode::CapsLock,
        VK_SPACE => KeyCode::Space,
        VK_RETURN if extended => KeyCode::NumpadEnter,
        VK_RETURN => KeyCode::Enter,
        VK_BACK => KeyCode::Backspace,
        VK_DELETE => KeyCode::Delete,
        VK_INSERT => KeyCode::Insert,
        VK_HOME => KeyCode::Home,
        VK_END => KeyCode::End,
        VK_PRIOR => KeyCode::PageUp,
        VK_NEXT => KeyCode::PageDown,
        VK_UP => KeyCode::ArrowUp,
        VK_DOWN => KeyCode::ArrowDown,
        VK_LEFT => KeyCode::ArrowLeft,
        VK_RIGHT => KeyCode::ArrowRight,
        VK_LSHIFT => KeyCode::ShiftLeft,
        VK_RSHIFT => KeyCode::ShiftRight,
        VK_LCONTROL => KeyCode::ControlLeft,
        VK_RCONTROL => KeyCode::ControlRight,
        VK_LMENU => KeyCode::AltLeft,
        VK_RMENU => KeyCode::AltRight,
        VK_LWIN => KeyCode::MetaLeft,
        VK_RWIN => KeyCode::MetaRight,
        VK_OEM_MINUS => KeyCode::Minus,
        VK_OEM_PLUS => KeyCode::Equal,
        VK_OEM_4 => KeyCode::BracketLeft,
        VK_OEM_6 => KeyCode::BracketRight,
        VK_OEM_5 => KeyCode::Backslash,
        VK_OEM_1 => KeyCode::Semicolon,
        VK_OEM_7 => KeyCode::Quote,
        VK_OEM_3 => KeyCode::Backquote,
        VK_OEM_COMMA => KeyCode::Comma,
        VK_OEM_PERIOD => KeyCode::Period,
        VK_OEM_2 => KeyCode::Slash,
        VK_NUMPAD0 => KeyCode::Numpad0,
        VK_NUMPAD1 => KeyCode::Numpad1,
        VK_NUMPAD2 => KeyCode::Numpad2,
        VK_NUMPAD3 => KeyCode::Numpad3,
        VK_NUMPAD4 => KeyCode::Numpad4,
        VK_NUMPAD5 => KeyCode::Numpad5,
        VK_NUMPAD6 => KeyCode::Numpad6,
        VK_NUMPAD7 => KeyCode::Numpad7,
        VK_NUMPAD8 => KeyCode::Numpad8,
        VK_NUMPAD9 => KeyCode::Numpad9,
        VK_ADD => KeyCode::NumpadAdd,
        VK_SUBTRACT => KeyCode::NumpadSubtract,
        VK_MULTIPLY => KeyCode::NumpadMultiply,
        VK_DIVIDE => KeyCode::NumpadDivide,
        VK_DECIMAL => KeyCode::NumpadDecimal,
        VK_VOLUME_UP => KeyCode::VolumeUp,
        VK_VOLUME_DOWN => KeyCode::VolumeDown,
        VK_VOLUME_MUTE => KeyCode::VolumeMute,
        VK_MEDIA_PLAY_PAUSE => KeyCode::MediaPlayPause,
        VK_MEDIA_NEXT_TRACK => KeyCode::MediaNext,
        VK_MEDIA_PREV_TRACK => KeyCode::MediaPrev,
        VK_SNAPSHOT => KeyCode::PrintScreen,
        VK_SCROLL => KeyCode::ScrollLock,
        VK_PAUSE => KeyCode::Pause,
        other => KeyCode::Unknown(other as u32),
    }
}

fn keycode_to_vk(key: KeyCode) -> Option<u16> {
    Some(match key {
        KeyCode::KeyA => 0x41, KeyCode::KeyB => 0x42, KeyCode::KeyC => 0x43, KeyCode::KeyD => 0x44,
        KeyCode::KeyE => 0x45, KeyCode::KeyF => 0x46, KeyCode::KeyG => 0x47, KeyCode::KeyH => 0x48,
        KeyCode::KeyI => 0x49, KeyCode::KeyJ => 0x4A, KeyCode::KeyK => 0x4B, KeyCode::KeyL => 0x4C,
        KeyCode::KeyM => 0x4D, KeyCode::KeyN => 0x4E, KeyCode::KeyO => 0x4F, KeyCode::KeyP => 0x50,
        KeyCode::KeyQ => 0x51, KeyCode::KeyR => 0x52, KeyCode::KeyS => 0x53, KeyCode::KeyT => 0x54,
        KeyCode::KeyU => 0x55, KeyCode::KeyV => 0x56, KeyCode::KeyW => 0x57, KeyCode::KeyX => 0x58,
        KeyCode::KeyY => 0x59, KeyCode::KeyZ => 0x5A,
        KeyCode::Digit0 => 0x30, KeyCode::Digit1 => 0x31, KeyCode::Digit2 => 0x32,
        KeyCode::Digit3 => 0x33, KeyCode::Digit4 => 0x34, KeyCode::Digit5 => 0x35,
        KeyCode::Digit6 => 0x36, KeyCode::Digit7 => 0x37, KeyCode::Digit8 => 0x38,
        KeyCode::Digit9 => 0x39,
        KeyCode::F1 => VK_F1, KeyCode::F2 => VK_F2, KeyCode::F3 => VK_F3, KeyCode::F4 => VK_F4,
        KeyCode::F5 => VK_F5, KeyCode::F6 => VK_F6, KeyCode::F7 => VK_F7, KeyCode::F8 => VK_F8,
        KeyCode::F9 => VK_F9, KeyCode::F10 => VK_F10, KeyCode::F11 => VK_F11, KeyCode::F12 => VK_F12,
        KeyCode::Escape => VK_ESCAPE,
        KeyCode::Tab => VK_TAB,
        KeyCode::CapsLock => VK_CAPITAL,
        KeyCode::Space => VK_SPACE,
        KeyCode::Enter => VK_RETURN,
        KeyCode::Backspace => VK_BACK,
        KeyCode::Delete => VK_DELETE,
        KeyCode::Insert => VK_INSERT,
        KeyCode::Home => VK_HOME,
        KeyCode::End => VK_END,
        KeyCode::PageUp => VK_PRIOR,
        KeyCode::PageDown => VK_NEXT,
        KeyCode::ArrowUp => VK_UP,
        KeyCode::ArrowDown => VK_DOWN,
        KeyCode::ArrowLeft => VK_LEFT,
        KeyCode::ArrowRight => VK_RIGHT,
        KeyCode::ShiftLeft => VK_LSHIFT,
        KeyCode::ShiftRight => VK_RSHIFT,
        KeyCode::ControlLeft => VK_LCONTROL,
        KeyCode::ControlRight => VK_RCONTROL,
        KeyCode::AltLeft => VK_LMENU,
        KeyCode::AltRight => VK_RMENU,
        KeyCode::MetaLeft => VK_LWIN,
        KeyCode::MetaRight => VK_RWIN,
        KeyCode::Minus => VK_OEM_MINUS,
        KeyCode::Equal => VK_OEM_PLUS,
        KeyCode::BracketLeft => VK_OEM_4,
        KeyCode::BracketRight => VK_OEM_6,
        KeyCode::Backslash => VK_OEM_5,
        KeyCode::Semicolon => VK_OEM_1,
        KeyCode::Quote => VK_OEM_7,
        KeyCode::Backquote => VK_OEM_3,
        KeyCode::Comma => VK_OEM_COMMA,
        KeyCode::Period => VK_OEM_PERIOD,
        KeyCode::Slash => VK_OEM_2,
        KeyCode::NumpadEnter => VK_RETURN,
        KeyCode::Numpad0 => VK_NUMPAD0,
        KeyCode::Numpad1 => VK_NUMPAD1,
        KeyCode::Numpad2 => VK_NUMPAD2,
        KeyCode::Numpad3 => VK_NUMPAD3,
        KeyCode::Numpad4 => VK_NUMPAD4,
        KeyCode::Numpad5 => VK_NUMPAD5,
        KeyCode::Numpad6 => VK_NUMPAD6,
        KeyCode::Numpad7 => VK_NUMPAD7,
        KeyCode::Numpad8 => VK_NUMPAD8,
        KeyCode::Numpad9 => VK_NUMPAD9,
        KeyCode::NumpadAdd => VK_ADD,
        KeyCode::NumpadSubtract => VK_SUBTRACT,
        KeyCode::NumpadMultiply => VK_MULTIPLY,
        KeyCode::NumpadDivide => VK_DIVIDE,
        KeyCode::NumpadDecimal => VK_DECIMAL,
        KeyCode::VolumeUp => VK_VOLUME_UP,
        KeyCode::VolumeDown => VK_VOLUME_DOWN,
        KeyCode::VolumeMute => VK_VOLUME_MUTE,
        KeyCode::MediaPlayPause => VK_MEDIA_PLAY_PAUSE,
        KeyCode::MediaNext => VK_MEDIA_NEXT_TRACK,
        KeyCode::MediaPrev => VK_MEDIA_PREV_TRACK,
        KeyCode::PrintScreen => VK_SNAPSHOT,
        KeyCode::ScrollLock => VK_SCROLL,
        KeyCode::Pause => VK_PAUSE,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn numpad_media_and_system_keys_survive_the_round_trip() {
        use KeyCode::*;
        for key in [
            Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8,
            Numpad9, NumpadAdd, NumpadSubtract, NumpadMultiply, NumpadDivide, NumpadDecimal,
            VolumeUp, VolumeDown, VolumeMute, MediaPlayPause, MediaNext, MediaPrev, PrintScreen,
            ScrollLock, Pause, Enter,
        ] {
            let vk = keycode_to_vk(key).unwrap();
            assert_eq!(vk_to_keycode(vk as u32, false), key);
        }
        let vk = keycode_to_vk(NumpadEnter).unwrap();
        assert_eq!(vk_to_keycode(vk as u32, true), NumpadEnter);
    }

    #[test]
    fn displays_can_be_captured_at_any_size() {
        let displays = get_displays();
        for index in 0..displays.len() {
            let shot = capture_display(index, 320, 180).unwrap();
            assert_eq!(shot.rgba.len(), 320 * 180 * 4);
            assert!(shot.rgba.chunks_exact(4).all(|p| p[3] == 255));
        }
        assert!(capture_display(displays.len(), 320, 180).is_err());
    }

    fn type_f24() {
        for flags in [0, KEYEVENTF_KEYUP] {
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT { wVk: VK_F24, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: 0 },
                },
            };
            unsafe { SendInput(1, &input, size_of::<INPUT>() as i32) };
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    #[test]
    fn display_watcher_reports_monitor_changes() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        watch_displays(tx);
        let class = wide(DISPLAY_WATCHER_CLASS);
        let hwnd = (0..100)
            .map(|_| {
                std::thread::sleep(Duration::from_millis(20));
                // An installed NoBorder running on this machine has the same window.
                let mut hwnd = std::ptr::null_mut();
                loop {
                    hwnd = unsafe {
                        FindWindowExW(std::ptr::null_mut(), hwnd, class.as_ptr(), std::ptr::null())
                    };
                    let mut owner = 0;
                    unsafe { GetWindowThreadProcessId(hwnd, &mut owner) };
                    if hwnd.is_null() || owner == std::process::id() {
                        return hwnd;
                    }
                }
            })
            .find(|hwnd| !hwnd.is_null())
            .expect("watcher window exists");
        assert!(rx.try_recv().is_err());
        // What Windows sends every top-level window when monitors change.
        unsafe { SendMessageW(hwnd, WM_DISPLAYCHANGE, 32, 0) };
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    #[ignore = "installs real input hooks; needs an interactive desktop"]
    fn capture_stops_and_restarts_without_duplicating_events() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let swallow = Arc::new(AtomicBool::new(false));
        let mut f24_events = || {
            type_f24();
            let mut n = 0;
            while let Ok(ev) = rx.try_recv() {
                if matches!(ev, LocalInputEvent::Key { key: KeyCode::Unknown(vk), .. } if vk == VK_F24 as u32) {
                    n += 1;
                }
            }
            n
        };

        start_capture(Arc::clone(&swallow), tx.clone()).unwrap();
        start_capture(Arc::clone(&swallow), tx.clone()).unwrap();
        assert_eq!(f24_events(), 2);
        stop_capture();
        assert_eq!(f24_events(), 0);
        start_capture(swallow, tx).unwrap();
        assert_eq!(f24_events(), 2);
        stop_capture();
    }
}
