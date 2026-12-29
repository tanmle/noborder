//! "Check for updates" in the tray menu. The same item then offers the update,
//! so none of it needs the window.

use std::sync::{Arc, Mutex};

use tauri::{menu::MenuItem, AppHandle, Wry};

use crate::notify;
use crate::updater::{self, UpdateInfo};

pub const MENU_ID: &str = "update";
pub const CHECK: &str = "Check for updates";

#[derive(Clone)]
pub struct UpdateItem {
    item: MenuItem<Wry>,
    /// The update the item offers to install.
    offered: Arc<Mutex<Option<UpdateInfo>>>,
}

impl UpdateItem {
    pub fn new(item: MenuItem<Wry>) -> Self {
        Self { item, offered: Arc::default() }
    }

    pub fn clicked(&self, app: &AppHandle) {
        let offered = self.offered.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Until this is done the item only tells what is going on.
        self.set(&busy_text(offered.as_ref()), false);
        let (this, app) = (self.clone(), app.clone());
        tauri::async_runtime::spawn(async move {
            let outcome = match offered {
                Some(info) => match install(&app, &info).await {
                    // The app is closing and the installer starts it again.
                    Ok(()) => return,
                    Err(e) => install_failed(info, &e),
                },
                None => checked(updater::check_github_release().await),
            };
            *this.offered.lock().unwrap_or_else(|e| e.into_inner()) = outcome.offer;
            this.set(&outcome.label, true);
            notify::show(&app, &outcome.title, &outcome.body);
        });
    }

    fn set(&self, text: &str, enabled: bool) {
        let _ = self.item.set_text(text);
        let _ = self.item.set_enabled(enabled);
    }
}

async fn install(app: &AppHandle, info: &UpdateInfo) -> Result<(), String> {
    let (Some(url), Some(name), Some(signature)) =
        (info.asset_url.clone(), info.asset_name.clone(), info.signature_url.clone())
    else {
        return Err("Its files are not available.".into());
    };
    updater::download_and_install_update(app.clone(), url, name, signature).await
}

fn busy_text(offered: Option<&UpdateInfo>) -> String {
    match offered {
        Some(info) => format!("Updating to v{}…", info.latest_version),
        None => "Checking for updates…".into(),
    }
}

/// What the menu item and the notification say. The item repeats the result
/// because notifications can be turned off.
struct Outcome {
    label: String,
    title: String,
    body: String,
    offer: Option<UpdateInfo>,
}

fn checked(result: Result<UpdateInfo, String>) -> Outcome {
    match result {
        Err(e) => Outcome {
            label: "Couldn't check for updates. Try again".into(),
            title: "Couldn't check for updates".into(),
            body: e,
            offer: None,
        },
        Ok(info) if !info.has_update => Outcome {
            label: format!("Up to date (v{}). Check again", info.current_version),
            title: "NoBorder is up to date".into(),
            body: format!("You have the latest version, v{}.", info.current_version),
            offer: None,
        },
        // A release is public a few minutes before its files are signed.
        Ok(info) if info.asset_url.is_none() || info.signature_url.is_none() => Outcome {
            label: format!("v{} is almost ready. Check again", info.latest_version),
            title: format!("NoBorder v{} is almost ready", info.latest_version),
            body: "It is still being published. Check again in a few minutes.".into(),
            offer: None,
        },
        Ok(info) => Outcome {
            label: format!("Update to v{}", info.latest_version),
            title: format!("NoBorder v{} is available", info.latest_version),
            body: "To install it, choose Update in the tray menu. NoBorder restarts by itself.".into(),
            offer: Some(info),
        },
    }
}

fn install_failed(info: UpdateInfo, error: &str) -> Outcome {
    Outcome {
        label: format!("Update to v{}", info.latest_version),
        title: "The update was not installed".into(),
        body: error.into(),
        offer: Some(info),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(has_update: bool, signed: bool) -> UpdateInfo {
        UpdateInfo {
            current_version: "1.0.0".into(),
            latest_version: if has_update { "1.1.0" } else { "1.0.0" }.into(),
            has_update,
            release_url: String::new(),
            asset_url: Some("https://example.com/setup.exe".into()),
            asset_name: Some("setup.exe".into()),
            signature_url: signed.then(|| "https://example.com/setup.exe.sig".into()),
            release_notes: None,
            message: String::new(),
        }
    }

    #[test]
    fn the_item_offers_only_an_update_that_can_be_installed() {
        let ready = checked(Ok(info(true, true)));
        assert_eq!(ready.label, "Update to v1.1.0");
        assert!(ready.offer.is_some());

        let unsigned = checked(Ok(info(true, false)));
        assert!(unsigned.offer.is_none() && unsigned.label.contains("almost ready"));
        let latest = checked(Ok(info(false, true)));
        assert!(latest.offer.is_none() && latest.label.starts_with("Up to date (v1.0.0)"));
        assert!(checked(Err("offline".into())).offer.is_none());

        // After a failure the next click tries the same update again.
        let failed = install_failed(info(true, true), "offline");
        assert!(failed.offer.is_some() && failed.label == ready.label);
    }
}
