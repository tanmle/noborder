//! OS clipboard access and file transfer bookkeeping. Nothing here polls: the
//! coordinator asks for the clipboard only when control moves between machines.

mod files;
#[cfg_attr(target_os = "windows", path = "rich_windows.rs")]
#[cfg_attr(target_os = "macos", path = "rich_macos.rs")]
mod rich;

use std::io::Cursor;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Result};
use arboard::{Clipboard, ImageData};

pub use files::{ClipboardBatch, FileReceiver, FileTransferProgress, OutgoingFile, FILE_CHUNK_SIZE};

#[derive(Debug, Clone, PartialEq)]
pub enum ClipboardContent {
    Text(RichText),
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    /// Files and folders.
    Files(Vec<PathBuf>),
}

/// Copied text, with the formatted versions the app offered next to it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RichText {
    pub text: String,
    pub html: Option<String>,
    pub rtf: Option<Vec<u8>>,
}

impl From<&str> for RichText {
    fn from(text: &str) -> Self {
        Self { text: text.into(), ..Default::default() }
    }
}

/// Formatting larger than this is left behind; the plain text still goes along.
const MAX_FORMATTED_BYTES: usize = 8 * 1024 * 1024;

/// A number the OS bumps whenever the clipboard changes. Comparing it is free,
/// unlike reading the clipboard, which can mean copying a whole image.
pub fn change_count() -> u64 {
    #[cfg(target_os = "windows")]
    return unsafe { windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber() } as u64;
    #[cfg(target_os = "macos")]
    #[allow(unused_unsafe)]
    return unsafe { objc2_app_kit::NSPasteboard::generalPasteboard().changeCount() } as u64;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return 0;
}

pub fn read() -> Option<ClipboardContent> {
    let mut clipboard = Clipboard::new().ok()?;
    if let Ok(files) = clipboard.get().file_list() {
        if !files.is_empty() {
            return Some(ClipboardContent::Files(files));
        }
    }
    if let Ok(text) = clipboard.get_text() {
        if !text.is_empty() {
            // Let go of the clipboard first: only one owner can have it open.
            drop(clipboard);
            let (html, rtf) = rich::read();
            return Some(ClipboardContent::Text(RichText {
                text,
                html: html.filter(|h| !h.is_empty() && h.len() <= MAX_FORMATTED_BYTES),
                rtf: rtf.filter(|r| !r.is_empty() && r.len() <= MAX_FORMATTED_BYTES),
            }));
        }
    }
    let image = clipboard.get_image().ok()?;
    Some(ClipboardContent::Image {
        width: image.width as u32,
        height: image.height as u32,
        rgba: image.bytes.into_owned(),
    })
}

pub fn write(content: ClipboardContent) -> Result<()> {
    if let ClipboardContent::Text(rich) = &content {
        if rich.html.is_some() || rich.rtf.is_some() {
            return rich::write(rich);
        }
    }
    let mut clipboard = Clipboard::new()?;
    match content {
        ClipboardContent::Text(rich) => clipboard.set_text(rich.text)?,
        ClipboardContent::Image { width, height, rgba } => clipboard.set_image(ImageData {
            width: width as usize,
            height: height as usize,
            bytes: rgba.into(),
        })?,
        ClipboardContent::Files(files) => clipboard.set().file_list(&files)?,
    }
    Ok(())
}

/// Largest decoded image we accept from a peer (an 8K screenshot is 127 MiB).
const MAX_IMAGE_BYTES: usize = 256 * 1024 * 1024;

pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    if rgba.len() != width as usize * height as usize * 4 {
        bail!("Image data does not match its {width}x{height} size");
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(out)
}

pub fn decode_png(png_bytes: &[u8]) -> Result<ClipboardContent> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    let mut limits = png::Limits::default();
    limits.bytes = MAX_IMAGE_BYTES;
    decoder.set_limits(limits);
    let mut reader = decoder.read_info()?;
    let size = reader
        .output_buffer_size()
        .filter(|size| *size <= MAX_IMAGE_BYTES)
        .ok_or_else(|| anyhow!("Image is too large"))?;
    let mut rgba = vec![0; size];
    let frame = reader.next_frame(&mut rgba)?;
    if frame.color_type != png::ColorType::Rgba || frame.bit_depth != png::BitDepth::Eight {
        bail!("Unsupported image format");
    }
    rgba.truncate(frame.buffer_size());
    Ok(ClipboardContent::Image {
        width: frame.width,
        height: frame.height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_round_trips_and_shrinks_a_screenshot_like_image() {
        let (width, height) = (640u32, 360u32);
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|i| if (i / width) % 40 < 20 { [30, 30, 30, 255] } else { [240, 240, 240, 255] })
            .collect();
        let png = encode_png(width, height, &rgba).unwrap();
        assert!(png.len() < rgba.len() / 20, "{} of {}", png.len(), rgba.len());
        assert_eq!(decode_png(&png).unwrap(), ClipboardContent::Image { width, height, rgba });
    }

    #[test]
    #[ignore = "replaces what is on the real clipboard"]
    fn formatted_text_survives_the_real_clipboard() {
        let before = read();
        let copied = RichText {
            text: "Đậm và thường".into(),
            html: Some("<b>Đậm</b> và thường".into()),
            rtf: Some(br"{\rtf1 {\b bold} plain}".to_vec()),
        };
        let written = write(ClipboardContent::Text(copied.clone()));
        let after = read();
        if let Some(before) = before {
            write(before).unwrap();
        }
        written.unwrap();
        let Some(ClipboardContent::Text(after)) = after else { panic!("{after:?}") };
        assert_eq!((&after.text, &after.rtf), (&copied.text, &copied.rtf));
        assert!(after.html.unwrap().contains("<b>Đậm</b> và thường"));
    }

    #[test]
    fn mismatched_or_corrupt_images_are_rejected() {
        assert!(encode_png(10, 10, &[0; 16]).is_err());
        assert!(decode_png(b"not a png").is_err());
    }
}
