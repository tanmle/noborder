use anyhow::{bail, Result};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeHTML, NSPasteboardTypeRTF, NSPasteboardTypeString};
use objc2_foundation::{NSData, NSString};

use crate::RichText;

pub fn read() -> (Option<String>, Option<Vec<u8>>) {
    let pasteboard = NSPasteboard::generalPasteboard();
    let html = pasteboard.stringForType(unsafe { NSPasteboardTypeHTML }).map(|s| s.to_string());
    let rtf = pasteboard.dataForType(unsafe { NSPasteboardTypeRTF }).map(|d| d.to_vec());
    (html, rtf)
}

pub fn write(rich: &RichText) -> Result<()> {
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    if let Some(html) = &rich.html {
        // Without the charset, apps read it as Latin-1.
        let html = if html.contains("charset") {
            html.clone()
        } else {
            format!("<meta charset=\"utf-8\">{html}")
        };
        pasteboard.setString_forType(&NSString::from_str(&html), unsafe { NSPasteboardTypeHTML });
    }
    if let Some(rtf) = &rich.rtf {
        pasteboard.setData_forType(Some(&NSData::with_bytes(rtf)), unsafe { NSPasteboardTypeRTF });
    }
    if !pasteboard.setString_forType(&NSString::from_str(&rich.text), unsafe { NSPasteboardTypeString }) {
        bail!("macOS refused the clipboard");
    }
    Ok(())
}
