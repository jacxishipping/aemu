//! Integration tests for `Color`, `Framebuffer`, damage tracking, resizing, cropping,
//! thumbnails, and blitting.

use aemu_graphics::{
    Color, DEFAULT_JPEG_QUALITY, DamageTracker, EncodedImage, Framebuffer, GraphicsError,
    ImageFormat, MAX_DIMENSION, Rect,
};

fn rgba_at(fb: &Framebuffer, x: u32, y: u32) -> [u8; 4] {
    let i = (y as usize * fb.width() as usize + x as usize) * 4;
    let s = fb.as_rgba();
    [s[i], s[i + 1], s[i + 2], s[i + 3]]
}

#[test]
fn constructors_validate_and_default_transparent() {
    let fb = Framebuffer::new(3, 2).unwrap();
    assert_eq!(fb.width(), 3);
    assert_eq!(fb.height(), 2);
    assert_eq!(fb.stride(), 12);
    assert_eq!(fb.pixel_count(), 6);
    assert_eq!(fb.as_rgba().len(), 24);
    assert!(fb.as_rgba().iter().all(|&b| b == 0));
    assert_eq!(fb.get_pixel(0, 0), Some(Color::TRANSPARENT));
    assert_eq!(fb.get_pixel(3, 0), None);
    assert_eq!(fb.get_pixel(0, 2), None);

    assert!(matches!(
        Framebuffer::new(0, 1),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        Framebuffer::new(1, 0),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        Framebuffer::new(MAX_DIMENSION + 1, 1),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        Framebuffer::from_rgba(2, 2, vec![0; 15]),
        Err(GraphicsError::DataLength {
            expected: 16,
            actual: 15
        })
    ));
    let fb = Framebuffer::from_rgba(1, 1, vec![1, 2, 3, 4]).unwrap();
    assert_eq!(fb.get_pixel(0, 0), Some(Color::rgba(1, 2, 3, 4)));
}

#[test]
fn solid_fill_writes_every_byte() {
    let mut fb = Framebuffer::new(17, 9).unwrap();
    let c = Color::rgba(0x12, 0x34, 0x56, 0x78);
    fb.fill(c);
    assert_eq!(fb.as_rgba().len(), 17 * 9 * 4);
    for px in fb.as_rgba().chunks_exact(4) {
        assert_eq!(px, &[0x12, 0x34, 0x56, 0x78]);
    }
    // Fill overwrites existing content and alpha verbatim (no blending).
    fb.fill(Color::rgb(255, 0, 0));
    for px in fb.as_rgba().chunks_exact(4) {
        assert_eq!(px, &[255, 0, 0, 255]);
    }
}

#[test]
fn set_get_pixel_and_bounds() {
    let mut fb = Framebuffer::new(4, 3).unwrap();
    assert!(fb.set_pixel(3, 2, Color::rgba(1, 2, 3, 4)));
    assert_eq!(fb.get_pixel(3, 2), Some(Color::rgba(1, 2, 3, 4)));
    let before = fb.as_rgba().to_vec();
    assert!(!fb.set_pixel(4, 2, Color::RED));
    assert!(!fb.set_pixel(3, 3, Color::RED));
    assert_eq!(fb.as_rgba(), &before[..]);
}

#[test]
fn fill_rect_is_pixel_exact_with_clipping() {
    let mut fb = Framebuffer::new(10, 10).unwrap();
    fb.fill(Color::BLACK);
    let red = Color::rgb(255, 0, 0);
    // Rect extends past right and bottom edges; clipped to [3,10) x [4,10).
    fb.fill_rect(3, 4, 100, 100, red);
    for y in 0..10u32 {
        for x in 0..10u32 {
            let inside = (3..10).contains(&x) && (4..10).contains(&y);
            let expected = if inside { red } else { Color::BLACK };
            assert_eq!(fb.get_pixel(x, y), Some(expected), "pixel ({x},{y})");
        }
    }

    // Rect crossing the left/top edges; clipped to [0,2) x [0,2).
    let mut fb = Framebuffer::new(6, 6).unwrap();
    fb.fill(Color::BLACK);
    fb.fill_rect(-3, -4, 5, 6, Color::BLUE);
    for y in 0..6u32 {
        for x in 0..6u32 {
            let inside = x < 2 && y < 2;
            assert_eq!(
                fb.get_pixel(x, y),
                Some(if inside { Color::BLUE } else { Color::BLACK })
            );
        }
    }

    // Empty / fully outside rects are no-ops.
    let mut fb = Framebuffer::new(4, 4).unwrap();
    fb.fill(Color::BLACK);
    fb.fill_rect(1, 1, 0, 2, Color::RED);
    fb.fill_rect(1, 1, 2, 0, Color::RED);
    fb.fill_rect(1, 1, -2, -2, Color::RED);
    fb.fill_rect(4, 4, 3, 3, Color::RED);
    fb.fill_rect(-5, -5, 3, 3, Color::RED);
    for px in fb.as_rgba().chunks_exact(4) {
        assert_eq!(px, &[0, 0, 0, 255]);
    }
}

