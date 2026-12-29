use anyhow::{anyhow, Result};
use clipboard_win::{formats::Html, options::NoClear, raw, Clipboard};

use crate::RichText;

/// Another app may be using the clipboard for a moment.
const ATTEMPTS: usize = 10;

fn rtf_format() -> Option<u32> {
    raw::register_format("Rich Text Format").map(|format| format.get())
}

pub fn read() -> (Option<String>, Option<Vec<u8>>) {
    let Ok(_open) = Clipboard::new_attempts(ATTEMPTS) else {
        return (None, None);
    };
    let get = |format: u32, read: fn(u32, &mut Vec<u8>) -> clipboard_win::SysResult<usize>| {
        let mut data = Vec::new();
        (raw::is_format_avail(format) && read(format, &mut data).is_ok()).then_some(data)
    };
    let html = Html::new()
        .and_then(|html| get(html.code(), raw::get_html))
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let rtf = rtf_format().and_then(|format| get(format, raw::get_vec)).map(|mut rtf| {
        // Apps end it with a NUL, and the memory block may be larger still.
        rtf.truncate(rtf.iter().position(|b| *b == 0).unwrap_or(rtf.len()));
        rtf
    });
    (html, rtf)
}

pub fn write(rich: &RichText) -> Result<()> {
    let failed = |e| anyhow!("Windows refused the clipboard: {e}");
    let _open = Clipboard::new_attempts(ATTEMPTS).map_err(failed)?;
    raw::empty().map_err(failed)?;
    if let (Some(html), Some(format)) = (&rich.html, Html::new()) {
        raw::set_html_with(format.code(), html, NoClear).map_err(failed)?;
    }
    if let (Some(rtf), Some(format)) = (&rich.rtf, rtf_format()) {
        let mut data = rtf.clone();
        data.push(0);
        raw::set_without_clear(format, &data).map_err(failed)?;
    }
    raw::set_string_with(&rich.text, NoClear).map_err(failed)
}
