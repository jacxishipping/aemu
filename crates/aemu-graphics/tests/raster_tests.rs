//! Integration tests for the software rasterizer: fills, lines, triangles,
//! texture/perspective interpolation, clipping, blending, depth, and damage.

use aemu_core::Rect;
use aemu_graphics::raster::{PARALLEL_PIXEL_THRESHOLD, SoftwareRasterizer, Vertex, ndc_to_screen};
use aemu_graphics::texture::{FilterMode, Texture, WrapMode};
use aemu_graphics::{Color, Framebuffer, GraphicsError};

const BG: Color = Color::rgb(10, 20, 30);

fn fb(width: u32, height: u32) -> SoftwareRasterizer {
    let mut r = SoftwareRasterizer::new(width, height).unwrap();
    r.clear(BG);
    r
}

fn full_quad(r: &mut SoftwareRasterizer, color: Color) {
    let (w, h) = (r.width() as f32, r.height() as f32);
    let v0 = Vertex::new(0.0, 0.0).with_color(color);
    let v1 = Vertex::new(w, 0.0).with_color(color);
    let v2 = Vertex::new(w, h).with_color(color);
    let v3 = Vertex::new(0.0, h).with_color(color);
    r.draw_triangle(v0, v1, v2, None);
    r.draw_triangle(v0, v2, v3, None);
}

fn px(fb: &Framebuffer, x: u32, y: u32) -> Color {
    fb.get_pixel(x, y).unwrap()
}

#[test]
fn new_validates_dimensions_and_initial_state() {
    assert!(matches!(
        SoftwareRasterizer::new(0, 10),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    let r = SoftwareRasterizer::new(6, 4).unwrap();
    assert_eq!((r.width(), r.height()), (6, 4));
    // New framebuffers are transparent black; depth buffer clears to 1.0.
    assert!(
        r.framebuffer()
            .as_rgba()
            .chunks_exact(4)
            .all(|p| p == [0, 0, 0, 0])
    );
    assert_eq!(r.depth_at(0, 0), Some(1.0));
    assert_eq!(r.depth_at(6, 0), None);
    assert!(!r.depth_test());
    assert_eq!(
        r.viewport(),
        Rect {
            left: 0,
            top: 0,
            right: 6,
            bottom: 4
        }
    );
    assert_eq!(r.scissor(), None);
    assert_eq!(
        r.clip_rect(),
        Some(Rect {
            left: 0,
            top: 0,
            right: 6,
            bottom: 4
        })
    );
}

#[test]
fn clear_fills_color_depth_and_marks_full_damage() {
    let mut r = SoftwareRasterizer::new(5, 3).unwrap();
    r.clear(Color::rgb(1, 2, 3));
    assert!(
        r.framebuffer()
            .as_rgba()
            .chunks_exact(4)
            .all(|p| p == [1, 2, 3, 255])
    );
    assert_eq!(r.depth_at(4, 2), Some(1.0));
    let dmg = r.framebuffer_mut().take_damage();
    assert_eq!(
        dmg,
        vec![Rect {
            left: 0,
            top: 0,
            right: 5,
            bottom: 3
        }]
    );
    assert!(r.framebuffer_mut().take_damage().is_empty());

    // clear_with_depth writes a custom depth clear value.
    r.clear_with_depth(Color::BLACK, 0.5);
    assert_eq!(r.depth_at(0, 0), Some(0.5));
    assert_eq!(px(r.framebuffer(), 2, 1), Color::BLACK);
    r.clear_depth(0.25);
    assert_eq!(r.depth_at(2, 2), Some(0.25));
}

#[test]
fn fill_rect_respects_bounds_and_alpha_blends() {
    let mut r = fb(10, 10);
    r.fill_rect(2, 3, 4, 2, Color::RED);
    for y in 0..10 {
        for x in 0..10 {
            let inside = (2..6).contains(&x) && (3..5).contains(&y);
            assert_eq!(
                px(r.framebuffer(), x, y),
                if inside { Color::RED } else { BG },
                "({x},{y})"
            );
        }
    }
    // Clipped at the framebuffer edge.
    r.fill_rect(-2, -2, 4, 4, Color::GREEN);
    assert_eq!(px(r.framebuffer(), 0, 0), Color::GREEN);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::GREEN);
    assert_eq!(px(r.framebuffer(), 2, 2), BG);

    // 50% white over the green pixel alpha-blends onto the opaque destination.
    r.fill_rect(0, 0, 1, 1, Color::rgba(255, 255, 255, 128));
    assert_eq!(px(r.framebuffer(), 0, 0), Color::rgb(128, 255, 128));
    // Fully transparent fill is a no-op; zero-size or off-screen rects do nothing.
    r.fill_rect(0, 0, 1, 1, Color::TRANSPARENT);
    assert_eq!(px(r.framebuffer(), 0, 0), Color::rgb(128, 255, 128));
    r.fill_rect(20, 20, 5, 5, Color::WHITE);
    r.fill_rect(1, 1, 0, 5, Color::WHITE);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::GREEN);

    // Damage covers the red rectangle.
    let mut dmg = r.framebuffer_mut().take_damage();
    dmg.sort_by_key(|d| (d.top, d.left));
    assert!(!dmg.is_empty());
    assert!(
        dmg.iter()
            .any(|d| d.left <= 2 && d.top <= 3 && d.right >= 6 && d.bottom >= 5)
    );
}

