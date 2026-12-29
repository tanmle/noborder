//! Sending files from outside the window: `noborder --send <machine> <file>...`,
//! and the "Send to" entries that run it from Explorer's right-click menu.
//!
//! The command leaves a request in the running app's own folder, which only this
//! user can write to, and the app picks it up from there.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noborder_core::PeerId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::coordinator::Coordinator;

const POLL: Duration = Duration::from_millis(400);
/// How long the command waits for the app before it says that it is not running.
const PICKUP: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct SendRequest {
    peer: Uuid,
    files: Vec<PathBuf>,
}

/// Set once the menu is gone because the app closes. Held while it is written.
static CLOSING: Mutex<bool> = Mutex::new(false);

fn outbox(state_dir: &Path) -> PathBuf {
    state_dir.join("outbox")
}

/// Runs `--send` if that is what this process was started for, and says whether it was.
pub fn run_command(state_dir: &Path) -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|arg| arg != "--send") {
        return false;
    }
    let peer = args.next().and_then(|id| Uuid::parse_str(id.to_str()?).ok());
    let files: Vec<PathBuf> = args.filter_map(|file| std::path::absolute(file).ok()).collect();
    let result = match peer {
        Some(peer) if !files.is_empty() => hand_over(&outbox(state_dir), &SendRequest { peer, files }, PICKUP),
        _ => Err("Use: noborder --send <machine id> <file>...".into()),
    };
    if let Err(e) = result {
        show_error(&e);
    }
    true
}

