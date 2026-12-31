//! Integration tests for `Texture` sampling, filtering and wrap modes.

use aemu_graphics::texture::{FilterMode, Texture, WrapMode};
use aemu_graphics::{Color, GraphicsError};

fn tex_2x2() -> Texture {
    Texture::new(
        2,
        2,
        vec![
            255, 0, 0, 255, // (0,0) red
            0, 255, 0, 255, // (1,0) green
            0, 0, 255, 255, // (0,1) blue
            255, 255, 255, 255, // (1,1) white
        ],
    )
    .unwrap()
}

/// Independent implementation of the documented wrap rules for texel indices.
fn wrap_index(i: i64, size: u32, wrap: WrapMode) -> u32 {
    let n = size as i64;
    match wrap {
        WrapMode::Clamp => i.clamp(0, n - 1) as u32,
        WrapMode::Repeat => i.rem_euclid(n) as u32,
        WrapMode::Mirror => {
            let period = 2 * n;
            let m = i.rem_euclid(period);
            if m >= n {
                (period - 1 - m) as u32
            } else {
                m as u32
            }
        }
    }
}

/// Reference bilinear sampler: kernel at `u * w - 0.5`, each of the four texels
/// wrapped independently, channels lerped in f32 and rounded with `+ 0.5`.
fn reference_bilinear(tex: &Texture, u: f32, v: f32, wrap: WrapMode) -> Color {
    let w = tex.width() as f32;
    let h = tex.height() as f32;
    let fx = u * w - 0.5;
    let fy = v * h - 0.5;
    let x0f = fx.floor();
    let y0f = fy.floor();
    let tx = fx - x0f;
    let ty = fy - y0f;
    let x0 = wrap_index(x0f as i64, tex.width(), wrap);
    let x1 = wrap_index(x0f as i64 + 1, tex.width(), wrap);
    let y0 = wrap_index(y0f as i64, tex.height(), wrap);
    let y1 = wrap_index(y0f as i64 + 1, tex.height(), wrap);
    let c00 = tex.texel(x0, y0).unwrap();
    let c10 = tex.texel(x1, y0).unwrap();
    let c01 = tex.texel(x0, y1).unwrap();
    let c11 = tex.texel(x1, y1).unwrap();
    let lerp = |a: u8, b: u8, t: f32| a as f32 + (b as f32 - a as f32) * t;
    let chans = [
        [c00.r, c10.r, c01.r, c11.r],
        [c00.g, c10.g, c01.g, c11.g],
        [c00.b, c10.b, c01.b, c11.b],
        [c00.a, c10.a, c01.a, c11.a],
    ];
    let mut out = [0u8; 4];
    for (c, q) in chans.iter().enumerate() {
        let top = lerp(q[0], q[1], tx);
        let bottom = lerp(q[2], q[3], tx);
        let val = top + (bottom - top) * ty;
        out[c] = (val + 0.5).clamp(0.0, 255.0) as u8;
    }
    Color::rgba(out[0], out[1], out[2], out[3])
}

#[test]
fn constructors_and_accessors() {
    let t = tex_2x2();
    assert_eq!((t.width(), t.height()), (2, 2));
    assert_eq!(t.as_rgba().len(), 16);
    assert_eq!(t.wrap(), WrapMode::Clamp);
    assert_eq!(t.filter(), FilterMode::Nearest);
    assert_eq!(t.texel(0, 0), Some(Color::RED));
    assert_eq!(t.texel(1, 0), Some(Color::GREEN));
    assert_eq!(t.texel(0, 1), Some(Color::BLUE));
    assert_eq!(t.texel(1, 1), Some(Color::WHITE));
    // Out-of-bounds texel lookups return None (no implicit wrapping).
    assert_eq!(t.texel(2, 0), None);
    assert_eq!(t.texel(0, 2), None);

    let solid = Texture::solid(3, 2, Color::rgba(1, 2, 3, 4)).unwrap();
    assert_eq!(solid.as_rgba().len(), 24);
    assert!(solid.as_rgba().chunks_exact(4).all(|p| p == [1, 2, 3, 4]));
    assert_eq!(solid.texel(2, 1), Some(Color::rgba(1, 2, 3, 4)));

    assert!(matches!(
        Texture::new(0, 1, vec![]),
        Err(GraphicsError::InvalidDimensions { .. })
    ));
    assert!(matches!(
        Texture::new(2, 2, vec![0; 15]),
        Err(GraphicsError::DataLength {
            expected: 16,
            actual: 15
        })
    ));
}

