//! Reads the uncompressed bitmaps macOS's own tools write.

use anyhow::{bail, Context, Result};

use crate::Screenshot;

pub fn decode(bmp: &[u8]) -> Result<Screenshot> {
    let u32_at = |at: usize| -> Result<u32> {
        let bytes = bmp.get(at..at + 4).context("The screenshot is cut short")?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    };
    if !bmp.starts_with(b"BM") {
        bail!("The screenshot is not a bitmap");
    }
    let pixels_at = u32_at(10)? as usize;
    let (width, height) = (u32_at(18)? as i32, u32_at(22)? as i32);
    let bits = u32_at(26)? >> 16;
    let compression = u32_at(30)?;
    // 3 is uncompressed too, with the channel order spelled out.
    if width <= 0 || height == 0 || !matches!(bits, 24 | 32) || !matches!(compression, 0 | 3) {
        bail!("Unexpected screenshot format ({width}x{height}, {bits} bits, type {compression})");
    }
    let bytes = bits as usize / 8;
    let (columns, rows) = (width as usize, height.unsigned_abs() as usize);
    // Rows are padded to 4 bytes, and stored bottom up unless the height is negative.
    let stride = (columns * bytes + 3) & !3;
    let data = bmp.get(pixels_at..).context("The screenshot is cut short")?;
    if columns > 16384 || rows > 16384 || data.len() < stride * rows {
        bail!("The screenshot is cut short");
    }
    let mut rgba = Vec::with_capacity(columns * rows * 4);
    for row in 0..rows {
        let stored = if height > 0 { rows - 1 - row } else { row };
        let line = &data[stored * stride..][..columns * bytes];
        for pixel in line.chunks_exact(bytes) {
            rgba.extend([pixel[2], pixel[1], pixel[0], 255]);
        }
    }
    Ok(Screenshot { width: columns as u32, height: rows as u32, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(width: i32, height: i32, bits: u16, pixels: &[u8]) -> Vec<u8> {
        let mut bmp = b"BM".to_vec();
        bmp.extend([0; 8]);
        bmp.extend(54u32.to_le_bytes());
        bmp.extend(40u32.to_le_bytes());
        bmp.extend(width.to_le_bytes());
        bmp.extend(height.to_le_bytes());
        bmp.extend(1u16.to_le_bytes());
        bmp.extend(bits.to_le_bytes());
        bmp.extend([0; 24]);
        bmp.extend(pixels);
        bmp
    }

    #[test]
    fn padded_and_upside_down_rows_are_read_right() {
        // One pixel per row, padded to 4 bytes; the bottom row comes first.
        let shot = decode(&bitmap(1, 2, 24, &[1, 2, 3, 0, 4, 5, 6, 0])).unwrap();
        assert_eq!((shot.width, shot.height), (1, 2));
        assert_eq!(shot.rgba, [6, 5, 4, 255, 3, 2, 1, 255]);
        let shot = decode(&bitmap(1, -2, 32, &[1, 2, 3, 9, 4, 5, 6, 9])).unwrap();
        assert_eq!(shot.rgba, [3, 2, 1, 255, 6, 5, 4, 255]);
    }

    #[test]
    fn damaged_bitmaps_are_refused() {
        assert!(decode(b"not a bitmap").is_err());
        assert!(decode(b"BM").is_err());
        assert!(decode(&bitmap(100, 100, 32, &[0; 16])).is_err());
    }
}
