//! Image normalisation for OFD output: bake `a:blip` colour effects into the
//! pixels and re-encode bit depths the OFD BMP decoder cannot read.
//!
//! OFD has no place for DrawingML colour effects (`a:duotone`, `a:lum`,
//! `a:grayscl`, `a:biLevel`). The Fixed renderer applies them as it draws, so
//! a written OFD has to carry the finished pixels instead of the effects.
//! The same rewrite turns 32-bit (and other unsupported) BMPs into PNG so the
//! OFD reader can decode them again.

use std::io::Cursor;
use std::sync::Arc;

use ofdbox_folio_ir::{ImageAsset, ImageFormat, apply_image_effects};

/// The replacement format and bytes for an image the writer must process, or
/// `None` when the asset can be written as it is.
pub(crate) fn bake(image: &ImageAsset) -> Option<(ImageFormat, Arc<[u8]>)> {
    let effects = !image.effects.is_empty();
    let bmp = image.format == ImageFormat::Bmp && bmp_needs_rewrite(&image.encoded);
    // A CMYK JPEG cannot be decoded by the OFD renderer's JPEG path, so the
    // writer bakes it into an RGB PNG like an affected picture.
    let cmyk = image.format == ImageFormat::Jpeg && jpeg_is_cmyk(&image.encoded);
    if !effects && !bmp && !cmyk {
        return None;
    }
    let (width, height, mut rgba) = decode_rgba(image)?;
    if effects {
        apply_image_effects(&mut rgba, &image.effects);
    }
    let bytes = encode_png(width, height, &rgba)?;
    Some((ImageFormat::Png, Arc::from(bytes.into_boxed_slice())))
}

/// Whether a JPEG carries four colour components (CMYK or YCCK).
fn jpeg_is_cmyk(data: &[u8]) -> bool {
    if data.len() < 4 || data[..2] != [0xFF, 0xD8] {
        return false;
    }
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            i += 2;
            continue;
        }
        if marker == 0xDA {
            break;
        }
        let len = usize::from(u16::from_be_bytes([data[i + 2], data[i + 3]]));
        if len < 2 || i + 2 + len > data.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && len >= 8 {
            return data[i + 9] == 4;
        }
        i += 2 + len;
    }
    false
}

/// Whether a BMP has a bit depth the renderer's BMP decoder cannot read.
fn bmp_needs_rewrite(data: &[u8]) -> bool {
    if data.len() < 54 || &data[..2] != b"BM" {
        return false;
    }
    let bpp = u16::from_le_bytes([data[28], data[29]]);
    !matches!(bpp, 1 | 4 | 8 | 24)
}

fn decode_rgba(image: &ImageAsset) -> Option<(u32, u32, Vec<u8>)> {
    match image.format {
        ImageFormat::Png => decode_png(&image.encoded),
        ImageFormat::Jpeg => decode_jpeg(&image.encoded),
        ImageFormat::Bmp => decode_bmp(&image.encoded),
        _ => None,
    }
}

fn decode_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0).max(1)];
    let info = reader.next_frame(&mut buffer).ok()?;
    buffer.truncate(info.buffer_size());
    let pixels = match info.color_type {
        png::ColorType::Rgba => buffer,
        png::ColorType::Rgb => buffer
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::Grayscale => buffer
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buffer
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        _ => return None,
    };
    Some((info.width, info.height, pixels))
}

fn decode_jpeg(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    let data = decoder.decode().ok()?;
    let info = decoder.info()?;
    let pixels = match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        jpeg_decoder::PixelFormat::L8 => data
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        jpeg_decoder::PixelFormat::CMYK32 => data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| {
                let c = u32::from(pixel[0]);
                let m = u32::from(pixel[1]);
                let y = u32::from(pixel[2]);
                let k = u32::from(pixel[3]);
                [
                    ((255 - c) * (255 - k) / 255) as u8,
                    ((255 - m) * (255 - k) / 255) as u8,
                    ((255 - y) * (255 - k) / 255) as u8,
                    255,
                ]
            })
            .collect(),
        _ => return None,
    };
    Some((u32::from(info.width), u32::from(info.height), pixels))
}