#[test]
fn fill_rect_alpha_blend_math() {
    // 50% red over opaque white using blend_to_opaque: (255, 127, 127).
    let mut fb = Framebuffer::new(2, 1).unwrap();
    fb.fill(Color::WHITE);
    fb.fill_rect(0, 0, 1, 1, Color::rgba(255, 0, 0, 128));
    assert_eq!(fb.get_pixel(0, 0), Some(Color::rgb(255, 127, 127)));
    // Half-width: (dst*(255-a) + src*a + 127)/255; a=64, src red, dst white:
    // r=255, g=(0 + 255*191 + 127)/255 = 191, b=191.
    fb.fill(Color::WHITE);
    fb.fill_rect(0, 0, 2, 1, Color::rgba(255, 0, 0, 64));
    assert_eq!(fb.get_pixel(0, 0), Some(Color::rgb(255, 191, 191)));
    assert_eq!(fb.get_pixel(1, 0), Some(Color::rgb(255, 191, 191)));
    // 25% black over white: (255*191+127)/255 = 191.
    fb.fill(Color::WHITE);
    fb.fill_rect(0, 0, 1, 1, Color::rgba(0, 0, 0, 64));
    assert_eq!(fb.get_pixel(0, 0), Some(Color::rgb(191, 191, 191)));
    // Fully transparent leaves pixels untouched; opaque replaces them.
    fb.fill(Color::WHITE);
    fb.fill_rect(0, 0, 2, 1, Color::rgba(1, 2, 3, 0));
    fb.fill_rect(0, 0, 1, 1, Color::RED);
    assert_eq!(fb.get_pixel(0, 0), Some(Color::RED));
    assert_eq!(fb.get_pixel(1, 0), Some(Color::WHITE));
}

#[test]
fn blit_copies_and_clips_exactly() {
    let src = Framebuffer::from_rgba(
        2,
        2,
        vec![
            1, 2, 3, 4, 5, 6, 7, 8, //
            9, 10, 11, 12, 13, 14, 15, 16,
        ],
    )
    .unwrap();
    let mut dst = Framebuffer::new(4, 3).unwrap();
    dst.fill(Color::BLACK);
    // Overlap region: src (2,2) at (2,2) covers dst column 2..3 and row 2.
    dst.blit(&src, 2, 2);
    assert_eq!(dst.get_pixel(0, 0), Some(Color::BLACK));
    assert_eq!(dst.get_pixel(2, 2), Some(Color::rgba(1, 2, 3, 4)));
    // Source is unmodified.
    assert_eq!(src.get_pixel(0, 0), Some(Color::rgba(1, 2, 3, 4)));

    // Negative offsets.
    let mut dst = Framebuffer::new(3, 3).unwrap();
    dst.fill(Color::BLACK);
    dst.blit(&src, -1, -1);
    assert_eq!(dst.get_pixel(0, 0), Some(Color::rgba(13, 14, 15, 16)));
    assert_eq!(dst.get_pixel(1, 0), Some(Color::BLACK));
    assert_eq!(dst.get_pixel(0, 1), Some(Color::BLACK));

    // Completely outside: no change.
    let mut dst = Framebuffer::new(3, 3).unwrap();
    dst.fill(Color::BLACK);
    dst.blit(&src, 10, 10);
    dst.blit(&src, -5, 0);
    for px in dst.as_rgba().chunks_exact(4) {
        assert_eq!(px, &[0, 0, 0, 255]);
    }
}