#[test]
fn viewport_and_scissor_intersect_clip_rect() {
    let mut r = fb(10, 10);
    r.set_viewport(2, 2, 4, 4);
    assert_eq!(
        r.clip_rect(),
        Some(Rect {
            left: 2,
            top: 2,
            right: 6,
            bottom: 6
        })
    );
    r.fill_rect(0, 0, 10, 10, Color::RED);
    for y in 0..10 {
        for x in 0..10 {
            let inside = (2..6).contains(&x) && (2..6).contains(&y);
            assert_eq!(
                px(r.framebuffer(), x, y),
                if inside { Color::RED } else { BG },
                "({x},{y})"
            );
        }
    }

    r.set_scissor(3, 3, 2, 2);
    assert_eq!(
        r.clip_rect(),
        Some(Rect {
            left: 3,
            top: 3,
            right: 5,
            bottom: 5
        })
    );
    r.clear(BG);
    r.fill_rect(0, 0, 10, 10, Color::GREEN);
    for y in 0..10 {
        for x in 0..10 {
            let inside = (3..5).contains(&x) && (3..5).contains(&y);
            assert_eq!(
                px(r.framebuffer(), x, y),
                if inside { Color::GREEN } else { BG },
                "({x},{y})"
            );
        }
    }

    // Scissor entirely outside the viewport yields no clip rect.
    r.set_scissor(20, 20, 4, 4);
    assert_eq!(r.clip_rect(), None);
    let before = px(r.framebuffer(), 4, 4);
    r.fill_rect(0, 0, 10, 10, Color::WHITE);
    assert_eq!(px(r.framebuffer(), 4, 4), before);

    r.clear_scissor();
    r.reset_viewport();
    assert_eq!(r.scissor(), None);
    assert_eq!(
        r.clip_rect(),
        Some(Rect {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10
        })
    );
}

