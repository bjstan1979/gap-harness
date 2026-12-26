use crate::provider::types::ImageAttachment;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageEncoder};
use std::io::Cursor;

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

/// Match Pi coding agent's inline image limits (4.5 MiB base64 headroom below 5 MiB provider caps).
pub const DEFAULT_MAX_WIDTH: u32 = 2000;
pub const DEFAULT_MAX_HEIGHT: u32 = 2000;
pub const DEFAULT_MAX_BASE64_BYTES: usize = 4_500_000;
const JPEG_QUALITIES: &[u8] = &[80, 70, 55, 40];
const MAX_DECODE_DIMENSION: u32 = 16_384;
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub attachment: ImageAttachment,
    pub text_note: String,
    #[cfg(test)]
    pub width: u32,
    #[cfg(test)]
    pub height: u32,
    #[cfg(test)]
    pub was_resized: bool,
}

/// Detect supported image MIME type by inspecting magic bytes (matching Pi's `utils/mime.js`).
pub fn detect_supported_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        // Reject JPEG-LS (0xF7) which standard decoders/models do not accept.
        return if bytes[3] == 0xf7 {
            None
        } else {
            Some("image/jpeg")
        };
    }
    if bytes.starts_with(&PNG_SIGNATURE) {
        return if is_valid_static_png(bytes) {
            Some("image/png")
        } else {
            None
        };
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") && is_valid_bmp(bytes) {
        return Some("image/bmp");
    }
    None
}

fn is_valid_static_png(bytes: &[u8]) -> bool {
    if bytes.len() < 16 {
        return false;
    }
    let ihdr_len = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if ihdr_len != 13 || &bytes[12..16] != b"IHDR" {
        return false;
    }
    // Reject animated PNGs (acTL chunk appearing before IDAT), matching Pi.
    let mut offset = PNG_SIGNATURE.len();
    while offset + 8 <= bytes.len() {
        let chunk_len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        if chunk_type == b"acTL" {
            return false;
        }
        if chunk_type == b"IDAT" {
            return true;
        }
        let Some(next) = offset
            .checked_add(12)
            .and_then(|v| v.checked_add(chunk_len))
        else {
            return true;
        };
        if next <= offset || next > bytes.len() {
            return true;
        }
        offset = next;
    }
    true
}

fn is_valid_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 26 {
        return false;
    }
    let declared_size = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    let pixel_offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]);
    let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
    if declared_size != 0 && declared_size < 26 {
        return false;
    }
    let Some(min_offset) = 14u32.checked_add(dib_size) else {
        return false;
    };
    if pixel_offset < min_offset {
        return false;
    }
    if declared_size != 0 && pixel_offset >= declared_size {
        return false;
    }
    let (planes, bpp) = if dib_size == 12 {
        (
            u16::from_le_bytes([bytes[22], bytes[23]]),
            u16::from_le_bytes([bytes[24], bytes[25]]),
        )
    } else if (40..=124).contains(&dib_size) {
        if bytes.len() < 30 {
            return false;
        }
        (
            u16::from_le_bytes([bytes[26], bytes[27]]),
            u16::from_le_bytes([bytes[28], bytes[29]]),
        )
    } else {
        return false;
    };
    planes == 1 && matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32)
}

fn encode_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn encode_png(img: &DynamicImage) -> Option<Vec<u8>> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(&rgba, w, h, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(out)
}