#[test]
fn blit_blended_uses_alpha_over() {
    // src: left pixel 50% red, right pixel opaque blue.
    let src = Framebuffer::from_rgba(2, 1, vec![255, 0, 0, 128, 0, 0, 255, 255]).unwrap();
    let mut dst = Framebuffer::new(2, 1).unwrap();
    dst.fill(Color::WHITE);
    dst.blit_blended(&src, 0, 0);
    assert_eq!(dst.get_pixel(0, 0), Some(Color::rgb(255, 127, 127)));
    assert_eq!(dst.get_pixel(1, 0), Some(Color::BLUE));

    // Transparent source pixels leave the destination untouched.
    let clear = Framebuffer::from_rgba(1, 1, vec![10, 20, 30, 0]).unwrap();
    dst.blit_blended(&clear, 0, 0);
    assert_eq!(dst.get_pixel(0, 0), Some(Color::rgb(255, 127, 127)));
}

#[test]
fn crop_extracts_and_clips() {
    let mut fb = Framebuffer::new(4, 4).unwrap();
    for y in 0..4u32 {
        for x in 0..4u32 {
            fb.set_pixel(x, y, Color::rgba(x as u8, y as u8, 0, 255));
        }
    }
    let c = fb.crop(1, 1, 2, 2).unwrap();
    assert_eq!((c.width(), c.height()), (2, 2));
    assert_eq!(c.get_pixel(0, 0), Some(Color::rgb(1, 1, 0)));
    assert_eq!(c.get_pixel(1, 1), Some(Color::rgb(2, 2, 0)));

    // Crop that extends past the right/bottom edge is clipped.
    let c = fb.crop(3, 3, 10, 10).unwrap();
    assert_eq!((c.width(), c.height()), (1, 1));
    assert_eq!(c.get_pixel(0, 0), Some(Color::rgb(3, 3, 0)));

    // Empty or fully outside crops are errors.
    assert!(matches!(
        fb.crop(4, 0, 1, 1),
        Err(GraphicsError::InvalidRegion { .. })
    ));
    assert!(matches!(
        fb.crop(-2, 0, 2, 1),
        Err(GraphicsError::InvalidRegion { .. })
    ));
    assert!(matches!(
        fb.crop(0, 0, 0, 1),
        Err(GraphicsError::InvalidRegion { .. })
    ));
}