#[test]
fn fill_rect_f32_uses_pixel_center_rule() {
    let mut r = fb(10, 10);
    r.fill_rect_f32(1.0, 1.0, 4.0, 3.0, Color::RED);
    for y in 0..10 {
        for x in 0..10 {
            let inside = (1..4).contains(&x) && (1..3).contains(&y);
            assert_eq!(
                px(r.framebuffer(), x, y),
                if inside { Color::RED } else { BG },
                "({x},{y})"
            );
        }
    }

    // Corners may be given reversed.
    r.clear(BG);
    r.fill_rect_f32(4.0, 3.0, 1.0, 1.0, Color::RED);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::RED);
    assert_eq!(px(r.framebuffer(), 4, 3), BG);

    // Fractional edges: x in [2.0, 2.6) covers only pixel 2 (center 2.5).
    r.clear(BG);
    r.fill_rect_f32(2.0, 2.0, 2.6, 2.6, Color::BLUE);
    assert_eq!(px(r.framebuffer(), 2, 2), Color::BLUE);
    assert_eq!(px(r.framebuffer(), 3, 2), BG);
    assert_eq!(px(r.framebuffer(), 2, 3), BG);

    // NaN / infinite coordinates are ignored.
    r.clear(BG);
    r.fill_rect_f32(f32::NAN, 0.0, 5.0, 5.0, Color::WHITE);
    r.fill_rect_f32(0.0, 0.0, f32::INFINITY, 5.0, Color::WHITE);
    assert!(
        r.framebuffer()
            .as_rgba()
            .chunks_exact(4)
            .all(|p| p == BG.to_bytes())
    );
}

#[test]
fn line_draws_clips_and_blends() {
    let mut r = fb(8, 8);
    r.line(0, 0, 7, 0, Color::WHITE);
    for x in 0..8 {
        assert_eq!(px(r.framebuffer(), x, 0), Color::WHITE, "x={x}");
    }
    assert_eq!(px(r.framebuffer(), 0, 1), BG);

    // Diagonal covers the corner pixels.
    r.clear(BG);
    r.line(0, 0, 7, 7, Color::RED);
    for i in 0..8 {
        assert_eq!(px(r.framebuffer(), i, i), Color::RED, "i={i}");
    }
    assert_eq!(px(r.framebuffer(), 1, 0), BG);

    // Lines are clipped to the clip rectangle and never leak outside it.
    r.clear(BG);
    r.set_viewport(1, 1, 3, 3);
    r.line(0, 2, 7, 2, Color::GREEN);
    for x in 0..8 {
        let inside = (1..4).contains(&x);
        assert_eq!(
            px(r.framebuffer(), x, 2),
            if inside { Color::GREEN } else { BG },
            "x={x}"
        );
    }
    // A line completely outside the viewport draws nothing.
    r.line(0, 6, 7, 6, Color::WHITE);
    assert_eq!(px(r.framebuffer(), 4, 6), BG);

    // Alpha blending applies to lines.
    r.reset_viewport();
    r.clear(BG);
    r.line(0, 0, 3, 0, Color::rgba(255, 255, 255, 128));
    assert_eq!(px(r.framebuffer(), 2, 0), Color::rgb(133, 138, 143));
}

#[test]
fn triangle_coverage_and_top_left_rule() {
    // A single right triangle with vertices (0,0), (4,0), (0,4): pixel centers
    // satisfying x + y < 4 → 6 covered pixels.
    let mut r = fb(4, 4);
    r.draw_triangle(
        Vertex::new(0.0, 0.0),
        Vertex::new(4.0, 0.0),
        Vertex::new(0.0, 4.0),
        None,
    );
    let mut covered = 0;
    for y in 0..4 {
        for x in 0..4 {
            if px(r.framebuffer(), x, y) == Color::WHITE {
                assert!((x + y) <= 2, "unexpected pixel ({x},{y})");
                covered += 1;
            }
        }
    }
    assert_eq!(covered, 6);
    assert_eq!(r.stats().triangles, 1);
    assert_eq!(r.stats().pixels, 6);

    // Two triangles covering the same square share the diagonal: every pixel is drawn
    // exactly once (no gaps, no double coverage).
    let mut r = fb(4, 4);
    let a = Vertex::new(0.0, 0.0).with_color(Color::RED);
    let b = Vertex::new(4.0, 0.0).with_color(Color::RED);
    let c = Vertex::new(4.0, 4.0).with_color(Color::RED);
    let d = Vertex::new(0.0, 4.0).with_color(Color::RED);
    r.draw_triangle(a, b, c, None);
    r.draw_triangle(a, c, d, None);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(px(r.framebuffer(), x, y), Color::RED, "({x},{y})");
        }
    }
    assert_eq!(
        r.stats().pixels,
        16,
        "shared diagonal pixels must be covered once"
    );
    assert_eq!(r.stats().triangles, 2);

    // Winding order does not matter (clockwise is accepted).
    let mut r = fb(4, 4);
    let a = Vertex::new(0.0, 0.0).with_color(Color::RED);
    let b = Vertex::new(4.0, 0.0).with_color(Color::RED);
    let c = Vertex::new(4.0, 4.0).with_color(Color::RED);
    let d = Vertex::new(0.0, 4.0).with_color(Color::RED);
    r.draw_triangle(a, c, b, None);
    r.draw_triangle(a, d, c, None);
    assert_eq!(r.stats().pixels, 16);
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(px(r.framebuffer(), x, y), Color::RED, "({x},{y})");
        }
    }
}

