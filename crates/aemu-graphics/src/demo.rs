//! A small procedural demo scene and a CPU frame-rate benchmark that needs no test
//! framework: `cargo run --release -p aemu-graphics --example bench`.
//!
//! The scene is deterministic: the same frame index always produces the same pixels on
//! both the sequential and the rayon-parallel raster paths.

use std::time::Instant;

use aemu_core::ImageFormat;

use crate::color::Color;
use crate::error::GraphicsError;
use crate::raster::{RasterStats, SoftwareRasterizer, Vertex};
use crate::texture::{FilterMode, Texture, WrapMode};

/// Builds a 64x64 checker/gradient texture with a translucent border for the demo.
pub fn demo_checker_texture() -> Texture {
    const N: u32 = 64;
    let mut data = vec![0u8; (N * N * 4) as usize];
    for y in 0..N {
        for x in 0..N {
            let checker = ((x / 8) + (y / 8)) % 2 == 0;
            let r = (x * 255 / (N - 1)) as u8;
            let g = (y * 255 / (N - 1)) as u8;
            let b = if checker { 220 } else { 40 };
            let a = if x < 4 || y < 4 { 128 } else { 255 };
            let i = ((y * N + x) * 4) as usize;
            data[i] = r;
            data[i + 1] = g;
            data[i + 2] = b;
            data[i + 3] = a;
        }
    }
    Texture::new(N, N, data)
        .expect("demo texture dimensions are valid")
        .with_wrap(WrapMode::Repeat)
        .with_filter(FilterMode::Bilinear)
}

/// Draws one frame of the procedural demo scene at `time` (seconds) into `r` using the
/// rasterizer's current parallel flag. `width`/`height` must match the rasterizer surface.
///
/// Scene contents: clear, a scissor-clipped translucent panel, a large translucent rect
/// (exercises the rayon fill path), a spinning textured quad (two triangles, depth test
/// on), two overlapping vertex-gradient triangles (depth tested), a border line box, and
/// a depth-tested textured sprite triangle.
pub fn render_demo_frame(
    r: &mut SoftwareRasterizer,
    time: f32,
    width: u32,
    height: u32,
    texture: &Texture,
) {
    render_scene(r, time, width, height, texture, true);
}

/// Same as [`render_demo_frame`] but with affine (screen-linear) interpolation for the
/// textured quad; `w` values only affect the perspective-correct path.
pub fn render_demo_frame_affine(
    r: &mut SoftwareRasterizer,
    time: f32,
    width: u32,
    height: u32,
    texture: &Texture,
) {
    render_scene(r, time, width, height, texture, false);
}

