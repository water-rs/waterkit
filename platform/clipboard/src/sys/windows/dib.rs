//! Windows `CF_DIBV5` and `CF_DIB` <-> straight-alpha RGBA8 conversion.

use crate::content::Image;
use crate::error::ClipboardError;
use image::ImageFormat;

const BITMAPINFOHEADER_SIZE_U32: u32 = 40;
const BITMAPINFOHEADER_SIZE: usize = BITMAPINFOHEADER_SIZE_U32 as usize;
const BITMAPV2INFOHEADER_SIZE: usize = 52;
const BITMAPV3INFOHEADER_SIZE: usize = 56;
const BITMAPV5HEADER_SIZE_U32: u32 = 124;
const BITMAPV5HEADER_SIZE: usize = BITMAPV5HEADER_SIZE_U32 as usize;
const BITMAPFILEHEADER_SIZE: usize = 14;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

/// `LCS_sRGB` (`'sRGB'` in big-endian, `0x73524742`).
const LCS_SRGB: u32 = 0x7352_4742;
/// `LCS_GM_IMAGES` (4).
const LCS_GM_IMAGES: u32 = 4;

const DEFAULT_RED_MASK: u32 = 0x00FF_0000;
const DEFAULT_GREEN_MASK: u32 = 0x0000_FF00;
const DEFAULT_BLUE_MASK: u32 = 0x0000_00FF;
const DEFAULT_ALPHA_MASK: u32 = 0xFF00_0000;

/// Encode straight-alpha RGBA8 pixels into a bottom-up 32-bit BGRA `CF_DIBV5`
/// buffer (`BITMAPV5HEADER` + pixel data).
#[cfg(any(target_os = "windows", test))]
pub fn encode_dibv5(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, ClipboardError> {
    if width == 0 || height == 0 {
        return Err(ClipboardError::InvalidImage(
            "cannot encode a zero-sized DIBV5 image".into(),
        ));
    }
    let width_i32 = i32::try_from(width)
        .map_err(|_| ClipboardError::InvalidImage("image width exceeds i32::MAX".into()))?;
    let height_i32 = i32::try_from(height)
        .map_err(|_| ClipboardError::InvalidImage("image height exceeds i32::MAX".into()))?;
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| ClipboardError::InvalidImage("image size overflow".into()))?;
    if rgba.len() != pixel_bytes {
        return Err(ClipboardError::InvalidImage(format!(
            "RGBA byte length {} does not match {width}x{height}x4",
            rgba.len()
        )));
    }
    let size_image = u32::try_from(pixel_bytes)
        .map_err(|_| ClipboardError::InvalidImage("image exceeds 4 GiB DIB limit".into()))?;

    let mut out = vec![0u8; BITMAPV5HEADER_SIZE + pixel_bytes];
    // BITMAPV5HEADER (124 bytes, little-endian)
    write_u32_le(&mut out, 0, BITMAPV5HEADER_SIZE_U32);
    write_i32_le(&mut out, 4, width_i32);
    // Positive height encodes bottom-up rows, which every legacy Win32 reader accepts.
    write_i32_le(&mut out, 8, height_i32);
    write_u16_le(&mut out, 12, 1); // bV5Planes
    write_u16_le(&mut out, 14, 32); // bV5BitCount
    write_u32_le(&mut out, 16, BI_RGB); // bV5Compression
    write_u32_le(&mut out, 20, size_image); // bV5SizeImage
    write_u32_le(&mut out, 40, DEFAULT_RED_MASK);
    write_u32_le(&mut out, 44, DEFAULT_GREEN_MASK);
    write_u32_le(&mut out, 48, DEFAULT_BLUE_MASK);
    write_u32_le(&mut out, 52, DEFAULT_ALPHA_MASK);
    write_u32_le(&mut out, 56, LCS_SRGB);
    write_u32_le(&mut out, 108, LCS_GM_IMAGES);

    let row_bytes = (width as usize) * 4;
    let dst_pixels = &mut out[BITMAPV5HEADER_SIZE..];
    for y in 0..(height as usize) {
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_y = (height as usize) - 1 - y;
        let dst_row = &mut dst_pixels[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = src_px[3]; // A
        }
    }

    Ok(out)
}

