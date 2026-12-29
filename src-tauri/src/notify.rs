//! System notifications, which show even while the app sits in the tray.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

use crate::coordinator::FinishedFile;

/// Files dropped together finish at about the same time: one notification does.
const GATHER: Duration = Duration::from_millis(1500);

pub fn show(app: &AppHandle, title: &str, body: &str) {
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        tracing::warn!("Could not show a notification: {}", e);
    }
}

#[derive(Default, Clone)]
pub struct Notifier {
    finished: Arc<Mutex<Vec<FinishedFile>>>,
}

impl Notifier {
    pub fn add(&self, app: &AppHandle, file: FinishedFile) {
        let count = {
            let mut finished = self.finished.lock().unwrap_or_else(|e| e.into_inner());
            finished.push(file);
            finished.len()
        };
        let (app, finished) = (app.clone(), Arc::clone(&self.finished));
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(GATHER).await;
            let files = {
                let mut finished = finished.lock().unwrap_or_else(|e| e.into_inner());
                // More came in since: the last one reports them all.
                if finished.len() != count {
                    return;
                }
                std::mem::take(&mut *finished)
            };
            for (title, body) in summarize(&files) {
                show(&app, &title, &body);
            }
        });
    }
}

/// One title and text per machine, direction and outcome.
fn summarize(files: &[FinishedFile]) -> Vec<(String, String)> {
    let same = |a: &FinishedFile, b: &FinishedFile| {
        a.peer == b.peer && a.incoming == b.incoming && a.error.is_some() == b.error.is_some()
    };
    let mut messages = Vec::new();
    for (i, first) in files.iter().enumerate() {
        if files[..i].iter().any(|earlier| same(earlier, first)) {
            continue;
        }
        let group: Vec<&FinishedFile> = files.iter().filter(|f| same(f, first)).collect();
        let what = match group.len() {
            1 => first.filename.clone(),
            n => format!("{n} files"),
        };
        let peer = &first.peer;
        messages.push(match (&first.error, first.incoming) {
            (None, false) => (format!("Sent to {peer}"), what),
            (None, true) => (format!("Received from {peer}"), format!("{what}\nSaved to Downloads/NoBorder")),
            (Some(error), false) => (format!("Not sent to {peer}"), format!("{what}: {error}")),
            (Some(error), true) => (format!("Not received from {peer}"), format!("{what}: {error}")),
        });
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_that_finish_together_share_a_notification() {
        let file = |filename: &str, incoming, error: Option<&str>| FinishedFile {
            filename: filename.into(),
            peer: "Laptop".into(),
            incoming,
            error: error.map(Into::into),
        };
        let text = |title: &str, body: &str| (title.to_string(), body.to_string());
        assert_eq!(summarize(&[file("a.pdf", false, None)]), [text("Sent to Laptop", "a.pdf")]);
        assert_eq!(
            summarize(&[
                file("a.pdf", false, None),
                file("b.pdf", false, Some("Disk full")),
                file("c.pdf", false, None),
                file("d.pdf", true, None),
            ]),
            [
                text("Sent to Laptop", "2 files"),
                text("Not sent to Laptop", "b.pdf: Disk full"),
                text("Received from Laptop", "d.pdf\nSaved to Downloads/NoBorder"),
            ]
        );
    }
}