#[test]
fn bilinear_resize_downscale_math() {
    // 2x1 red/blue row resized to 1x1 samples midway between the two texel centres.
    let mut src = Framebuffer::new(2, 1).unwrap();
    src.set_pixel(0, 0, Color::rgb(255, 0, 0));
    src.set_pixel(1, 0, Color::rgb(0, 0, 255));
    let out = src.resize(1, 1).unwrap();
    assert_eq!(out.get_pixel(0, 0), Some(Color::rgb(128, 0, 128)));

    // 2x2 -> 4x4 upscale preserves corners and interpolates edges.
    let mut src = Framebuffer::new(2, 2).unwrap();
    src.set_pixel(0, 0, Color::rgb(0, 0, 0));
    src.set_pixel(1, 0, Color::rgb(255, 0, 0));
    src.set_pixel(0, 1, Color::rgb(0, 255, 0));
    src.set_pixel(1, 1, Color::rgb(255, 255, 255));
    let out = src.resize(4, 4).unwrap();
    assert_eq!((out.width(), out.height()), (4, 4));
    // Clamp at borders: corner pixels equal the source corners (bilinear clamps).
    assert_eq!(out.get_pixel(0, 0), Some(Color::rgb(0, 0, 0)));
    assert_eq!(out.get_pixel(3, 0), Some(Color::rgb(255, 0, 0)));
    assert_eq!(out.get_pixel(0, 3), Some(Color::rgb(0, 255, 0)));
    assert_eq!(out.get_pixel(3, 3), Some(Color::rgb(255, 255, 255)));
    // Center 4 output pixels sit at 0.25/0.75 in source coordinates: 25% along each axis.
    // Pixel (1,1): sx = (1.5*0.5 - 0.5) = 0.25, sy = 0.25.
    // r = 0*0.75 + 255*0.25 = 64; g = 0*0.75 + 255*0.25*... (green is at y=1, x=0):
    // value(0,0)=0, value(1,0)=r, value(0,1)=g, value(1,1)=255.
    // top = 64 (r), bottom = (g=64, r=191) -> r = 64*0.75 + 191*0.25 = 96, g = 0*0.75 + 64*0.25=16
    // Wait: bottom row (y=1) at x fx=0.25 gives r = 255*0.25 = 64, g = 255, b = 255*0.25 = 64.
    // Let's compute directly in f32.
    let fx = 0.25f32;
    let fy = 0.25f32;
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    // Channel r: v(0,0)=0, v(1,0)=255, v(0,1)=0, v(1,1)=255 -> r depends only on x: 255*0.25 = 63.75 -> 64
    let r = (lerp(lerp(0.0, 255.0, fx), lerp(0.0, 255.0, fx), fy) + 0.5) as u8;
    // Channel g: v(0,0)=0, v(1,0)=0, v(0,1)=255, v(1,1)=255 -> depends only on y: 255*0.25 = 64
    let g = (lerp(lerp(0.0, 0.0, fx), lerp(255.0, 255.0, fx), fy) + 0.5) as u8;
    // Channel b: v(0,0)=0, v(1,0)=0, v(0,1)=0, v(1,1)=255 -> 255*0.25*0.25 = 15.9 -> 16
    let b = (lerp(lerp(0.0, 0.0, fx), lerp(0.0, 255.0, fx), fy) + 0.5) as u8;
    // Note: the implementation rounds at each intermediate step (top/bottom), so allow
    // a tolerance of 1 for intermediate rounding.
    let got = out.get_pixel(1, 1).unwrap();
    assert!((got.r as i32 - r as i32).abs() <= 1, "r {got:?} vs {r}");
    assert!((got.g as i32 - g as i32).abs() <= 1, "g {got:?} vs {g}");
    assert!((got.b as i32 - b as i32).abs() <= 1, "b {got:?} vs {b}");
    assert_eq!(got.a, 255);

    // Pixel (2,2): sx = 0.75, sy = 0.75.
    let fx = 0.75f32;
    let fy = 0.75f32;
    let r = (lerp(lerp(0.0, 255.0, fx), lerp(0.0, 255.0, fx), fy) + 0.5) as u8;
    let g = (lerp(lerp(0.0, 0.0, fx), lerp(255.0, 255.0, fx), fy) + 0.5) as u8;
    let b = (lerp(lerp(0.0, 0.0, fx), lerp(0.0, 255.0, fx), fy) + 0.5) as u8;
    let got = out.get_pixel(2, 2).unwrap();
    assert!((got.r as i32 - r as i32).abs() <= 1);
    assert!((got.g as i32 - g as i32).abs() <= 1);
    assert!((got.b as i32 - b as i32).abs() <= 1);
}

#[test]
fn bilinear_resize_identity_and_errors() {
    let mut fb = Framebuffer::new(5, 3).unwrap();
    for y in 0..3u32 {
        for x in 0..5u32 {
            fb.set_pixel(x, y, Color::rgba(x as u8 * 10, y as u8 * 20, 7, 255));
        }
    }
    let same = fb.resize(5, 3).unwrap();
    assert_eq!(same.as_rgba(), fb.as_rgba());
    assert!(matches!(
        fb.resize(0, 3),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        fb.resize(5, MAX_DIMENSION + 1),
        Err(GraphicsError::InvalidDimensions { .. })
    ));

    // Downscale 4x4 -> 2x2 samples the centers of the four quadrants.
    let mut q = Framebuffer::new(4, 4).unwrap();
    q.fill_rect(0, 0, 2, 2, Color::RED);
    q.fill_rect(2, 0, 2, 2, Color::GREEN);
    q.fill_rect(0, 2, 2, 2, Color::BLUE);
    q.fill_rect(2, 2, 2, 2, Color::WHITE);
    let half = q.resize(2, 2).unwrap();
    assert_eq!(half.get_pixel(0, 0), Some(Color::RED));
    assert_eq!(half.get_pixel(1, 0), Some(Color::GREEN));
    assert_eq!(half.get_pixel(0, 1), Some(Color::BLUE));
    assert_eq!(half.get_pixel(1, 1), Some(Color::WHITE));
}