/// Decode a `CF_DIB` or `CF_DIBV5` buffer into straight-alpha RGBA8 pixels.
#[cfg(any(target_os = "windows", test))]
pub fn decode_dib(dib: &[u8]) -> Result<Image, ClipboardError> {
    if dib.len() < BITMAPINFOHEADER_SIZE {
        return Err(ClipboardError::InvalidImage(
            "DIB buffer is smaller than BITMAPINFOHEADER".into(),
        ));
    }

    let header_size = read_u32_le(dib, 0) as usize;
    if header_size < BITMAPINFOHEADER_SIZE || header_size > dib.len() {
        return Err(ClipboardError::InvalidImage(format!(
            "invalid DIB header size {header_size}"
        )));
    }

    let raw_width = read_i32_le(dib, 4);
    let raw_height = read_i32_le(dib, 8);
    let bit_count = read_u16_le(dib, 14);
    let compression = read_u32_le(dib, 16);
    let clr_used = read_u32_le(dib, 32) as usize;

    if raw_width <= 0 || raw_height == 0 || raw_height == i32::MIN {
        return Err(ClipboardError::InvalidImage(format!(
            "invalid DIB dimensions {raw_width}x{raw_height}"
        )));
    }
    let width = raw_width.cast_unsigned();
    let height = raw_height.unsigned_abs();
    let top_down = raw_height < 0;

    let extra_mask_bytes = if header_size == BITMAPINFOHEADER_SIZE {
        match compression {
            BI_BITFIELDS => 12,
            BI_ALPHABITFIELDS => 16,
            _ => 0,
        }
    } else {
        0
    };

    let palette_entries = if bit_count <= 8 {
        if clr_used == 0 {
            1usize << bit_count
        } else {
            clr_used
        }
    } else {
        clr_used
    };
    let palette_bytes = palette_entries
        .checked_mul(4)
        .ok_or_else(|| ClipboardError::InvalidImage("DIB palette size overflow".into()))?;

    let mut pixel_offset = header_size
        .checked_add(extra_mask_bytes)
        .and_then(|n| n.checked_add(palette_bytes))
        .ok_or_else(|| ClipboardError::InvalidImage("DIB pixel offset overflow".into()))?;

    // If a BITMAPV5HEADER embeds an ICC profile immediately before pixel data,
    // skip it. Most writers place the profile after pixel data instead.
    if header_size >= BITMAPV5HEADER_SIZE {
        let profile_data = read_u32_le(dib, 112) as usize;
        let profile_size = read_u32_le(dib, 116) as usize;
        if profile_size > 0 && profile_data == pixel_offset {
            pixel_offset = pixel_offset.checked_add(profile_size).ok_or_else(|| {
                ClipboardError::InvalidImage("DIB profile offset overflow".into())
            })?;
        }
    }

    if pixel_offset > dib.len() {
        return Err(ClipboardError::InvalidImage(
            "DIB pixel offset exceeds buffer length".into(),
        ));
    }

    match (bit_count, compression) {
        (32, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) => decode_32bpp(
            dib,
            header_size,
            compression,
            pixel_offset,
            width,
            height,
            top_down,
        ),
        (24, BI_RGB) => decode_24bpp(dib, pixel_offset, width, height, top_down),
        _ => decode_via_bmp_wrapper(dib, pixel_offset),
    }
}

struct BitfieldLayout {
    r_mask: u32,
    g_mask: u32,
    b_mask: u32,
    a_mask: u32,
    implicit_alpha: bool,
    pixel_offset: usize,
}