#[test]
fn degenerate_and_non_finite_triangles_are_ignored() {
    let mut r = fb(4, 4);
    let before = r.framebuffer().as_rgba().to_vec();
    // Zero area (collinear).
    r.draw_triangle(
        Vertex::new(0.0, 0.0),
        Vertex::new(2.0, 2.0),
        Vertex::new(4.0, 4.0),
        None,
    );
    // Identical vertices.
    r.draw_triangle(
        Vertex::new(1.0, 1.0),
        Vertex::new(1.0, 1.0),
        Vertex::new(1.0, 1.0),
        None,
    );
    // Non-finite.
    r.draw_triangle(
        Vertex::new(f32::NAN, 0.0),
        Vertex::new(4.0, 0.0),
        Vertex::new(0.0, 4.0),
        None,
    );
    // Entirely off-screen.
    r.draw_triangle(
        Vertex::new(10.0, 10.0),
        Vertex::new(14.0, 10.0),
        Vertex::new(10.0, 14.0),
        None,
    );
    assert_eq!(r.framebuffer().as_rgba(), before.as_slice());
    assert_eq!(r.stats().triangles, 0);
    assert_eq!(r.stats().pixels, 0);
}

#[test]
fn depth_test_keeps_nearest_fragment() {
    let mut r = fb(4, 4);
    r.set_depth_test(true);
    assert!(r.depth_test());

    let quad_z = |r: &mut SoftwareRasterizer, z: f32, color: Color| {
        let (w, h) = (r.width() as f32, r.height() as f32);
        let v0 = Vertex::new(0.0, 0.0).with_z(z).with_color(color);
        let v1 = Vertex::new(w, 0.0).with_z(z).with_color(color);
        let v2 = Vertex::new(w, h).with_z(z).with_color(color);
        let v3 = Vertex::new(0.0, h).with_z(z).with_color(color);
        r.draw_triangle(v0, v1, v2, None);
        r.draw_triangle(v0, v2, v3, None);
    };

    quad_z(&mut r, 0.25, Color::RED);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::RED);
    assert_eq!(r.depth_at(1, 1), Some(0.25));

    // Farther fragment fails the strict less-than test.
    quad_z(&mut r, 0.75, Color::BLUE);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::RED);
    assert_eq!(r.depth_at(1, 1), Some(0.25));

    // Equal depth also fails.
    quad_z(&mut r, 0.25, Color::GREEN);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::RED);

    // Nearer fragment wins and writes its depth.
    quad_z(&mut r, 0.1, Color::GREEN);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::GREEN);
    assert!((r.depth_at(1, 1).unwrap() - 0.1).abs() < 1e-5);

    // With depth testing disabled, later fragments always draw and depth is untouched.
    r.set_depth_test(false);
    let depth_before = r.depth_at(1, 1);
    quad_z(&mut r, 0.9, Color::BLUE);
    assert_eq!(px(r.framebuffer(), 1, 1), Color::BLUE);
    assert_eq!(r.depth_at(1, 1), depth_before);
    r.clear_depth(1.0);
    assert_eq!(r.depth_at(0, 0), Some(1.0));
}

