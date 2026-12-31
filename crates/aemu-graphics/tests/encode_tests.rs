//! Integration tests for PNG/JPEG encoding and PNG decoding.

use aemu_core::ImageFormat;
use aemu_graphics::{
    Color, EncodedImage, Framebuffer, GraphicsError, decode_png, encode_rgba, encode_rgba_jpeg,
    encode_rgba_png,
};

const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[test]
fn png_round_trip_is_lossless() {
    let mut fb = Framebuffer::new(23, 17).unwrap();
    for y in 0..17u32 {
        for x in 0..23u32 {
            fb.set_pixel(
                x,
                y,
                Color::rgba((x * 11) as u8, (y * 13) as u8, ((x + y) * 7) as u8, 255),
            );
        }
    }
    // Include a semi-transparent pixel to verify PNG keeps RGBA verbatim (not blended).
    fb.set_pixel(0, 0, Color::rgba(1, 2, 3, 77));
    fb.set_pixel(22, 16, Color::rgba(250, 251, 252, 128));

    let png = fb.encode(ImageFormat::Png).unwrap();
    assert_eq!((png.width, png.height), (23, 17));
    assert_eq!(png.format, ImageFormat::Png);
    assert_eq!(&png.data[..8], PNG_SIG);
    assert_eq!(&png.data[12..16], b"IHDR");
    // IHDR width/height big-endian at offsets 16..24.
    assert_eq!(&png.data[16..20], &23u32.to_be_bytes());
    assert_eq!(&png.data[20..24], &17u32.to_be_bytes());

    let decoded = decode_png(&png.data).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (23, 17));
    assert_eq!(decoded.as_rgba(), fb.as_rgba());
    assert_eq!(decoded.get_pixel(0, 0), Some(Color::rgba(1, 2, 3, 77)));
    assert_eq!(
        decoded.get_pixel(22, 16),
        Some(Color::rgba(250, 251, 252, 128))
    );

    // decode_png on a full-size solid fill is exact too.
    let mut solid = Framebuffer::new(64, 48).unwrap();
    solid.fill(Color::rgba(12, 34, 56, 78));
    let enc = solid.encode(ImageFormat::Png).unwrap();
    let back = decode_png(&enc.data).unwrap();
    assert_eq!(back.as_rgba(), solid.as_rgba());
}

#[test]
fn png_1x1_and_many_dims() {
    for &(w, h) in &[
        (1u32, 1u32),
        (1, 7),
        (7, 1),
        (2, 3),
        (64, 1),
        (1, 64),
        (33, 33),
    ] {
        let mut fb = Framebuffer::new(w, h).unwrap();
        fb.fill(Color::rgb(9, 8, 7));
        fb.set_pixel(0, 0, Color::rgba(255, 0, 128, 200));
        let enc = encode_rgba(w, h, fb.as_rgba(), ImageFormat::Png, 85).unwrap();
        assert_eq!((enc.width, enc.height), (w, h), "{w}x{h}");
        let dec = decode_png(&enc.data).unwrap();
        assert_eq!((dec.width(), dec.height()), (w, h), "{w}x{h}");
        assert_eq!(dec.as_rgba(), fb.as_rgba(), "{w}x{h}");
    }
}

#[test]
fn png_decode_rejects_garbage_and_truncated() {
    assert!(matches!(
        decode_png(b"not a png"),
        Err(GraphicsError::PngDecode(_))
    ));
    let fb = Framebuffer::new(8, 8).unwrap();
    let enc = fb.encode(ImageFormat::Png).unwrap();
    let truncated = &enc.data[..enc.data.len() / 2];
    assert!(decode_png(truncated).is_err());
}

#[test]
fn jpeg_is_non_empty_with_valid_header_and_decodable() {
    let mut fb = Framebuffer::new(32, 24).unwrap();
    fb.fill(Color::rgb(30, 120, 200));
    fb.fill_rect(4, 4, 12, 8, Color::rgb(255, 64, 32));
    let jpeg = fb.encode(ImageFormat::Jpeg).unwrap();
    assert_eq!((jpeg.width, jpeg.height), (32, 24));
    assert_eq!(jpeg.format, ImageFormat::Jpeg);
    assert!(!jpeg.data.is_empty());
    // SOI marker + EOI marker.
    assert_eq!(&jpeg.data[..2], &[0xFF, 0xD8]);
    assert!(jpeg.data.len() > 100);
    assert_eq!(&jpeg.data[jpeg.data.len() - 2..], &[0xFF, 0xD9]);

    // Independently decode with jpeg-decoder (dev-dependency) and compare roughly.
    let mut dec = jpeg_decoder::Decoder::new(std::io::Cursor::new(&jpeg.data));
    let pixels = dec.decode().expect("jpeg-decoder must accept our output");
    let info = dec.info().expect("jpeg info");
    assert_eq!((info.width as u32, info.height as u32), (32, 24));
    assert_eq!(pixels.len(), 32 * 24 * 3);
    // Lossy, so compare with a tolerance; flat regions should be close.
    let i = (10 * 32 + 2) * 3;
    assert!((pixels[i] as i32 - 30).abs() < 12, "r={}", pixels[i]);
    assert!(
        (pixels[i + 1] as i32 - 120).abs() < 12,
        "g={}",
        pixels[i + 1]
    );
    assert!(
        (pixels[i + 2] as i32 - 200).abs() < 12,
        "b={}",
        pixels[i + 2]
    );
}