#[test]
fn nearest_clamp_on_known_points() {
    let t = tex_2x2();
    assert_eq!(t.filter(), FilterMode::Nearest);
    assert_eq!(t.wrap(), WrapMode::Clamp);

    // Nearest picks floor(u * width), so for a 2-wide texture the boundary is u = 0.5.
    assert_eq!(t.sample(0.0, 0.0), Color::RED);
    assert_eq!(t.sample(0.25, 0.25), Color::RED);
    assert_eq!(t.sample(0.49, 0.49), Color::RED);
    assert_eq!(t.sample(0.5, 0.25), Color::GREEN);
    assert_eq!(t.sample(0.75, 0.25), Color::GREEN);
    assert_eq!(t.sample(0.25, 0.5), Color::BLUE);
    assert_eq!(t.sample(0.75, 0.75), Color::WHITE);

    // Clamp: out-of-range coordinates pick the edge texels.
    assert_eq!(t.sample(-0.5, -0.5), Color::RED);
    assert_eq!(t.sample(1.5, 0.0), Color::GREEN);
    assert_eq!(t.sample(0.0, 1.5), Color::BLUE);
    assert_eq!(t.sample(1.5, 1.5), Color::WHITE);

    // Non-finite coordinates sample transparent black.
    assert_eq!(t.sample(f32::NAN, 0.0), Color::TRANSPARENT);
    assert_eq!(t.sample(0.0, f32::INFINITY), Color::TRANSPARENT);
}

#[test]
fn repeat_and_mirror_wrapping() {
    let t = tex_2x2();

    // Repeat: index wraps modulo size.
    let s = |u: f32, v: f32, wrap: WrapMode| t.sample_with(u, v, wrap, FilterMode::Nearest);
    assert_eq!(s(1.25, 0.25, WrapMode::Repeat), Color::RED); // col 2%2=0, row 0
    assert_eq!(s(1.25, 0.75, WrapMode::Repeat), Color::BLUE); // col 0, row 1
    assert_eq!(s(1.75, 0.75, WrapMode::Repeat), Color::WHITE); // col 3%2=1, row 1
    assert_eq!(s(-0.25, 0.25, WrapMode::Repeat), Color::GREEN); // floor(-0.5)=-1 -> col 1
    assert_eq!(s(-0.25, -0.25, WrapMode::Repeat), Color::WHITE); // col 1, row 1
    assert_eq!(s(1.5, 0.25, WrapMode::Repeat), Color::GREEN); // floor(3)=3 -> col 1
    assert_eq!(s(0.25, 1.5, WrapMode::Repeat), Color::BLUE); // row 3 -> 1

    // Mirror: indices 0,1,2,3 map to 0,1,1,0.
    assert_eq!(s(1.25, 0.25, WrapMode::Mirror), Color::GREEN); // index 2 -> col 1, row 0
    assert_eq!(s(0.75, 0.25, WrapMode::Mirror), Color::GREEN); // index 1 -> col 1
    assert_eq!(s(1.6, 0.25, WrapMode::Mirror), Color::RED); // floor(3.2)=3 -> 4-1-3=0 -> col 0
    assert_eq!(s(1.0, 0.25, WrapMode::Mirror), Color::GREEN); // index 2 -> col 1
    assert_eq!(s(2.0, 0.25, WrapMode::Mirror), Color::RED); // index 4 -> 0 -> col 0
    assert_eq!(s(-0.25, 0.25, WrapMode::Mirror), Color::RED); // index -1 -> 3 -> col 0
    assert_eq!(s(0.25, 1.25, WrapMode::Mirror), Color::BLUE); // row index 2 -> row 1
    assert_eq!(s(0.25, -0.25, WrapMode::Mirror), Color::RED); // row index -1 -> 3 -> 4-1-3=0 -> row 0
}

#[test]
fn bilinear_clamp_matches_reference() {
    let t = tex_2x2()
        .with_filter(FilterMode::Bilinear)
        .with_wrap(WrapMode::Clamp);
    assert_eq!(t.filter(), FilterMode::Bilinear);
    assert_eq!(t.wrap(), WrapMode::Clamp);

    // At texel centres bilinear equals nearest.
    assert_eq!(t.sample(0.25, 0.25), Color::RED);
    assert_eq!(t.sample(0.75, 0.25), Color::GREEN);
    assert_eq!(t.sample(0.25, 0.75), Color::BLUE);
    assert_eq!(t.sample(0.75, 0.75), Color::WHITE);
    // Exact midpoint between red and green.
    assert_eq!(t.sample(0.5, 0.25), Color::rgb(128, 128, 0));
    // Exact centre: average of all four.
    assert_eq!(t.sample(0.5, 0.5), Color::rgb(128, 128, 128));
    // Clamping at the edges: u=0 -> kernel at -0.5 -> red exactly.
    assert_eq!(t.sample(0.0, 0.25), Color::RED);
    assert_eq!(t.sample(1.0, 1.0), Color::WHITE);

    // Cross-check a dense grid against the independent reference.
    for i in -2..=22 {
        for j in -2..=22 {
            let u = i as f32 / 20.0;
            let v = j as f32 / 20.0;
            let got = t.sample(u, v);
            let exp = reference_bilinear(&t, u, v, WrapMode::Clamp);
            assert_eq!(got, exp, "u={u} v={v}");
        }
    }
}