#[test]
fn alpha_blending_and_translucent_skip() {
    let mut r = fb(4, 4);
    full_quad(&mut r, Color::rgba(255, 255, 255, 128));
    assert_eq!(px(r.framebuffer(), 0, 0), Color::rgb(133, 138, 143));
    assert_eq!(r.stats().pixels, 16);

    // Fully transparent fragments are skipped entirely (pixel not written/blended).
    let before = r.stats().pixels;
    full_quad(&mut r, Color::TRANSPARENT);
    assert_eq!(px(r.framebuffer(), 0, 0), Color::rgb(133, 138, 143));
    assert_eq!(r.stats().pixels, before);

    // With blending disabled, a translucent color is written verbatim.
    r.set_blend(false);
    full_quad(&mut r, Color::rgba(255, 0, 0, 128));
    assert_eq!(px(r.framebuffer(), 2, 2), Color::rgba(255, 0, 0, 128));
    // Opaque colors are unaffected by the blend setting.
    r.set_blend(true);
    full_quad(&mut r, Color::GREEN);
    assert_eq!(px(r.framebuffer(), 2, 2), Color::GREEN);
}

#[test]
fn vertex_color_interpolates_linearly() {
    let mut r = fb(4, 4);
    // Top edge red (y=0), bottom edge blue (y=4); both vertices share the color.
    let tl = Vertex::new(0.0, 0.0).with_color(Color::RED);
    let tr = Vertex::new(4.0, 0.0).with_color(Color::RED);
    let br = Vertex::new(4.0, 4.0).with_color(Color::BLUE);
    let bl = Vertex::new(0.0, 4.0).with_color(Color::BLUE);
    r.draw_triangle(tl, tr, br, None);
    r.draw_triangle(tl, br, bl, None);

    for y in 0..4u32 {
        let t = (y as f32 + 0.5) / 4.0;
        let r_exp = (255.0 * (1.0 - t) + 0.5) as u8;
        let b_exp = (255.0 * t + 0.5) as u8;
        let expected = Color::rgb(r_exp, 0, b_exp);
        for x in 0..4 {
            let got = px(r.framebuffer(), x, y);
            assert!(
                (got.r as i32 - expected.r as i32).abs() <= 1
                    && got.g == 0
                    && (got.b as i32 - expected.b as i32).abs() <= 1,
                "({x},{y}): got {got:?}, expected ~{expected:?}"
            );
        }
    }
}

#[test]
fn perspective_correct_interpolation_differs_from_affine() {
    let mut affine = fb(4, 4);
    let mut persp = fb(4, 4);
    persp.set_perspective(true);
    for r in [&mut affine, &mut persp] {
        // Top edge red with w=1, bottom edge blue with w=4.
        let tl = Vertex::new(0.0, 0.0).with_w(1.0).with_color(Color::RED);
        let tr = Vertex::new(4.0, 0.0).with_w(1.0).with_color(Color::RED);
        let br = Vertex::new(4.0, 4.0).with_w(4.0).with_color(Color::BLUE);
        let bl = Vertex::new(0.0, 4.0).with_w(4.0).with_color(Color::BLUE);
        r.draw_triangle(tl, tr, br, None);
        r.draw_triangle(tl, br, bl, None);
    }
    // Affine at row 0 (center y=0.5): blue weight = 0.125 → 32.
    let a = px(affine.framebuffer(), 1, 0);
    assert!((a.b as i32 - 32).abs() <= 1, "affine b={}", a.b);

    // Perspective at row 0: weight_blue = (0.125/4) / (0.875 + 0.125/4).
    for y in 0..4u32 {
        let l_bot = (y as f32 + 0.5) / 4.0;
        let l_top = 1.0 - l_bot;
        let p = l_top * 1.0 + l_bot * 0.25;
        let w_bot = (l_bot * 0.25) / p;
        let b_exp = (255.0 * w_bot + 0.5) as i32;
        let r_exp = (255.0 * (1.0 - w_bot) + 0.5) as i32;
        for x in 0..4 {
            let got = px(persp.framebuffer(), x, y);
            assert!(
                (got.b as i32 - b_exp).abs() <= 1 && (got.r as i32 - r_exp).abs() <= 1,
                "({x},{y}): got {got:?}, expected r~{r_exp} b~{b_exp}"
            );
        }
    }
    // The correction is visible: row 0's blue channel is much smaller than affine's 32.
    let p = px(persp.framebuffer(), 1, 0);
    assert!(
        p.b < a.b,
        "perspective b={} should be < affine b={}",
        p.b,
        a.b
    );

    // Non-positive w skips the triangle in perspective mode.
    let mut r = fb(4, 4);
    r.set_perspective(true);
    let bad = Vertex::new(0.0, 0.0).with_w(0.0);
    r.draw_triangle(bad, Vertex::new(4.0, 0.0), Vertex::new(0.0, 4.0), None);
    assert_eq!(r.stats().triangles, 0);
}