fn resolve_32bpp_layout(
    dib: &[u8],
    header_size: usize,
    compression: u32,
    mut pixel_offset: usize,
    expected_bytes: usize,
) -> Result<BitfieldLayout, ClipboardError> {
    if header_size >= BITMAPV2INFOHEADER_SIZE
        && matches!(compression, BI_BITFIELDS | BI_ALPHABITFIELDS)
    {
        let r_mask = read_u32_le(dib, 40);
        let g_mask = read_u32_le(dib, 44);
        let b_mask = read_u32_le(dib, 48);
        let a_mask = if header_size >= BITMAPV3INFOHEADER_SIZE {
            read_u32_le(dib, 52)
        } else {
            0
        };
        // Some Windows writers emit a redundant 12-byte copy of the RGB masks
        // right after a V4/V5 header when `bV5Compression == BI_BITFIELDS`.
        if pixel_offset + 12 + expected_bytes == dib.len()
            && dib[pixel_offset..pixel_offset + 12] == dib[40..52]
        {
            pixel_offset += 12;
        }
        return Ok(BitfieldLayout {
            r_mask,
            g_mask,
            b_mask,
            a_mask,
            implicit_alpha: false,
            pixel_offset,
        });
    }

    if header_size == BITMAPINFOHEADER_SIZE
        && matches!(compression, BI_BITFIELDS | BI_ALPHABITFIELDS)
    {
        if dib.len() < BITMAPINFOHEADER_SIZE + 12 {
            return Err(ClipboardError::InvalidImage(
                "truncated BI_BITFIELDS masks".into(),
            ));
        }
        let r_mask = read_u32_le(dib, 40);
        let g_mask = read_u32_le(dib, 44);
        let b_mask = read_u32_le(dib, 48);
        let a_mask = if compression == BI_ALPHABITFIELDS {
            if dib.len() < BITMAPINFOHEADER_SIZE + 16 {
                return Err(ClipboardError::InvalidImage(
                    "truncated BI_ALPHABITFIELDS masks".into(),
                ));
            }
            read_u32_le(dib, 52)
        } else {
            0
        };
        return Ok(BitfieldLayout {
            r_mask,
            g_mask,
            b_mask,
            a_mask,
            implicit_alpha: false,
            pixel_offset,
        });
    }

    if header_size >= BITMAPV3INFOHEADER_SIZE {
        let a_mask = read_u32_le(dib, 52);
        return Ok(BitfieldLayout {
            r_mask: DEFAULT_RED_MASK,
            g_mask: DEFAULT_GREEN_MASK,
            b_mask: DEFAULT_BLUE_MASK,
            a_mask,
            implicit_alpha: a_mask == 0,
            pixel_offset,
        });
    }

    // Legacy 40-byte BITMAPINFOHEADER 32-bit BI_RGB has no alpha mask field.
    // Preserve alpha when any pixel sets it; otherwise promote all-zero alpha
    // (common in GDI screenshots) to opaque 255.
    Ok(BitfieldLayout {
        r_mask: DEFAULT_RED_MASK,
        g_mask: DEFAULT_GREEN_MASK,
        b_mask: DEFAULT_BLUE_MASK,
        a_mask: DEFAULT_ALPHA_MASK,
        implicit_alpha: true,
        pixel_offset,
    })
}

fn decode_32bpp(
    dib: &[u8],
    header_size: usize,
    compression: u32,
    pixel_offset: usize,
    width: u32,
    height: u32,
    top_down: bool,
) -> Result<Image, ClipboardError> {
    let expected_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| ClipboardError::InvalidImage("DIB pixel buffer overflow".into()))?;

    let layout = resolve_32bpp_layout(dib, header_size, compression, pixel_offset, expected_bytes)?;
    let pixels = dib
        .get(layout.pixel_offset..layout.pixel_offset + expected_bytes)
        .ok_or_else(|| ClipboardError::InvalidImage("truncated 32-bit DIB pixel data".into()))?;

    let row_bytes = (width as usize) * 4;
    let mut out = vec![0u8; expected_bytes];
    let standard_bgra = layout.r_mask == DEFAULT_RED_MASK
        && layout.g_mask == DEFAULT_GREEN_MASK
        && layout.b_mask == DEFAULT_BLUE_MASK
        && (layout.a_mask == DEFAULT_ALPHA_MASK || layout.a_mask == 0);

    let mut any_nonzero_alpha = false;
    for src_y in 0..(height as usize) {
        let src_row = &pixels[src_y * row_bytes..(src_y + 1) * row_bytes];
        let dst_y = if top_down {
            src_y
        } else {
            (height as usize) - 1 - src_y
        };
        let dst_row = &mut out[dst_y * row_bytes..(dst_y + 1) * row_bytes];

        if standard_bgra {
            for (src_px, dst_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                let alpha = if layout.a_mask == 0 && !layout.implicit_alpha {
                    255
                } else {
                    any_nonzero_alpha |= src_px[3] != 0;
                    src_px[3]
                };
                dst_px[3] = alpha;
            }
        } else {
            let r_shift = ChannelMask::new(layout.r_mask);
            let g_shift = ChannelMask::new(layout.g_mask);
            let b_shift = ChannelMask::new(layout.b_mask);
            let a_shift = ChannelMask::new(layout.a_mask);
            for (src_px, dst_px) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                let word = u32::from_le_bytes(*src_px);
                dst_px[0] = r_shift.extract(word);
                dst_px[1] = g_shift.extract(word);
                dst_px[2] = b_shift.extract(word);
                dst_px[3] = if layout.a_mask == 0 {
                    255
                } else {
                    a_shift.extract(word)
                };
            }
        }
    }

    if layout.implicit_alpha && !any_nonzero_alpha {
        for px in out.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    Ok(Image::new(width, height, out))
}