fn decode_bmp(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if let Ok(image) = bmp::from_reader(&mut Cursor::new(bytes)) {
        let width = image.get_width();
        let height = image.get_height();
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let pixel = image.get_pixel(x, y);
                rgba.extend_from_slice(&[pixel.r, pixel.g, pixel.b, 255]);
            }
        }
        return Some((width, height, rgba));
    }
    decode_bmp_deep(bytes)
}

/// Decode uncompressed 16- and 32-bit BMPs; the `bmp` crate reads only 1, 4, 8
/// and 24 bits per pixel. Both depths are common in metafile DIB records.
/// Reads the RGBA of one pixel from its encoded bytes.
type PixelReader = Box<dyn Fn(&[u8]) -> [u8; 4]>;

fn decode_bmp_deep(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.len() < 54 || &bytes[..2] != b"BM" {
        return None;
    }
    let u32_at = |offset: usize| -> Option<u32> {
        let slice = bytes.get(offset..offset + 4)?;
        Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    };
    let pixel_offset = u32_at(10)? as usize;
    let header_size = u32_at(14)?;
    if header_size < 40 {
        return None;
    }
    let width = i32::from_le_bytes(bytes.get(18..22)?.try_into().ok()?);
    let raw_height = i32::from_le_bytes(bytes.get(22..26)?.try_into().ok()?);
    let bpp = u16::from_le_bytes(bytes.get(28..30)?.try_into().ok()?);
    let compression = u32_at(30)?;
    if width <= 0 || raw_height == 0 {
        return None;
    }
    let top_down = raw_height < 0;
    let width = width as u32;
    let height = raw_height.unsigned_abs();
    let (row_bytes, read_pixel): (usize, PixelReader) = match bpp {
        32 if compression == 0 => (
            usize::try_from(width).ok()?.checked_mul(4)?,
            // BI_RGB leaves the fourth byte unused; the colour channels are
            // blue, green, red.
            Box::new(|pixel: &[u8]| [pixel[2], pixel[1], pixel[0], 255]),
        ),
        16 if compression == 0 || compression == 3 => {
            let masks = if compression == 3 {
                (u32_at(54)?, u32_at(58)?, u32_at(62)?)
            } else {
                (0x7C00, 0x03E0, 0x001F)
            };
            if masks.0 == 0 || masks.1 == 0 || masks.2 == 0 {
                return None;
            }
            let channel = |value: u32, mask: u32| -> u8 {
                let shift = mask.trailing_zeros();
                let max = mask >> shift;
                let bits = (value & mask) >> shift;
                ((bits * 255 + max / 2) / max) as u8
            };
            let row_bytes = usize::try_from(width).ok()?.checked_mul(2)?.div_ceil(4) * 4;
            let (r, g, b) = masks;
            (
                row_bytes,
                Box::new(move |pixel: &[u8]| {
                    let value = u32::from(u16::from_le_bytes([pixel[0], pixel[1]]));
                    [channel(value, r), channel(value, g), channel(value, b), 255]
                }),
            )
        }
        _ => return None,
    };
    let end = pixel_offset.checked_add(row_bytes.checked_mul(height as usize)?)?;
    if end > bytes.len() {
        return None;
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for row in 0..height {
        let source_row = if top_down { row } else { height - 1 - row };
        let start = pixel_offset + source_row as usize * row_bytes;
        let row_bytes = &bytes[start..start + row_bytes];
        for index in 0..width as usize {
            let pixel = &row_bytes[index * (bpp as usize / 8)..(index + 1) * (bpp as usize / 8)];
            rgba.extend_from_slice(&read_pixel(pixel));
        }
    }
    Some((width, height, rgba))
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let opaque = rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255);
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(if opaque {
            png::ColorType::Rgb
        } else {
            png::ColorType::Rgba
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        if opaque {
            let rgb = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
                .collect::<Vec<u8>>();
            writer.write_image_data(&rgb).ok()?;
        } else {
            writer.write_image_data(rgba).ok()?;
        }
    }
    Some(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ofdbox_folio_ir::ImageEffect;

    fn tiny_png(pixel: [u8; 4]) -> ImageAsset {
        let rgba = pixel.repeat(4);
        let bytes = encode_png(2, 2, &rgba).expect("encode");
        ImageAsset::new(ImageFormat::Png, Arc::from(bytes.as_slice()), 2, 2)
    }

    fn tiny_bmp32() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"BM");
        bytes.extend_from_slice(&(54u32 + 8).to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&54u32.to_le_bytes());
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&2i32.to_le_bytes());
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&8u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        // Two pixels: BGRA (30, 20, 10) and (60, 50, 40).
        bytes.extend_from_slice(&[30, 20, 10, 255, 60, 50, 40, 255]);
        bytes
    }

    #[test]
    fn an_unaffected_image_is_left_alone() {
        let image = tiny_png([10, 20, 30, 255]);
        assert!(bake(&image).is_none());
    }

    #[test]
    fn a_duotone_effect_is_baked_into_the_pixels() {
        let image =
            tiny_png([255, 255, 255, 255]).with_effects(vec![ImageEffect::Duotone {
                dark: ofdbox_folio_ir::Rgba::from_rgb(0, 0, 0),
                light: ofdbox_folio_ir::Rgba::from_rgb(20, 200, 40),
            }]);
        let (format, bytes) = bake(&image).expect("baked");
        assert_eq!(format, ImageFormat::Png);
        let (width, height, pixels) = decode_png(&bytes).expect("decode");
        assert_eq!((width, height), (2, 2));
        assert_eq!(&pixels[0..4], &[20, 200, 40, 255]);
    }

    #[test]
    fn a_cmyk_jpeg_is_detected_from_its_frame_header() {
        // SOI, APP0, SOF0 with four components, EOI.
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(&[0; 14]);
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x01, 0x00, 0x01, 0x04]);
        bytes.extend_from_slice(&[0; 10]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        assert!(jpeg_is_cmyk(&bytes));
        bytes[29] = 3;
        assert!(!jpeg_is_cmyk(&bytes));
        assert!(!jpeg_is_cmyk(b"not a jpeg"));
    }

    #[test]
    fn a_16_bit_bmp_is_rewritten_as_png() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"BM");
        bytes.extend_from_slice(&(54u32 + 4).to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&54u32.to_le_bytes());
        bytes.extend_from_slice(&40u32.to_le_bytes());
        bytes.extend_from_slice(&2i32.to_le_bytes());
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 16]);
        // Two RGB555 pixels: red 0x7C00, green 0x03E0.
        bytes.extend_from_slice(&[0x00, 0x7C, 0xE0, 0x03]);
        let image = ImageAsset::new(ImageFormat::Bmp, Arc::from(bytes.as_slice()), 2, 1);
        assert!(bmp_needs_rewrite(&bytes));
        let (format, baked) = bake(&image).expect("baked");
        assert_eq!(format, ImageFormat::Png);
        let (width, height, pixels) = decode_png(&baked).expect("decode");
        assert_eq!((width, height), (2, 1));
        assert_eq!(&pixels[0..8], &[255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn a_32_bit_bmp_is_rewritten_as_png() {
        let bytes = tiny_bmp32();
        assert!(bmp_needs_rewrite(&bytes));
        let image = ImageAsset::new(ImageFormat::Bmp, Arc::from(bytes.as_slice()), 2, 1);
        let (format, baked) = bake(&image).expect("baked");
        assert_eq!(format, ImageFormat::Png);
        let (width, height, pixels) = decode_png(&baked).expect("decode");
        assert_eq!((width, height), (2, 1));
        assert_eq!(&pixels[0..8], &[10, 20, 30, 255, 40, 50, 60, 255]);
    }
}