#[test]
fn texture_sampling_and_vertex_color_modulation() {
    let tex = Texture::new(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255])
        .unwrap()
        .with_wrap(WrapMode::Clamp)
        .with_filter(FilterMode::Nearest);
    let mut r = fb(4, 4);
    let uv_quad = |r: &mut SoftwareRasterizer, color: Color, tex: &Texture| {
        let tl = Vertex::new(0.0, 0.0).with_uv(0.0, 0.0).with_color(color);
        let tr = Vertex::new(4.0, 0.0).with_uv(1.0, 0.0).with_color(color);
        let br = Vertex::new(4.0, 4.0).with_uv(1.0, 1.0).with_color(color);
        let bl = Vertex::new(0.0, 4.0).with_uv(0.0, 1.0).with_color(color);
        r.draw_triangle(tl, tr, br, Some(tex));
        r.draw_triangle(tl, br, bl, Some(tex));
    };
    // White vertex color → raw texel: left half red, right half blue.
    uv_quad(&mut r, Color::WHITE, &tex);
    for y in 0..4 {
        assert_eq!(px(r.framebuffer(), 0, y), Color::RED, "left row {y}");
        assert_eq!(px(r.framebuffer(), 3, y), Color::BLUE, "right row {y}");
    }

    // Red vertex color modulates: red texel stays red, blue texel becomes black.
    r.clear(BG);
    uv_quad(&mut r, Color::RED, &tex);
    assert_eq!(px(r.framebuffer(), 0, 0), Color::RED);
    assert_eq!(px(r.framebuffer(), 3, 0), Color::BLACK);
    assert_eq!(r.stats().triangles, 4);
}

#[test]
fn parallel_and_sequential_paths_match() {
    let (w, h) = (256u32, 256u32);
    assert!((w * h) as usize >= PARALLEL_PIXEL_THRESHOLD);

    // fill_rect uses the parallel row path when large enough.
    let mut par = SoftwareRasterizer::new(w, h).unwrap();
    let mut seq = SoftwareRasterizer::new(w, h).unwrap();
    seq.set_parallel(false);
    par.fill_rect(0, 0, w as i32, h as i32, Color::rgba(200, 100, 50, 180));
    seq.fill_rect(0, 0, w as i32, h as i32, Color::rgba(200, 100, 50, 180));
    assert_eq!(par.framebuffer().as_rgba(), seq.framebuffer().as_rgba());
    let par_stats = par.stats();
    let seq_stats = seq.stats();
    // Parallel stats increment only when the rayon pool has more than one thread; the
    // pixels are identical either way.
    if rayon::current_num_threads() > 1 {
        assert_eq!(par_stats.parallel_draws, 1);
        assert_eq!(seq_stats.parallel_draws, 0);
    }

    // Full-screen gradient triangles match between parallel and sequential modes.
    let draw = |r: &mut SoftwareRasterizer| {
        let tl = Vertex::new(0.0, 0.0)
            .with_color(Color::rgb(255, 0, 0))
            .with_uv(0.0, 0.0);
        let tr = Vertex::new(w as f32, 0.0)
            .with_color(Color::rgb(0, 255, 0))
            .with_uv(1.0, 0.0);
        let br = Vertex::new(w as f32, h as f32)
            .with_color(Color::rgb(0, 0, 255))
            .with_uv(1.0, 1.0);
        let bl = Vertex::new(0.0, h as f32)
            .with_color(Color::rgb(255, 255, 0))
            .with_uv(0.0, 1.0);
        r.draw_triangle(tl, tr, br, None);
        r.draw_triangle(tl, br, bl, None);
    };
    let mut par = SoftwareRasterizer::new(w, h).unwrap();
    let mut seq = SoftwareRasterizer::new(w, h).unwrap();
    seq.set_parallel(false);
    draw(&mut par);
    draw(&mut seq);
    assert_eq!(par.framebuffer().as_rgba(), seq.framebuffer().as_rgba());
    assert_eq!(par.stats().pixels, seq.stats().pixels);
    assert_eq!(par.stats().triangles, 2);
    if rayon::current_num_threads() > 1 {
        assert!(
            par.stats().parallel_draws >= 1,
            "large triangles should take the parallel path"
        );
        assert_eq!(seq.stats().parallel_draws, 0);
    }
    // Every pixel of the 256x256 quad is covered exactly once.
    assert_eq!(par.stats().pixels, (w * h) as u64);
}