#[test]
fn jpeg_quality_changes_size_and_baseline_is_valid() {
    let mut fb = Framebuffer::new(64, 48).unwrap();
    for y in 0..48u32 {
        for x in 0..64u32 {
            fb.set_pixel(
                x,
                y,
                Color::rgb((x * 4) as u8, (y * 5) as u8, ((x ^ y) * 3) as u8),
            );
        }
    }
    let lo = encode_rgba_jpeg(64, 48, fb.as_rgba(), 20).unwrap();
    let hi = encode_rgba_jpeg(64, 48, fb.as_rgba(), 95).unwrap();
    assert!(
        lo.len() < hi.len(),
        "low quality {} should be smaller than high {}",
        lo.len(),
        hi.len()
    );
    assert_eq!(&lo[..2], &[0xFF, 0xD8]);
    assert_eq!(&hi[..2], &[0xFF, 0xD8]);
    // Non-empty even for tiny images.
    let tiny = encode_rgba_jpeg(1, 1, &[10, 20, 30, 255], 85).unwrap();
    assert_eq!(&tiny[..2], &[0xFF, 0xD8]);
}

#[test]
fn encode_helpers_and_errors() {
    let px = vec![255u8, 0, 0, 255, 0, 255, 0, 255];
    let png = encode_rgba_png(2, 1, &px).unwrap();
    assert_eq!(&png[..8], PNG_SIG);
    assert_eq!(decode_png(&png).unwrap().as_rgba(), &px[..]);
    let jpeg = encode_rgba_jpeg(2, 1, &px, 85).unwrap();
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);

    assert!(matches!(
        encode_rgba(2, 1, &px[..7], ImageFormat::Png, 85),
        Err(GraphicsError::DataLength {
            expected: 8,
            actual: 7
        })
    ));
    assert!(matches!(
        encode_rgba_png(0, 1, &[]),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        encode_rgba_jpeg(1, 1, &[1, 2, 3, 4], 0),
        Err(GraphicsError::InvalidJpegQuality(0))
    ));
    assert!(matches!(
        encode_rgba_jpeg(1, 1, &[1, 2, 3, 4], 101),
        Err(GraphicsError::InvalidJpegQuality(101))
    ));
    // Wrong rgba length for the direct helpers.
    assert!(matches!(
        encode_rgba_jpeg(2, 1, &px[..4], 80),
        Err(GraphicsError::DataLength {
            expected: 8,
            actual: 4
        })
    ));
    assert!(matches!(
        encode_rgba_png(1, 1, &px),
        Err(GraphicsError::DataLength {
            expected: 4,
            actual: 8
        })
    ));
}

#[test]
fn screenshot_and_encoded_image_into_screenshot() {
    let mut fb = Framebuffer::new(16, 8).unwrap();
    fb.fill(Color::rgb(1, 2, 3));
    let shot = fb.to_screenshot(ImageFormat::Png, Some(8), 42).unwrap();
    assert_eq!((shot.width, shot.height), (8, 4));
    assert_eq!(shot.format, ImageFormat::Png);
    assert_eq!(shot.captured_at_ms, 42);
    assert_eq!(&shot.data[..8], PNG_SIG);
    // The screenshot contains the encoded PNG of the 8x4 thumbnail.
    let decoded = decode_png(&shot.data).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (8, 4));
    assert!(
        decoded
            .as_rgba()
            .chunks_exact(4)
            .all(|p| p == [1, 2, 3, 255])
    );

    let enc: EncodedImage = fb.encode(ImageFormat::Jpeg).unwrap();
    let shot2 = enc.into_screenshot(7);
    assert_eq!((shot2.width, shot2.height), (16, 8));
    assert_eq!(shot2.captured_at_ms, 7);
    assert_eq!(shot2.format, ImageFormat::Jpeg);

    // Requesting a larger max_dim never upscales.
    let native = fb.to_screenshot(ImageFormat::Png, Some(64), 0).unwrap();
    assert_eq!((native.width, native.height), (16, 8));

    // Invalid thumbnail size is rejected.
    assert!(matches!(
        fb.to_screenshot(ImageFormat::Png, Some(0), 0),
        Err(GraphicsError::InvalidMaxDim(0))
    ));
}