#[test]
fn thumbnail_is_pre_scaled_cached_and_invalidated() {
    let mut fb = Framebuffer::new(64, 32).unwrap();
    fb.fill(Color::rgb(10, 20, 30));
    assert_eq!(fb.thumbnail_size(16).unwrap(), (16, 8));
    assert_eq!(fb.thumbnail_size(64).unwrap(), (64, 32));
    assert_eq!(fb.thumbnail_size(100).unwrap(), (64, 32));
    assert!(matches!(
        fb.thumbnail_size(0),
        Err(GraphicsError::InvalidMaxDim(0))
    ));

    assert!(fb.thumbnail().is_none());
    let th = fb.thumbnail_now(16).unwrap().clone();
    assert_eq!((th.width(), th.height()), (16, 8));
    assert_eq!(th.as_rgba().len(), 16 * 8 * 4);
    assert_eq!(th.as_rgba(), fb.thumbnail().unwrap().as_rgba());
    // 64x32 -> 16x8 is an exact 4x downscale of a solid fill.
    assert!(th.as_rgba().chunks_exact(4).all(|p| p == [10, 20, 30, 255]));

    // Re-requesting the same max_dim returns the same cached thumbnail.
    let _ = fb.thumbnail_now(16).unwrap();
    assert!(fb.thumbnail().is_some());

    // Mutations invalidate the cache.
    fb.set_pixel(0, 0, Color::RED);
    assert!(fb.thumbnail().is_none());
    let th = fb.thumbnail_now(16).unwrap().clone();
    assert_eq!(th.as_rgba().len(), 16 * 8 * 4);
    fb.fill_rect(0, 0, 1, 1, Color::BLUE);
    assert!(fb.thumbnail().is_none());
    let th = fb.thumbnail_now(8).unwrap().clone();
    assert_eq!((th.width(), th.height()), (8, 4));
    fb.invalidate_thumbnail();
    assert!(fb.thumbnail().is_none());

    // Thumbnail can be encoded and converted back into a framebuffer.
    let enc = th.encode(ImageFormat::Png).unwrap();
    assert_eq!((enc.width, enc.height), (8, 4));
    let back = th.to_framebuffer().unwrap();
    assert_eq!(back.as_rgba(), th.as_rgba());
}

#[test]
fn damage_tracking_records_clipped_rects_and_merges() {
    let mut fb = Framebuffer::new(20, 10).unwrap();
    assert!(fb.take_damage().is_empty());

    fb.fill_rect(2, 2, 3, 3, Color::RED);
    let d = fb.take_damage();
    assert_eq!(
        d,
        vec![Rect {
            left: 2,
            top: 2,
            right: 5,
            bottom: 5
        }]
    );
    assert!(fb.take_damage().is_empty());

    // Clipped rects are stored already clipped.
    fb.fill_rect(-2, -2, 5, 4, Color::RED);
    assert_eq!(
        fb.take_damage(),
        vec![Rect {
            left: 0,
            top: 0,
            right: 3,
            bottom: 2
        }]
    );

    // Overlapping and touching rects merge into one.
    fb.fill_rect(1, 1, 2, 2, Color::RED);
    fb.fill_rect(3, 1, 2, 2, Color::RED); // touches at x=3
    fb.fill_rect(10, 5, 3, 3, Color::RED); // disjoint
    let d = fb.take_damage();
    assert_eq!(d.len(), 2);
    assert!(d.contains(&Rect {
        left: 1,
        top: 1,
        right: 5,
        bottom: 3
    }));
    assert!(d.contains(&Rect {
        left: 10,
        top: 5,
        right: 13,
        bottom: 8
    }));

    // A rect touching both after union chains: (1..5,1..3) + (4..6,2..4) merges.
    fb.fill_rect(1, 1, 4, 2, Color::RED);
    fb.fill_rect(4, 2, 2, 2, Color::RED);
    let d = fb.take_damage();
    assert_eq!(
        d,
        vec![Rect {
            left: 1,
            top: 1,
            right: 6,
            bottom: 4
        }]
    );

    // set_pixel marks a 1x1 rect; blit marks the clipped destination rect.
    fb.set_pixel(7, 8, Color::RED);
    assert_eq!(
        fb.take_damage(),
        vec![Rect {
            left: 7,
            top: 8,
            right: 8,
            bottom: 9
        }]
    );

    // Full fill collapses to a single full-size rect regardless of prior partials.
    fb.fill_rect(1, 1, 2, 2, Color::RED);
    fb.fill(Color::BLACK);
    assert_eq!(
        fb.take_damage(),
        vec![Rect {
            left: 0,
            top: 0,
            right: 20,
            bottom: 10
        }]
    );
    assert!(fb.take_damage().is_empty());

    // Whole-surface rect from fill_rect also collapses to full.
    fb.fill_rect(0, 0, 20, 10, Color::BLUE);
    assert!(fb.damage().is_full());
    assert_eq!(
        fb.take_damage(),
        vec![Rect {
            left: 0,
            top: 0,
            right: 20,
            bottom: 10
        }]
    );
    assert!(!fb.damage().is_full());

    // Damaged rect growth that becomes full collapses too.
    fb.fill_rect(0, 0, 15, 10, Color::BLUE);
    fb.fill_rect(10, 0, 10, 10, Color::BLUE);
    assert_eq!(
        fb.take_damage(),
        vec![Rect {
            left: 0,
            top: 0,
            right: 20,
            bottom: 10
        }]
    );
}