fn decode_24bpp(
    dib: &[u8],
    pixel_offset: usize,
    width: u32,
    height: u32,
    top_down: bool,
) -> Result<Image, ClipboardError> {
    let raw_row = (width as usize)
        .checked_mul(3)
        .ok_or_else(|| ClipboardError::InvalidImage("24-bit DIB row overflow".into()))?;
    let stride = raw_row
        .checked_add(3)
        .map(|n| n & !3)
        .ok_or_else(|| ClipboardError::InvalidImage("24-bit DIB stride overflow".into()))?;
    let required = stride
        .checked_mul(height as usize)
        .ok_or_else(|| ClipboardError::InvalidImage("24-bit DIB size overflow".into()))?;
    let pixels = dib
        .get(pixel_offset..pixel_offset + required)
        .ok_or_else(|| ClipboardError::InvalidImage("truncated 24-bit DIB pixel data".into()))?;

    let dst_row_bytes = (width as usize) * 4;
    let mut out = vec![0u8; dst_row_bytes * (height as usize)];

    for src_y in 0..(height as usize) {
        let src_row = &pixels[src_y * stride..src_y * stride + raw_row];
        let dst_y = if top_down {
            src_y
        } else {
            (height as usize) - 1 - src_y
        };
        let dst_row = &mut out[dst_y * dst_row_bytes..(dst_y + 1) * dst_row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<3>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = 255;
        }
    }

    Ok(Image::new(width, height, out))
}

fn decode_via_bmp_wrapper(dib: &[u8], pixel_offset: usize) -> Result<Image, ClipboardError> {
    let file_size = u32::try_from(BITMAPFILEHEADER_SIZE + dib.len())
        .map_err(|_| ClipboardError::InvalidImage("DIB exceeds BMP file size limit".into()))?;
    let data_offset = u32::try_from(BITMAPFILEHEADER_SIZE + pixel_offset)
        .map_err(|_| ClipboardError::InvalidImage("DIB pixel offset exceeds u32".into()))?;

    let mut bmp = Vec::with_capacity(BITMAPFILEHEADER_SIZE + dib.len());
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&data_offset.to_le_bytes());
    bmp.extend_from_slice(dib);

    let decoded = image::load_from_memory_with_format(&bmp, ImageFormat::Bmp).map_err(|error| {
        ClipboardError::InvalidImage(format!("failed to decode DIB via BMP decoder: {error}"))
    })?;
    let rgba = decoded.to_rgba8();
    Ok(Image::new(rgba.width(), rgba.height(), rgba.into_raw()))
}

struct ChannelMask {
    mask: u32,
    shift: u32,
    max: u32,
}