fn has_non_opaque_alpha(img: &DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return false;
    }
    img.to_rgba8().pixels().any(|p| p.0[3] < 255)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let (w, h) = img.dimensions();
    let rgb_buf: Vec<u8> = if img.color().has_alpha() {
        // Composite transparent pixels over white instead of flattening alpha to black.
        let rgba = img.to_rgba8();
        let mut out = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for p in rgba.pixels() {
            let [r, g, b, a] = p.0;
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            out.push(((u16::from(r) * alpha + 255 * inv) / 255) as u8);
            out.push(((u16::from(g) * alpha + 255 * inv) / 255) as u8);
            out.push(((u16::from(b) * alpha + 255 * inv) / 255) as u8);
        }
        out
    } else {
        img.to_rgb8().into_raw()
    };
    let mut out = Vec::new();
    let mut cursor = Cursor::new(&mut out);
    let mut encoder = JpegEncoder::new_with_quality(&mut cursor, quality);
    encoder
        .encode(&rgb_buf, w, h, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

pub fn process_image(bytes: &[u8], detected_mime: &str) -> Result<ProcessedImage, String> {
    process_image_with_limits(
        bytes,
        detected_mime,
        DEFAULT_MAX_WIDTH,
        DEFAULT_MAX_HEIGHT,
        DEFAULT_MAX_BASE64_BYTES,
    )
}

pub fn process_image_with_limits(
    bytes: &[u8],
    detected_mime: &str,
    max_width: u32,
    max_height: u32,
    max_base64_bytes: usize,
) -> Result<ProcessedImage, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("[Image omitted: failed to read {detected_mime}: {e}]"))?;
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("[Image omitted: failed to decode {detected_mime}: {e}]"))?;
    let (orig_w, orig_h) = decoded.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err("[Image omitted: image has zero dimensions.]".into());
    }

    let mut converted_from: Option<&str> = None;
    let (working_bytes, working_mime): (Vec<u8>, &str) = match detected_mime {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => (bytes.to_vec(), detected_mime),
        other => {
            let png = encode_png(&decoded).ok_or_else(|| {
                "[Image omitted: could not be converted to a supported inline image format.]"
                    .to_string()
            })?;
            converted_from = Some(other);
            (png, "image/png")
        }
    };

    let b64_len = working_bytes.len().div_ceil(3) * 4;
    if orig_w <= max_width && orig_h <= max_height && b64_len < max_base64_bytes {
        let data = encode_base64(&working_bytes);
        let text_note = format_image_note(
            working_mime,
            converted_from,
            orig_w,
            orig_h,
            orig_w,
            orig_h,
            false,
        );
        return Ok(ProcessedImage {
            attachment: ImageAttachment {
                mime_type: working_mime.to_string(),
                data,
            },
            text_note,
            #[cfg(test)]
            width: orig_w,
            #[cfg(test)]
            height: orig_h,
            #[cfg(test)]
            was_resized: false,
        });
    }

    let mut target_w = orig_w;
    let mut target_h = orig_h;
    if target_w > max_width {
        target_h =
            ((u64::from(target_h) * u64::from(max_width)) / u64::from(target_w)).max(1) as u32;
        target_w = max_width;
    }
    if target_h > max_height {
        target_w =
            ((u64::from(target_w) * u64::from(max_height)) / u64::from(target_h)).max(1) as u32;
        target_h = max_height;
    }

    let mut cur_w = target_w.max(1);
    let mut cur_h = target_h.max(1);
    loop {
        let resized = if cur_w == orig_w && cur_h == orig_h {
            decoded.clone()
        } else {
            decoded.resize_exact(cur_w, cur_h, FilterType::Lanczos3)
        };

        let preserve_alpha = has_non_opaque_alpha(&resized);
        let png_cand = encode_png(&resized).map(|b| ("image/png", b));
        let first_jpeg = encode_jpeg(&resized, JPEG_QUALITIES[0]).map(|b| ("image/jpeg", b));

        // Preserve transparency by preferring PNG first when the image has non-opaque alpha;
        // otherwise match Pi by preferring the smaller of PNG vs quality-80 JPEG first.
        let mut candidates: Vec<(&'static str, Vec<u8>)> = match (png_cand, first_jpeg) {
            (Some(p), Some(j)) if !preserve_alpha && j.1.len() < p.1.len() => vec![j, p],
            (Some(p), Some(j)) => vec![p, j],
            (Some(p), None) => vec![p],
            (None, Some(j)) => vec![j],
            (None, None) => Vec::new(),
        };
        for &q in &JPEG_QUALITIES[1..] {
            if let Some(j) = encode_jpeg(&resized, q) {
                candidates.push(("image/jpeg", j));
            }
        }

        for (mime, raw) in candidates {
            let enc_len = raw.len().div_ceil(3) * 4;
            if enc_len < max_base64_bytes {
                let data = encode_base64(&raw);
                let was_resized = cur_w != orig_w || cur_h != orig_h;
                let text_note = format_image_note(
                    mime,
                    converted_from,
                    orig_w,
                    orig_h,
                    cur_w,
                    cur_h,
                    was_resized,
                );
                return Ok(ProcessedImage {
                    attachment: ImageAttachment {
                        mime_type: mime.to_string(),
                        data,
                    },
                    text_note,
                    #[cfg(test)]
                    width: cur_w,
                    #[cfg(test)]
                    height: cur_h,
                    #[cfg(test)]
                    was_resized,
                });
            }
        }

        if cur_w == 1 && cur_h == 1 {
            break;
        }
        let next_w = if cur_w == 1 {
            1
        } else {
            ((cur_w as f64) * 0.75).floor().max(1.0) as u32
        };
        let next_h = if cur_h == 1 {
            1
        } else {
            ((cur_h as f64) * 0.75).floor().max(1.0) as u32
        };
        if next_w == cur_w && next_h == cur_h {
            break;
        }
        cur_w = next_w;
        cur_h = next_h;
    }

    Err("[Image omitted: could not be resized below the inline image size limit.]".into())
}