fn render_scene(
    r: &mut SoftwareRasterizer,
    time: f32,
    width: u32,
    height: u32,
    texture: &Texture,
    perspective: bool,
) {
    let (w, h) = (width as f32, height as f32);
    r.reset_stats();

    // 1. Clear color + depth.
    r.clear(Color::rgb(18, 20, 28));

    // 2. Scissor-clipped translucent panel in the top-left corner.
    r.set_scissor(8, 8, width as i32 / 3, height as i32 / 4);
    r.fill_rect_f32(
        w * 0.02,
        h * 0.03,
        w * 0.40,
        h * 0.30,
        Color::rgba(255, 140, 0, 96),
    );
    r.clear_scissor();

    // 3. Large translucent rectangle (row-parallel fill on large frames).
    r.fill_rect_f32(
        w * 0.05,
        h * 0.36,
        w * 0.95,
        h * 0.60,
        Color::rgba(40, 80, 160, 110),
    );

    // 4. Spinning textured quad: two triangles, depth test on, vertex colors modulate the
    //    texture, UVs in 0..2 so Repeat wrap tiles the checker.
    let angle = time * 0.9;
    let (cx, cy) = (w * 0.60, h * 0.42);
    let half = w.min(h) * 0.28;
    let corners = [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
    let colors = [
        Color::rgb(255, 80, 80),
        Color::rgb(80, 255, 80),
        Color::rgb(80, 120, 255),
        Color::rgb(255, 255, 255),
    ];
    let (s, c) = angle.sin_cos();
    let mut verts = [Vertex::new(0.0, 0.0); 4];
    for (i, &(qx, qy)) in corners.iter().enumerate() {
        let rx = qx * c - qy * s;
        let ry = qx * s + qy * c;
        let wv = 1.0 + 0.6 * ((i as f32) * 0.37).sin().abs();
        let z = 0.35 + 0.15 * ((i as f32) * 1.3 + time).sin();
        let u = (qx + 1.0) * 0.5 * 2.0;
        let v = (qy + 1.0) * 0.5 * 2.0;
        verts[i] = Vertex::new(cx + rx * half, cy + ry * half)
            .with_z(z)
            .with_w(wv)
            .with_uv(u, v)
            .with_color(colors[i]);
    }
    r.set_depth_test(true);
    r.set_perspective(perspective);
    r.draw_triangle(verts[0], verts[1], verts[2], Some(texture));
    r.draw_triangle(verts[0], verts[2], verts[3], Some(texture));

    // 5. Opaque vertex-colored gradient triangle in the lower-left (affine).
    r.set_perspective(false);
    let tri = [
        Vertex::new(w * 0.08, h * 0.92)
            .with_color(Color::rgb(255, 60, 60))
            .with_z(0.2),
        Vertex::new(w * 0.48, h * 0.92)
            .with_color(Color::rgb(60, 255, 60))
            .with_z(0.2),
        Vertex::new(w * 0.28, h * 0.66)
            .with_color(Color::rgb(60, 60, 255))
            .with_z(0.2),
    ];
    r.draw_triangle(tri[0], tri[1], tri[2], None);

    // 6. A nearer triangle overlapping the first one: wins the depth test in the overlap.
    let tri2 = [
        Vertex::new(w * 0.34, h * 0.90)
            .with_color(Color::rgb(255, 230, 40))
            .with_z(0.15),
        Vertex::new(w * 0.52, h * 0.90)
            .with_color(Color::rgb(40, 230, 255))
            .with_z(0.15),
        Vertex::new(w * 0.43, h * 0.70)
            .with_color(Color::rgb(230, 40, 255))
            .with_z(0.15),
    ];
    r.draw_triangle(tri2[0], tri2[1], tri2[2], None);

    // 7. Translucent border lines.
    r.set_depth_test(false);
    let border = Color::rgba(230, 230, 240, 200);
    r.line(2, 2, width as i32 - 3, 2, border);
    r.line(
        width as i32 - 3,
        2,
        width as i32 - 3,
        height as i32 - 3,
        border,
    );
    r.line(
        width as i32 - 3,
        height as i32 - 3,
        2,
        height as i32 - 3,
        border,
    );
    r.line(2, height as i32 - 3, 2, 2, border);

    // 8. Depth-tested textured sprite (opaque, clamp-like UV 0..1):
    r.set_depth_test(true);
    let sprite = [
        Vertex::new(w * 0.70, h * 0.66)
            .with_uv(0.0, 0.0)
            .with_z(0.10)
            .with_color(Color::WHITE),
        Vertex::new(w * 0.92, h * 0.66)
            .with_uv(1.0, 0.0)
            .with_z(0.10)
            .with_color(Color::WHITE),
        Vertex::new(w * 0.81, h * 0.90)
            .with_uv(0.5, 1.0)
            .with_z(0.10)
            .with_color(Color::WHITE),
    ];
    r.draw_triangle(sprite[0], sprite[1], sprite[2], Some(texture));
    r.set_depth_test(false);
}

/// Result of [`benchmark`], with timings measured on the current host.
#[derive(Clone, Debug)]
pub struct BenchReport {
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// Number of timed frames.
    pub frames: u32,
    /// Whether the rasterizer used rayon for large draws.
    pub parallel: bool,
    /// Whether perspective-correct interpolation was enabled for the textured quad.
    pub perspective: bool,
    /// Wall-clock seconds for the timed frames (excluding warm-up and encoding).
    pub elapsed_secs: f64,
    /// Frames per second = `frames / elapsed_secs`.
    pub fps: f64,
    /// Wall-clock seconds to encode the last frame as PNG (includes zlib compression).
    pub png_secs: f64,
    /// Wall-clock seconds to encode the last frame as JPEG (quality 85).
    pub jpeg_secs: f64,
    /// PNG byte size of the last frame.
    pub png_bytes: usize,
    /// JPEG byte size of the last frame.
    pub jpeg_bytes: usize,
    /// Triangles submitted per frame (from the last frame's stats).
    pub triangles_per_frame: u64,
    /// Triangle pixels rasterized per frame (from the last frame's stats).
    pub pixels_per_frame: u64,
    /// Rasterized pixels per second across all frames (in millions).
    pub megapixels_per_sec: f64,
}

impl BenchReport {
    /// A one-line human summary.
    pub fn summary(&self) -> String {
        format!(
            "{}x{} x {} frames ({}, perspective={}) in {:.4} s = {:.1} fps | {} tris/frame, {} px/frame, {:.1} Mpx/s | png {:.3} ms ({} B), jpeg {:.3} ms ({} B)",
            self.width,
            self.height,
            self.frames,
            if self.parallel {
                "rayon parallel"
            } else {
                "sequential"
            },
            self.perspective,
            self.elapsed_secs,
            self.fps,
            self.triangles_per_frame,
            self.pixels_per_frame,
            self.megapixels_per_sec,
            self.png_secs * 1000.0,
            self.png_bytes,
            self.jpeg_secs * 1000.0,
            self.jpeg_bytes
        )
    }
}

/// Runs `frames` timed demo frames (plus 2 warm-up frames) at `width x height` and measures
/// wall-clock rasterization and encoding time with [`Instant`].
pub fn benchmark(
    width: u32,
    height: u32,
    frames: u32,
    parallel: bool,
    perspective: bool,
) -> Result<BenchReport, GraphicsError> {
    let texture = demo_checker_texture();
    let mut r = SoftwareRasterizer::new(width, height)?;
    r.set_parallel(parallel);
    let frames = frames.max(1);

    // Warm up (buffers are allocated once in `new`; this warms caches and rayon).
    for _ in 0..2 {
        if perspective {
            render_demo_frame(&mut r, 0.0, width, height, &texture);
        } else {
            render_demo_frame_affine(&mut r, 0.0, width, height, &texture);
        }
    }

    let mut stats = RasterStats::default();
    let t0 = Instant::now();
    for i in 0..frames {
        let time = i as f32 / frames as f32 * 3.0;
        if perspective {
            render_demo_frame(&mut r, time, width, height, &texture);
        } else {
            render_demo_frame_affine(&mut r, time, width, height, &texture);
        }
        if i + 1 == frames {
            stats = r.stats();
        }
    }
    let elapsed_secs = t0.elapsed().as_secs_f64();
    let fps = frames as f64 / elapsed_secs.max(f64::EPSILON);
    let megapixels_per_sec =
        stats.pixels as f64 * frames as f64 / 1.0e6 / elapsed_secs.max(f64::EPSILON);

    let fb = r.framebuffer();
    let t = Instant::now();
    let png = fb.encode(ImageFormat::Png)?;
    let png_secs = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let jpeg = fb.encode(ImageFormat::Jpeg)?;
    let jpeg_secs = t.elapsed().as_secs_f64();

    Ok(BenchReport {
        width,
        height,
        frames,
        parallel,
        perspective,
        elapsed_secs,
        fps,
        png_secs,
        jpeg_secs,
        png_bytes: png.data.len(),
        jpeg_bytes: jpeg.data.len(),
        triangles_per_frame: stats.triangles,
        pixels_per_frame: stats.pixels,
        megapixels_per_sec,
    })
}

/// Host description included in benchmark reports.
pub fn host_fingerprint() -> String {
    let threads = rayon::current_num_threads();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    format!(
        "rayon_threads={} available_parallelism={} arch={} os={}",
        threads,
        cpus,
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}
