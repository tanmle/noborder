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

#[cfg(test)]
mod tests {
    use super::*;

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
