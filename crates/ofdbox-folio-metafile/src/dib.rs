//! Turning the bitmaps a metafile carries — device-independent bitmaps, DIBs —
//! into BMP files the image pipeline already reads.

use crate::{i16_at, i32_at, u16_at, u32_at};

/// The size in bytes of a DIB's complete information block: header, colour
/// table and (for `BI_BITFIELDS`) the channel masks that follow it.
pub(crate) fn info_len(header: &[u8]) -> Option<usize> {
    if header.len() < 12 {
        return None;
    }
    let size = u32_at(header, 0) as usize;
    if size < 12 || size > header.len() {
        return None;
    }
    if size == 12 {
        let bpp = u16_at(header, 10).min(8);
        return Some(size + (1usize << bpp) * 3);
    }
    let bpp = u16_at(header, 14);
    let compression = u32_at(header, 16);
    let used = u32_at(header, 32) as usize;
    let mut length = size;
    // BI_BITFIELDS and BI_ALPHABITFIELDS put three channel masks right after
    // the header; older writers put them in the colour table area.
    if compression == 3 || compression == 6 {
        length += 12;
    }
    if bpp <= 8 {
        let count = if used == 0 { 1usize << bpp } else { used };
        length += count * 4;
    }
    (length <= header.len()).then_some(length)
}

/// Wrap a DIB's information block and pixel bits in a BMP file.
///
/// Returns the file bytes and the pixel size. `None` when the header is not one
/// this reader understands.
pub(crate) fn to_bmp(header: &[u8], bits: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    if header.len() < 12 {
        return None;
    }
    let size = u32_at(header, 0) as usize;
    if size < 12 || size > header.len() {
        return None;
    }
    let (width, height) = if size == 12 {
        (i32::from(i16_at(header, 4)), i32::from(i16_at(header, 6)))
    } else {
        (i32_at(header, 4), i32_at(header, 8))
    };
    if width <= 0 || height == 0 {
        return None;
    }
    let info = info_len(header).unwrap_or(size);
    let header = &header[..info];
    let offset = 14 + header.len();
    let total = offset + bits.len();
    let mut file = Vec::with_capacity(total);
    file.extend_from_slice(b"BM");
    file.extend_from_slice(&(total as u32).to_le_bytes());
    file.extend_from_slice(&[0_u8; 4]);
    file.extend_from_slice(&(offset as u32).to_le_bytes());
    file.extend_from_slice(header);
    file.extend_from_slice(bits);
    Some((file, width as u32, height.unsigned_abs()))
}