impl ChannelMask {
    const fn new(mask: u32) -> Self {
        if mask == 0 {
            return Self {
                mask: 0,
                shift: 0,
                max: 0,
            };
        }
        let shift = mask.trailing_zeros();
        let max = mask >> shift;
        Self { mask, shift, max }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "normalized channel value is always within 0..=255"
    )]
    fn extract(&self, pixel: u32) -> u8 {
        if self.max == 0 {
            return 0;
        }
        let raw = (pixel & self.mask) >> self.shift;
        if self.max == 255 {
            raw as u8
        } else {
            ((u64::from(raw) * 255 + u64::from(self.max) / 2) / u64::from(self.max)) as u8
        }
    }
}

const fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

const fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

const fn read_i32_le(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn write_u16_le(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32_le(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_i32_le(bytes: &mut [u8], offset: usize, value: i32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::{
        BI_BITFIELDS, BI_RGB, BITMAPINFOHEADER_SIZE, BITMAPINFOHEADER_SIZE_U32,
        BITMAPV5HEADER_SIZE, decode_dib, encode_dibv5, write_i32_le, write_u16_le, write_u32_le,
    };

    #[test]
    fn round_trips_dibv5_with_alpha() {
        let pixels = vec![
            255, 0, 0, 255, // top-left: opaque red
            0, 0, 255, 128, // top-right: semi-transparent blue
            0, 255, 0, 0, // bottom-left: transparent green
            10, 20, 30, 40, // bottom-right
        ];
        let encoded = encode_dibv5(2, 2, &pixels).unwrap();
        let decoded = decode_dib(&encoded).unwrap();
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 2);
        assert_eq!(decoded.bytes(), pixels.as_slice());
    }

    #[test]
    fn decodes_24bit_padded_bottom_up_dib() {
        // 1x2 image: 3 bytes per row padded to 4-byte stride.
        let mut dib = vec![0u8; BITMAPINFOHEADER_SIZE + 8];
        write_u32_le(&mut dib, 0, BITMAPINFOHEADER_SIZE_U32);
        write_i32_le(&mut dib, 4, 1);
        write_i32_le(&mut dib, 8, 2); // bottom-up
        write_u16_le(&mut dib, 12, 1);
        write_u16_le(&mut dib, 14, 24);
        write_u32_le(&mut dib, 16, BI_RGB);
        // Bottom row (y = 1): BGR = (10, 20, 30)
        dib[40..43].copy_from_slice(&[10, 20, 30]);
        // Top row (y = 0): BGR = (40, 50, 60)
        dib[44..47].copy_from_slice(&[40, 50, 60]);

        let decoded = decode_dib(&dib).unwrap();
        assert_eq!(decoded.width(), 1);
        assert_eq!(decoded.height(), 2);
        assert_eq!(decoded.bytes(), &[60, 50, 40, 255, 30, 20, 10, 255]);
    }

    #[test]
    fn promotes_all_zero_alpha_in_legacy_32bit_dib_to_opaque() {
        let mut dib = vec![0u8; BITMAPINFOHEADER_SIZE + 4];
        write_u32_le(&mut dib, 0, BITMAPINFOHEADER_SIZE_U32);
        write_i32_le(&mut dib, 4, 1);
        write_i32_le(&mut dib, 8, -1); // top-down
        write_u16_le(&mut dib, 12, 1);
        write_u16_le(&mut dib, 14, 32);
        write_u32_le(&mut dib, 16, BI_RGB);
        dib[40..44].copy_from_slice(&[1, 2, 3, 0]);

        let decoded = decode_dib(&dib).unwrap();
        assert_eq!(decoded.bytes(), &[3, 2, 1, 255]);
    }

    #[test]
    fn handles_dibv5_bi_bitfields_with_redundant_mask_dwords() {
        let mut dib = encode_dibv5(1, 1, &[11, 22, 33, 44]).unwrap();
        write_u32_le(&mut dib, 16, BI_BITFIELDS);
        let masks = dib[40..52].to_vec();
        let pixels = dib[BITMAPV5HEADER_SIZE..].to_vec();
        dib.truncate(BITMAPV5HEADER_SIZE);
        dib.extend_from_slice(&masks);
        dib.extend_from_slice(&pixels);

        let decoded = decode_dib(&dib).unwrap();
        assert_eq!(decoded.bytes(), &[11, 22, 33, 44]);
    }
}
