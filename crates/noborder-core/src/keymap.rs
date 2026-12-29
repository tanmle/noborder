use crate::protocol::{KeyCode, Modifiers, OsKind};

/// Translates keycodes and modifiers when crossing between Windows/Linux and macOS.
/// When `swap_cmd_ctrl` is enabled (recommended), Ctrl on Windows maps to Cmd (Meta) on macOS and vice versa,
/// so muscle-memory shortcuts like Ctrl+C / Cmd+C work seamlessly across machines.
pub fn translate_key_for_os(
    key: KeyCode,
    modifiers: Modifiers,
    from: OsKind,
    to: OsKind,
    swap_cmd_ctrl: bool,
) -> (KeyCode, Modifiers) {
    if !swap_cmd_ctrl || from == to {
        return (key, modifiers);
    }

    let involves_macos = from == OsKind::MacOS || to == OsKind::MacOS;
    if !involves_macos {
        return (key, modifiers);
    }

    let translated_key = match key {
        KeyCode::ControlLeft => KeyCode::MetaLeft,
        KeyCode::ControlRight => KeyCode::MetaRight,
        KeyCode::MetaLeft => KeyCode::ControlLeft,
        KeyCode::MetaRight => KeyCode::ControlRight,
        other => other,
    };

    let translated_mods = Modifiers {
        shift: modifiers.shift,
        ctrl: modifiers.meta,
        alt: modifiers.alt,
        meta: modifiers.ctrl,
    };

    (translated_key, translated_mods)
}

/// Ctrl+Alt+F1..F9 jumps to the Nth machine, counted left to right. Returns N-1.
pub fn switch_hotkey_index(key: KeyCode, modifiers: Modifiers) -> Option<usize> {
    if !(modifiers.ctrl && modifiers.alt) || modifiers.shift || modifiers.meta {
        return None;
    }
    [
        KeyCode::F1, KeyCode::F2, KeyCode::F3, KeyCode::F4, KeyCode::F5,
        KeyCode::F6, KeyCode::F7, KeyCode::F8, KeyCode::F9,
    ]
    .iter()
    .position(|k| *k == key)
}

/// Reads a shortcut such as `ctrl+shift+t`, `cmd+space` or `Enter`.
pub fn parse_key_combo(combo: &str) -> Result<Vec<KeyCode>, String> {
    // "ctrl++" is Ctrl and the plus key.
    let (names, plus) = match combo.trim() {
        "+" => ("", true),
        s if s.ends_with("++") => (&s[..s.len() - 2], true),
        s => (s, false),
    };
    let mut keys = Vec::new();
    for name in names.split('+').map(str::trim).filter(|_| !names.is_empty()) {
        keys.push(parse_key(name).ok_or_else(|| format!("Unknown key '{name}' in '{combo}'"))?);
    }
    if plus {
        keys.push(KeyCode::NumpadAdd);
    }
    if keys.is_empty() {
        return Err("No key given".into());
    }
    Ok(keys)
}

fn parse_key(name: &str) -> Option<KeyCode> {
    use KeyCode::*;
    const LETTERS: [KeyCode; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO,
        KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [KeyCode; 10] =
        [Digit0, Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9];
    const FUNCTION: [KeyCode; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];

    let name = name.to_ascii_lowercase();
    if let [c] = name.as_bytes() {
        match c {
            b'a'..=b'z' => return Some(LETTERS[(c - b'a') as usize]),
            b'0'..=b'9' => return Some(DIGITS[(c - b'0') as usize]),
            _ => {}
        }
    }
    if let Some(n) = name.strip_prefix('f').and_then(|n| n.parse::<usize>().ok()) {
        return FUNCTION.get(n.checked_sub(1)?).copied();
    }
    Some(match name.as_str() {
        "ctrl" | "control" => ControlLeft,
        "shift" => ShiftLeft,
        "alt" | "option" | "opt" => AltLeft,
        "cmd" | "command" | "meta" | "super" | "win" | "windows" => MetaLeft,
        "enter" | "return" => Enter,
        "esc" | "escape" => Escape,
        "tab" => Tab,
        "space" => Space,
        "backspace" => Backspace,
        "delete" | "del" => Delete,
        "insert" | "ins" => Insert,
        "home" => Home,
        "end" => End,
        "pageup" | "page_up" | "pgup" => PageUp,
        "pagedown" | "page_down" | "pgdn" => PageDown,
        "up" | "arrowup" => ArrowUp,
        "down" | "arrowdown" => ArrowDown,
        "left" | "arrowleft" => ArrowLeft,
        "right" | "arrowright" => ArrowRight,
        "capslock" => CapsLock,
        "printscreen" => PrintScreen,
        "-" | "minus" => Minus,
        "=" | "equal" => Equal,
        "plus" => NumpadAdd,
        "[" => BracketLeft,
        "]" => BracketRight,
        "\\" | "backslash" => Backslash,
        ";" | "semicolon" => Semicolon,
        "'" | "quote" => Quote,
        "`" | "backquote" => Backquote,
        "," | "comma" => Comma,
        "." | "period" => Period,
        "/" | "slash" => Slash,
        "volumeup" => VolumeUp,
        "volumedown" => VolumeDown,
        "mute" | "volumemute" => VolumeMute,
        "playpause" => MediaPlayPause,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_combos_are_read_the_way_people_write_them() {
        use KeyCode::*;
        for (combo, keys) in [
            ("ctrl+shift+t", vec![ControlLeft, ShiftLeft, KeyT]),
            ("Cmd + Space", vec![MetaLeft, Space]),
            ("Enter", vec![Enter]),
            ("f12", vec![F12]),
            ("ctrl++", vec![ControlLeft, NumpadAdd]),
            ("ctrl+-", vec![ControlLeft, Minus]),
        ] {
            assert_eq!(parse_key_combo(combo).as_deref(), Ok(&keys[..]), "{combo}");
        }
        for bad in ["", "ctrl+", "f13", "f0", "hyper+x", "ê"] {
            assert!(parse_key_combo(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn switch_hotkey_needs_exactly_ctrl_alt() {
        let ctrl_alt = Modifiers { ctrl: true, alt: true, ..Default::default() };
        assert_eq!(switch_hotkey_index(KeyCode::F1, ctrl_alt), Some(0));
        assert_eq!(switch_hotkey_index(KeyCode::F9, ctrl_alt), Some(8));
        assert_eq!(switch_hotkey_index(KeyCode::F10, ctrl_alt), None);
        assert_eq!(switch_hotkey_index(KeyCode::F1, Modifiers { ctrl: true, ..Default::default() }), None);
        assert_eq!(switch_hotkey_index(KeyCode::F1, Modifiers { shift: true, ..ctrl_alt }), None);
    }

    #[test]
    fn win_ctrl_c_maps_to_mac_cmd_c() {
        let mods = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let (k, m) = translate_key_for_os(KeyCode::KeyC, mods, OsKind::Windows, OsKind::MacOS, true);
        assert_eq!(k, KeyCode::KeyC);
        assert!(m.meta);
        assert!(!m.ctrl);
    }

    #[test]
    fn mac_cmd_key_maps_to_win_ctrl_key() {
        let mods = Modifiers {
            meta: true,
            ..Default::default()
        };
        let (k, m) = translate_key_for_os(KeyCode::MetaLeft, mods, OsKind::MacOS, OsKind::Windows, true);
        assert_eq!(k, KeyCode::ControlLeft);
        assert!(m.ctrl);
        assert!(!m.meta);
    }
}
