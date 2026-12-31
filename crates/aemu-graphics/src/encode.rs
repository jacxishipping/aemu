//! Pure-Rust PNG/JPEG encoding and PNG decoding.

use std::io::Cursor;

use aemu_core::ImageFormat;
use jpeg_encoder::{ColorType as JpegColorType, Encoder as JpegEncoder};
use png::{BitDepth, ColorType as PngColorType, Compression, Encoder as PngEncoder};

use crate::error::GraphicsError;
use crate::framebuffer::{EncodedImage, Framebuffer, validate_dimensions};

/// Encodes raw RGBA8888 pixels into `format`.
///
/// * PNG: lossless RGBA8 (`png` crate, fast compression profile).
/// * JPEG: 4:2:0 or default encoder sampling, `quality` in `1..=100`; alpha is ignored
///   and RGB values are encoded as-is, so transparent pixels keep their RGB color.
///   Dimensions must fit in `u16` (max 65535).
pub fn encode_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
    format: ImageFormat,
    jpeg_quality: u8,
) -> Result<EncodedImage, GraphicsError> {
    let expected = validate_dimensions(width, height)?;
    if rgba.len() != expected {
        return Err(GraphicsError::DataLength {
            expected,
            actual: rgba.len(),
        });
    }
    let data = match format {
        ImageFormat::Png => encode_rgba_png(width, height, rgba)?,
        ImageFormat::Jpeg => encode_rgba_jpeg(width, height, rgba, jpeg_quality)?,
    };
    Ok(EncodedImage {
        width,
        height,
        format,
        data,
    })
}

/// Encodes raw RGBA8888 pixels as PNG bytes.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, GraphicsError> {
    let expected = validate_dimensions(width, height)?;
    if rgba.len() != expected {
        return Err(GraphicsError::DataLength {
            expected,
            actual: rgba.len(),
        });
    }
    let mut out = Vec::new();
    {
        let mut encoder = PngEncoder::new(&mut out, width, height);
        encoder.set_color(PngColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        encoder.set_compression(Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
        writer.finish()?;
    }
    Ok(out)
}

/// Encodes raw RGBA8888 pixels as JPEG bytes (alpha ignored).
pub fn encode_rgba_jpeg(
    width: u32,
    height: u32,
    rgba: &[u8],
    quality: u8,
) -> Result<Vec<u8>, GraphicsError> {
    let expected = validate_dimensions(width, height)?;
    if rgba.len() != expected {
        return Err(GraphicsError::DataLength {
            expected,
            actual: rgba.len(),
        });
    }
    if quality == 0 || quality > 100 {
        return Err(GraphicsError::InvalidJpegQuality(quality));
    }
    if width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err(GraphicsError::FormatDimensions { width, height });
    }
    let mut out = Vec::with_capacity(expected / 8);
    let encoder = JpegEncoder::new(&mut out, quality);
    encoder.encode(rgba, width as u16, height as u16, JpegColorType::Rgba)?;
    Ok(out)
}

