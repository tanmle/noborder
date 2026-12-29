//! Formatted text is only supported on Windows and macOS.

use anyhow::{bail, Result};

use crate::RichText;

pub fn read() -> (Option<String>, Option<Vec<u8>>) {
    (None, None)
}

pub fn write(_rich: &RichText) -> Result<()> {
    bail!("Formatted text is not supported on this system")
}