#[test]
fn damage_tracker_threshold_collapses_to_bounding_box() {
    let mut tracker = DamageTracker::new();
    let (bw, bh) = (200, 200);
    // Spread disjoint 2x2 rects across the surface.
    for i in 0..aemu_graphics::DAMAGE_MERGE_THRESHOLD {
        tracker.mark(i as i32 * 5, i as i32 * 5, 2, 2, bw, bh);
    }
    assert_eq!(tracker.rects().len(), aemu_graphics::DAMAGE_MERGE_THRESHOLD);
    tracker.mark(150, 150, 2, 2, bw, bh);
    let rects = tracker.rects();
    assert_eq!(rects.len(), 1);
    let r = rects[0];
    assert_eq!(r.left, 0);
    assert_eq!(r.top, 0);
    assert_eq!(r.right, 152);
    assert_eq!(r.bottom, 152);
    let taken = tracker.take((bw as u32, bh as u32));
    assert_eq!(taken.len(), 1);
    assert!(tracker.is_empty());
    // Out-of-bounds marks are ignored.
    tracker.mark(-10, -10, 5, 5, bw, bh);
    assert!(tracker.is_empty());
    // Full mark.
    tracker.mark_all();
    assert!(tracker.is_full());
    assert_eq!(
        tracker.take((bw as u32, bh as u32)),
        vec![Rect {
            left: 0,
            top: 0,
            right: 200,
            bottom: 200
        }]
    );
    assert!(!tracker.is_full());
    tracker.mark(1, 1, 1, 1, bw, bh);
    tracker.clear();
    assert!(tracker.is_empty());
}

#[test]
fn encode_returns_bytes_and_dimensions() {
    let mut fb = Framebuffer::new(12, 8).unwrap();
    fb.fill(Color::rgb(200, 100, 50));
    let png: EncodedImage = fb.encode(ImageFormat::Png).unwrap();
    assert_eq!((png.width, png.height), (12, 8));
    assert_eq!(png.format, ImageFormat::Png);
    assert!(!png.data.is_empty());

    let jpeg: EncodedImage = fb.encode(ImageFormat::Jpeg).unwrap();
    assert_eq!((jpeg.width, jpeg.height), (12, 8));
    assert_eq!(jpeg.format, ImageFormat::Jpeg);
    assert_eq!(&jpeg.data[..2], &[0xFF, 0xD8]);

    // to_screenshot with and without max_dim.
    let shot = fb.to_screenshot(ImageFormat::Jpeg, Some(6), 123).unwrap();
    assert_eq!((shot.width, shot.height), (6, 4));
    assert_eq!(shot.format, ImageFormat::Jpeg);
    assert_eq!(shot.captured_at_ms, 123);
    assert_eq!(shot.format.mime_type(), "image/jpeg");
    assert_eq!(&shot.data[..2], &[0xFF, 0xD8]);
    let shot = fb.to_screenshot(ImageFormat::Png, None, 9).unwrap();
    assert_eq!((shot.width, shot.height), (12, 8));
    // DEFAULT_JPEG_QUALITY is in the valid range.
    assert!((1..=100).contains(&DEFAULT_JPEG_QUALITY));
    let _ = rgba_at(&fb, 0, 0);
}