/// Decodes a PNG file (any color type and bit depth, non-interlaced or interlaced) into
/// an RGBA8888 [`Framebuffer`]. 16-bit samples are stripped to 8 bits. Returns an error
/// for inputs whose decoded size exceeds [`crate::MAX_DIMENSION`].
pub fn decode_png(bytes: &[u8]) -> Result<Framebuffer, GraphicsError> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info()?;
    let size = reader
        .output_buffer_size()
        .ok_or(GraphicsError::InvalidDimensions {
            width: reader.info().width,
            height: reader.info().height,
        })?;
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf)?;
    let width = info.width;
    let height = info.height;
    let line_size = info.line_size;
    let channels = match info.color_type {
        PngColorType::Rgba => 4,
        PngColorType::Rgb => 3,
        PngColorType::GrayscaleAlpha => 2,
        PngColorType::Grayscale => 1,
        _ => {
            return Err(GraphicsError::UnsupportedFormat(
                "unexpected PNG color type",
            ));
        }
    };
    let out_len = validate_dimensions(width, height)?;
    let mut rgba = vec![0u8; out_len];
    for y in 0..height as usize {
        let src_row = &buf[y * line_size..y * line_size + width as usize * channels];
        let dst_row = &mut rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
        match channels {
            4 => dst_row.copy_from_slice(src_row),
            3 => {
                for (dst, src) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(3)) {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                    dst[3] = 255;
                }
            }
            2 => {
                for (dst, src) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(2)) {
                    dst[0] = src[0];
                    dst[1] = src[0];
                    dst[2] = src[0];
                    dst[3] = src[1];
                }
            }
            _ => {
                for (dst, src) in dst_row.chunks_exact_mut(4).zip(src_row.iter()) {
                    dst[0] = *src;
                    dst[1] = *src;
                    dst[2] = *src;
                    dst[3] = 255;
                }
            }
        }
    }
    let mut fb = Framebuffer::from_rgba(width, height, rgba)?;
    fb.clear_damage();
    Ok(fb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::Color;

    fn sample_image(w: u32, h: u32) -> Framebuffer {
        let mut fb = Framebuffer::new(w, h).unwrap();
        for y in 0..h {
            for x in 0..w {
                let c = Color::rgba(
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    ((x + y) * 37 % 256) as u8,
                    if (x + y) % 5 == 0 { 255 } else { 200 },
                );
                fb.set_pixel(x, y, c);
            }
        }
        fb
    }

    #[test]
    fn png_round_trip_exact() {
        let fb = sample_image(37, 23);
        let enc = fb.encode_png().unwrap();
        assert_eq!(&enc.data[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!((enc.width, enc.height), (37, 23));
        assert_eq!(enc.format, ImageFormat::Png);
        let dec = decode_png(&enc.data).unwrap();
        assert_eq!((dec.width(), dec.height()), (37, 23));
        assert_eq!(dec.as_rgba(), fb.as_rgba());
    }

    #[test]
    fn png_round_trip_through_screenshot() {
        let fb = sample_image(16, 9);
        let shot = fb.to_screenshot(ImageFormat::Png, None, 4242).unwrap();
        assert_eq!(shot.width, 16);
        assert_eq!(shot.height, 9);
        assert_eq!(shot.format, ImageFormat::Png);
        assert_eq!(shot.captured_at_ms, 4242);
        assert_eq!(shot.format.mime_type(), "image/png");
        let dec = decode_png(&shot.data).unwrap();
        assert_eq!(dec.as_rgba(), fb.as_rgba());
    }

    #[test]
    fn png_screenshot_scales_to_max_dim() {
        let fb = sample_image(64, 32);
        let shot = fb.to_screenshot(ImageFormat::Png, Some(16), 1).unwrap();
        assert_eq!((shot.width, shot.height), (16, 8));
        let dec = decode_png(&shot.data).unwrap();
        assert_eq!((dec.width(), dec.height()), (16, 8));
    }

    #[test]
    fn jpeg_has_valid_header_and_decodes() {
        let fb = sample_image(31, 17);
        let enc = fb.encode_jpeg(80).unwrap();
        assert_eq!(enc.format, ImageFormat::Jpeg);
        assert!(!enc.data.is_empty());
        // SOI marker.
        assert_eq!(&enc.data[..2], &[0xFF, 0xD8]);
        // EOI marker at the end.
        assert_eq!(&enc.data[enc.data.len() - 2..], &[0xFF, 0xD9]);

        let mut dec = jpeg_decoder::Decoder::new(Cursor::new(&enc.data));
        let pixels = dec.decode().unwrap();
        let info = dec.info().unwrap();
        assert_eq!((info.width, info.height), (31, 17));
        assert!(!pixels.is_empty());
    }

    #[test]
    fn jpeg_rejects_bad_quality() {
        let fb = sample_image(4, 4);
        assert!(matches!(
            fb.encode_jpeg(0),
            Err(GraphicsError::InvalidJpegQuality(0))
        ));
        assert!(matches!(
            fb.encode_jpeg(101),
            Err(GraphicsError::InvalidJpegQuality(101))
        ));
    }

    #[test]
    fn decode_garbage_png_fails() {
        assert!(decode_png(b"not a png").is_err());
    }
}