#[test]
fn damage_tracks_modified_regions_only() {
    let mut r = fb(8, 8);
    let _ = r.framebuffer_mut().take_damage();
    r.fill_rect(2, 2, 3, 3, Color::RED);
    assert_eq!(
        r.framebuffer_mut().take_damage(),
        vec![Rect {
            left: 2,
            top: 2,
            right: 5,
            bottom: 5
        }]
    );
    // Nothing new → no damage.
    assert!(r.framebuffer_mut().take_damage().is_empty());

    // Lines mark their covered pixels.
    r.line(0, 0, 7, 0, Color::WHITE);
    let dmg = r.framebuffer_mut().take_damage();
    assert!(!dmg.is_empty());
    let union = dmg.iter().fold(
        Rect {
            left: 0,
            top: 0,
            right: 8,
            bottom: 1,
        },
        |a, b| Rect {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        },
    );
    assert_eq!(
        union,
        Rect {
            left: 0,
            top: 0,
            right: 8,
            bottom: 1
        }
    );

    // A triangle marks its clipped bounding box.
    let mut r = fb(8, 8);
    let _ = r.framebuffer_mut().take_damage();
    r.draw_triangle(
        Vertex::new(1.0, 1.0),
        Vertex::new(5.0, 1.0),
        Vertex::new(1.0, 5.0),
        None,
    );
    let dmg = r.framebuffer_mut().take_damage();
    assert!(!dmg.is_empty());
    for d in dmg {
        assert!(
            d.left >= 1 && d.top >= 1 && d.right <= 5 && d.bottom <= 5,
            "{d:?}"
        );
    }
    // Degenerate triangle adds no damage.
    let _ = r.framebuffer_mut().take_damage();
    r.draw_triangle(
        Vertex::new(1.0, 1.0),
        Vertex::new(1.0, 1.0),
        Vertex::new(1.0, 1.0),
        None,
    );
    assert!(r.framebuffer_mut().take_damage().is_empty());
}

#[test]
fn ndc_mapping_and_into_framebuffer() {
    assert_eq!(ndc_to_screen(-1.0, 1.0, 100, 50), (0.0, 0.0));
    assert_eq!(ndc_to_screen(1.0, -1.0, 100, 50), (100.0, 50.0));
    assert_eq!(ndc_to_screen(0.0, 0.0, 100, 50), (50.0, 25.0));

    let mut r = fb(2, 2);
    r.fill_rect(0, 0, 1, 1, Color::RED);
    let fb_out = r.into_framebuffer();
    assert_eq!(fb_out.width(), 2);
    assert_eq!(px(&fb_out, 0, 0), Color::RED);
    assert_eq!(px(&fb_out, 1, 1), BG);
}