fn hand_over(outbox: &Path, request: &SendRequest, wait: Duration) -> Result<(), String> {
    let json = serde_json::to_vec(request).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(outbox).map_err(|e| e.to_string())?;
    let name = Uuid::new_v4().to_string();
    // The app only looks at .json files, so it never reads half of one.
    let (partial, ready) = (outbox.join(format!("{name}.tmp")), outbox.join(format!("{name}.json")));
    std::fs::write(&partial, json).map_err(|e| e.to_string())?;
    std::fs::rename(&partial, &ready).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + wait;
    while ready.exists() {
        // If it cannot be removed any more, the app has just taken it.
        if Instant::now() > deadline && std::fs::remove_file(&ready).is_ok() {
            return Err("NoBorder is not running. Open it, then send the file again.".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// Takes everything waiting in the outbox.
fn collect(outbox: &Path) -> Vec<SendRequest> {
    let Ok(entries) = std::fs::read_dir(outbox) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| {
            let request = std::fs::read(&path).ok()?;
            // Whoever removes it owns it: the sender may have given up just now.
            std::fs::remove_file(&path).ok()?;
            serde_json::from_slice(&request).ok()
        })
        .collect()
}

/// Sends what the command asks for, and keeps the menu showing the connected
/// machines, for as long as the app runs.
pub async fn serve(coord: Arc<Coordinator>, state_dir: PathBuf, has_menu: bool) {
    let outbox = outbox(&state_dir);
    // Left from before: whoever asked has long been told that it did not work.
    let _ = std::fs::remove_dir_all(&outbox);
    let mut shown = None;
    loop {
        if has_menu {
            let machines = if coord.wants_file_menu() { coord.connected_machines() } else { Vec::new() };
            if shown.as_ref() != Some(&machines) {
                let closing = CLOSING.lock().unwrap_or_else(|e| e.into_inner());
                if *closing {
                    return;
                }
                if let Err(e) = menu::show(&machines) {
                    tracing::warn!("Could not update the right-click menu: {}", e);
                }
                shown = Some(machines);
            }
        }
        for request in collect(&outbox) {
            for file in request.files {
                let coord = Arc::clone(&coord);
                // A notification tells how it went.
                tokio::spawn(async move { coord.send_file(PeerId(request.peer), file).await });
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

/// For good: machines disconnecting while the app closes must not bring it back.
pub fn remove_menu() {
    let mut closing = CLOSING.lock().unwrap_or_else(|e| e.into_inner());
    *closing = true;
    let _ = menu::show(&[]);
}

#[cfg(windows)]
fn show_error(text: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(owner: isize, text: *const u16, title: *const u16, kind: u32) -> i32;
    }
    const MB_ICONWARNING: u32 = 0x30;
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    // SAFETY: both strings end in a zero and outlive the call.
    unsafe { MessageBoxW(0, wide(text).as_ptr(), wide("NoBorder").as_ptr(), MB_ICONWARNING) };
}

#[cfg(not(windows))]
fn show_error(text: &str) {
    eprintln!("{text}");
}

#[cfg(windows)]
mod menu {
    use std::io;
    use std::path::Path;

    use noborder_core::PeerId;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_OPTION_VOLATILE};
    use winreg::RegKey;

    /// `*` is every kind of file.
    const FILE_VERBS: &str = r"Software\Classes\*\shell";
    const ENTRY: &str = "NoBorder";

    pub fn show(machines: &[(PeerId, String)]) -> io::Result<()> {
        let verbs = RegKey::predef(HKEY_CURRENT_USER).create_subkey(FILE_VERBS)?.0;
        write(&verbs, &std::env::current_exe()?, machines)
    }

    /// One machine gets a plain entry, several share a submenu.
    pub(super) fn write(verbs: &RegKey, exe: &Path, machines: &[(PeerId, String)]) -> io::Result<()> {
        match verbs.delete_subkey_all(ENTRY) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        if machines.is_empty() {
            return Ok(());
        }
        let entry = create(verbs, ENTRY)?;
        entry.set_value("Icon", &format!("\"{}\"", exe.display()))?;
        // Without this Explorer hides the entry when more than 15 files are selected.
        entry.set_value("MultiSelectModel", &"Player")?;
        if let [(peer, name)] = machines {
            entry.set_value("MUIVerb", &format!("Send to {}", label(name)))?;
            return create(&entry, "command")?.set_value("", &command(exe, *peer));
        }
        entry.set_value("MUIVerb", &"Send with NoBorder")?;
        entry.set_value("SubCommands", &"")?;
        let items = create(&entry, "shell")?;
        for (i, (peer, name)) in machines.iter().enumerate() {
            // Shown in the order of the key names.
            let item = create(&items, &format!("{i:02}"))?;
            item.set_value("MUIVerb", &format!("To {}", label(name)))?;
            item.set_value("MultiSelectModel", &"Player")?;
            create(&item, "command")?.set_value("", &command(exe, *peer))?;
        }
        Ok(())
    }

    /// Volatile keys are gone after signing out, even if the app was killed.
    fn create(parent: &RegKey, name: &str) -> io::Result<RegKey> {
        Ok(parent.create_subkey_with_options_flags(name, REG_OPTION_VOLATILE, KEY_ALL_ACCESS)?.0)
    }

    /// Only the id goes into the command: names are chosen by the other machine.
    fn command(exe: &Path, peer: PeerId) -> String {
        format!("\"{}\" --send {} \"%1\"", exe.display(), peer.0)
    }

    fn label(name: &str) -> String {
        let clean: String = name.chars().filter(|c| !c.is_control()).take(40).collect();
        // A single & would underline the next letter.
        clean.replace('&', "&&")
    }
}

#[cfg(not(windows))]
mod menu {
    pub fn show(_machines: &[(noborder_core::PeerId, String)]) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_picked_up_once_or_reported() {
        let dir = std::env::temp_dir().join(format!("noborder-outbox-{}", Uuid::new_v4()));
        let request = || SendRequest { peer: Uuid::from_u128(7), files: vec!["C:/Tài liệu/a & b.pdf".into()] };

        let refused = hand_over(&dir, &request(), Duration::ZERO).unwrap_err();
        assert!(refused.contains("not running"));
        assert!(collect(&dir).is_empty(), "nothing is sent after saying it was not");

        let sender = {
            let dir = dir.clone();
            std::thread::spawn(move || hand_over(&dir, &request(), Duration::from_secs(10)))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut got = Vec::new();
        while got.is_empty() && Instant::now() < deadline {
            got = collect(&dir);
        }
        assert_eq!(got, [request()]);
        assert_eq!(sender.join().unwrap(), Ok(()));
        assert!(collect(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn the_menu_lists_the_connected_machines() {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        let root = format!(r"Software\NoBorder-test-{}", Uuid::new_v4());
        let user = RegKey::predef(HKEY_CURRENT_USER);
        let verbs = user.create_subkey(&root).unwrap().0;
        let text = |key: &str, value: &str| -> String { verbs.open_subkey(key).unwrap().get_value(value).unwrap() };
        let exe = Path::new(r"C:\Program Files\NoBorder\noborder.exe");
        let (a, b) = (PeerId(Uuid::from_u128(1)), PeerId(Uuid::from_u128(2)));

        menu::write(&verbs, exe, &[(a, "R&D".into()), (b, "Mac".into())]).unwrap();
        assert_eq!(text(r"NoBorder\shell\00", "MUIVerb"), "To R&&D");
        assert_eq!(
            text(r"NoBorder\shell\01\command", ""),
            format!(r#""C:\Program Files\NoBorder\noborder.exe" --send {} "%1""#, b.0)
        );

        // One left: a plain entry, with nothing remaining of the submenu.
        menu::write(&verbs, exe, &[(b, "Mac".into())]).unwrap();
        assert_eq!(text("NoBorder", "MUIVerb"), "Send to Mac");
        assert!(text(r"NoBorder\command", "").contains(&b.0.to_string()));
        assert!(verbs.open_subkey(r"NoBorder\shell").is_err());

        menu::write(&verbs, exe, &[]).unwrap();
        assert!(verbs.open_subkey("NoBorder").is_err());
        user.delete_subkey_all(&root).unwrap();
    }
}