#[test]
fn bilinear_repeat_matches_reference() {
    let t = tex_2x2()
        .with_filter(FilterMode::Bilinear)
        .with_wrap(WrapMode::Repeat);

    // u=0 -> kernel at -0.5, wraps left neighbour to col 1 (green); row centre -> red/green avg.
    assert_eq!(t.sample(0.0, 0.25), Color::rgb(128, 128, 0));
    // u=1 -> kernel at 1.5 between col 1 (green) and wrapped col 0 (red).
    assert_eq!(t.sample(1.0, 0.25), Color::rgb(128, 128, 0));
    // u=1.25 -> kernel at 2.0 exactly texel col 0 wrapped = red.
    assert_eq!(t.sample(1.25, 0.25), Color::RED);

    for i in -5..=35 {
        for j in -5..=35 {
            let u = i as f32 / 20.0;
            let v = j as f32 / 20.0;
            let got = t.sample(u, v);
            let exp = reference_bilinear(&t, u, v, WrapMode::Repeat);
            assert_eq!(got, exp, "u={u} v={v}");
        }
    }
}

#[test]
fn bilinear_mirror_matches_reference() {
    let t = tex_2x2()
        .with_filter(FilterMode::Bilinear)
        .with_wrap(WrapMode::Mirror);
    for i in -4..=28 {
        for j in -4..=28 {
            let u = i as f32 / 20.0;
            let v = j as f32 / 20.0;
            let got = t.sample(u, v);
            let exp = reference_bilinear(&t, u, v, WrapMode::Mirror);
            assert_eq!(got, exp, "u={u} v={v}");
        }
    }
}

#[test]
fn bilinear_on_single_texel_and_odd_sizes() {
    let t = Texture::new(1, 1, vec![10, 20, 30, 40])
        .unwrap()
        .with_filter(FilterMode::Bilinear);
    assert_eq!(t.sample(0.0, 0.0), Color::rgba(10, 20, 30, 40));
    assert_eq!(t.sample(1.0, 1.0), Color::rgba(10, 20, 30, 40));
    assert_eq!(t.sample(-3.0, 4.0), Color::rgba(10, 20, 30, 40));

    // 3x1 black->gray->white: sampling at the centre of the middle texel is exact.
    let t = Texture::new(
        3,
        1,
        vec![0, 0, 0, 255, 127, 127, 127, 255, 255, 255, 255, 255],
    )
    .unwrap()
    .with_filter(FilterMode::Bilinear)
    .with_wrap(WrapMode::Clamp);
    assert_eq!(t.sample(0.5, 0.5), Color::rgb(127, 127, 127));
    // u=0.375 -> fx = 0.375*3 - 0.5 = 0.625 -> 0 + 127*0.625 = 79.375 -> rounds to 79.
    assert_eq!(t.sample(0.375, 0.5), Color::rgb(79, 79, 79));
    // u=0.625 -> fx = 1.375 -> 127 + (255-127)*0.375 = 175 -> 175.
    assert_eq!(t.sample(0.625, 0.5), Color::rgb(175, 175, 175));

    // Explicit sample_with overrides the texture's stored modes.
    let stored = tex_2x2();
    assert_eq!(
        stored.sample_with(1.25, 0.25, WrapMode::Repeat, FilterMode::Nearest),
        Color::RED
    );
    assert_eq!(stored.wrap(), WrapMode::Clamp);
    assert_eq!(stored.filter(), FilterMode::Nearest);
}

#[test]
fn builder_methods_override_defaults() {
    let t = tex_2x2()
        .with_wrap(WrapMode::Repeat)
        .with_filter(FilterMode::Bilinear);
    assert_eq!(t.wrap(), WrapMode::Repeat);
    assert_eq!(t.filter(), FilterMode::Bilinear);
    // The builder consumes and returns the texture without changing pixel data.
    assert_eq!(t.as_rgba().len(), 16);
    assert_eq!(t.texel(1, 1), Some(Color::WHITE));

    // Wrap mode actually affects sampling once set.
    let repeats = tex_2x2().with_wrap(WrapMode::Repeat);
    assert_eq!(repeats.sample(1.25, 0.25), Color::RED);
    let clamps = tex_2x2();
    assert_eq!(clamps.sample(1.25, 0.25), Color::GREEN);
}