fn format_image_note(
    mime: &str,
    converted_from: Option<&str>,
    orig_w: u32,
    orig_h: u32,
    width: u32,
    height: u32,
    was_resized: bool,
) -> String {
    let mut lines = vec![format!("Read image file [{mime}]")];
    if let Some(from) = converted_from
        && from != mime
    {
        lines.push(format!("[Image converted from {from} to {mime}.]"));
    }
    if was_resized {
        let scale = f64::from(orig_w) / f64::from(width.max(1));
        lines.push(format!(
            "[Image: original {orig_w}x{orig_h}, displayed at {width}x{height}. Multiply coordinates by {scale:.2} to map to original image.]"
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, Rgb, RgbImage};

    fn make_image_bytes(w: u32, h: u32, fmt: ImageFormat) -> Vec<u8> {
        let mut img = RgbImage::new(w, h);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), fmt)
            .unwrap();
        out
    }

    #[test]
    fn detects_supported_formats_and_rejects_invalid_headers() {
        let png = make_image_bytes(8, 8, ImageFormat::Png);
        let jpg = make_image_bytes(8, 8, ImageFormat::Jpeg);
        let gif = make_image_bytes(8, 8, ImageFormat::Gif);
        let bmp = make_image_bytes(8, 8, ImageFormat::Bmp);
        assert_eq!(detect_supported_image_mime(&png), Some("image/png"));
        assert_eq!(detect_supported_image_mime(&jpg), Some("image/jpeg"));
        assert_eq!(detect_supported_image_mime(&gif), Some("image/gif"));
        assert_eq!(detect_supported_image_mime(&bmp), Some("image/bmp"));
        assert_eq!(
            detect_supported_image_mime(b"RIFF1234WEBP"),
            Some("image/webp")
        );
        // Reject JPEG-LS and plain text
        assert_eq!(detect_supported_image_mime(&[0xff, 0xd8, 0xff, 0xf7]), None);
        assert_eq!(detect_supported_image_mime(b"hello world"), None);
    }

    #[test]
    fn converts_bmp_to_png_and_resizes_oversized_images_with_coordinate_note() {
        let bmp = make_image_bytes(32, 16, ImageFormat::Bmp);
        let converted = process_image(&bmp, "image/bmp").unwrap();
        assert_eq!(converted.attachment.mime_type, "image/png");
        assert!(converted.text_note.contains("Read image file [image/png]"));
        assert!(
            converted
                .text_note
                .contains("converted from image/bmp to image/png")
        );
        assert!(!converted.was_resized);

        let large_png = make_image_bytes(400, 200, ImageFormat::Png);
        let resized =
            process_image_with_limits(&large_png, "image/png", 100, 100, DEFAULT_MAX_BASE64_BYTES)
                .unwrap();
        assert!(resized.was_resized);
        assert_eq!((resized.width, resized.height), (100, 50));
        assert!(
            resized
                .text_note
                .contains("original 400x200, displayed at 100x50")
        );
        assert!(resized.text_note.contains("Multiply coordinates by 4.00"));
    }

    #[test]
    fn bmp_dib_size_overflow_does_not_panic_and_alpha_png_is_preserved() {
        // R1: dib_size = u32::MAX must not overflow `14 + dib_size` in debug builds.
        let mut bad_bmp = vec![0u8; 26];
        bad_bmp[0] = b'B';
        bad_bmp[1] = b'M';
        bad_bmp[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(detect_supported_image_mime(&bad_bmp), None);

        // R4: Oversized RGBA PNG with transparent pixels prefers PNG over JPEG to preserve alpha.
        let mut rgba = image::RgbaImage::new(240, 120);
        for (x, y, px) in rgba.enumerate_pixels_mut() {
            let alpha = if (x + y) % 2 == 0 { 0 } else { 255 };
            *px = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, alpha]);
        }
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let processed =
            process_image_with_limits(&png_bytes, "image/png", 100, 100, DEFAULT_MAX_BASE64_BYTES)
                .unwrap();
        assert_eq!(processed.attachment.mime_type, "image/png");
    }
}
