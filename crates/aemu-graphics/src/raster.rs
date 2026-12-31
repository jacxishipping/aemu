//! Tile/row-parallel software rasterizer: clear, fill, lines, triangles with affine or
//! perspective-correct attributes, vertex color interpolation, alpha blending, optional
//! depth test, viewport and scissor clipping.
//!
//! Coordinates are framebuffer pixels with the origin at the top-left and +y pointing
//! down. A pixel `(px, py)` is sampled at its center `(px + 0.5, py + 0.5)`. Triangles
//! follow the top-left fill rule so shared edges are covered exactly once and adjacent
//! triangles neither overlap nor leave gaps.

use std::sync::Arc;

use aemu_core::Rect;
use rayon::prelude::*;

use crate::color::Color;
use crate::error::GraphicsError;
use crate::framebuffer::{Framebuffer, MAX_DIMENSION};
use crate::texture::Texture;

/// Triangles covering at least this many clipped pixels (and at least
/// [`PARALLEL_ROW_THRESHOLD`] rows) are rasterized in parallel with rayon.
pub const PARALLEL_PIXEL_THRESHOLD: usize = 16_384;
/// Minimum number of clipped rows before parallel row rasterization kicks in.
pub const PARALLEL_ROW_THRESHOLD: usize = 8;

/// A triangle vertex in framebuffer pixel space.
///
/// * `x`, `y`: pixel coordinates (top-left origin, y down).
/// * `z`: depth in `0.0..=1.0`; smaller is nearer. Tested with a strict "less than" test
///   against the depth buffer when depth testing is enabled (buffer clears to `1.0`).
/// * `w`: perspective divisor (camera-space depth). `1.0` for affine/2D vertices.
/// * `u`, `v`: normalized texture coordinates.
/// * `color`: RGBA; modulated with the texel color when a texture is bound, otherwise the
///   interpolated vertex color itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vertex {
    /// X pixel coordinate.
    pub x: f32,
    /// Y pixel coordinate.
    pub y: f32,
    /// Depth in `0.0..=1.0`.
    pub z: f32,
    /// Perspective divisor.
    pub w: f32,
    /// Horizontal texture coordinate.
    pub u: f32,
    /// Vertical texture coordinate.
    pub v: f32,
    /// Vertex color.
    pub color: Color,
}

impl Vertex {
    /// A white, unit-weight vertex at `(x, y)` with `z = 0.0`, `u = v = 0`.
    #[inline]
    pub const fn new(x: f32, y: f32) -> Self {
        Self {
            x,
            y,
            z: 0.0,
            w: 1.0,
            u: 0.0,
            v: 0.0,
            color: Color::WHITE,
        }
    }

    /// Sets the depth.
    #[inline]
    pub const fn with_z(mut self, z: f32) -> Self {
        self.z = z;
        self
    }

    /// Sets the perspective divisor.
    #[inline]
    pub const fn with_w(mut self, w: f32) -> Self {
        self.w = w;
        self
    }

    /// Sets the texture coordinates.
    #[inline]
    pub const fn with_uv(mut self, u: f32, v: f32) -> Self {
        self.u = u;
        self.v = v;
        self
    }

    /// Sets the vertex color.
    #[inline]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }
}

/// Maps normalized device coordinates (`x` right, `y` up, both `-1..=1`) to framebuffer
/// pixel coordinates for a `width x height` surface.
#[inline]
pub fn ndc_to_screen(nx: f32, ny: f32, width: u32, height: u32) -> (f32, f32) {
    (
        (nx * 0.5 + 0.5) * width as f32,
        (0.5 - ny * 0.5) * height as f32,
    )
}

/// Counters maintained by [`SoftwareRasterizer`] for benchmarking and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RasterStats {
    /// Triangles accepted for rasterization (non-degenerate, finite, with a non-empty
    /// clipped bounding box).
    pub triangles: u64,
    /// Pixels passing coverage, depth and alpha tests (i.e. written or blended).
    pub pixels: u64,
    /// Draws that took the rayon parallel row path.
    pub parallel_draws: u64,
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let left = a.left.max(b.left);
    let top = a.top.max(b.top);
    let right = a.right.min(b.right);
    let bottom = a.bottom.min(b.bottom);
    if right <= left || bottom <= top {
        None
    } else {
        Some(Rect {
            left,
            top,
            right,
            bottom,
        })
    }
}

#[inline(always)]
fn edge(ax: f32, ay: f32, bx: f32, by: f32, px: f32, py: f32) -> f32 {
    (bx - ax) * (py - ay) - (by - ay) * (px - ax)
}

struct TriSetup<'a> {
    a: Vertex,
    b: Vertex,
    c: Vertex,
    inv_area: f32,
    /// Edge-function increments for a one-pixel step in +x.
    e_dx: [f32; 3],
    tl: [bool; 3],
    x0: i32,
    x1: i32,
    perspective: bool,
    depth_test: bool,
    blend: bool,
    vary_color: bool,
    base_color: Color,
    texture: Option<&'a Texture>,
    iw: [f32; 3],
}

impl TriSetup<'_> {
    #[inline(always)]
    fn attr3(&self, l: [f32; 3], v0: f32, v1: f32, v2: f32) -> f32 {
        l[0] * v0 + l[1] * v1 + l[2] * v2
    }
}

/// Rasterizes one row of a triangle into `data_row` (full-width RGBA row) and
/// `depth_row` (full-width f32 depth row). Returns the number of pixels written.
fn raster_row(setup: &TriSetup<'_>, y: i32, data_row: &mut [u8], depth_row: &mut [f32]) -> u64 {
    let a = setup.a;
    let b = setup.b;
    let c = setup.c;
    let py = y as f32 + 0.5;
    let px0 = setup.x0 as f32 + 0.5;

    let mut e = [
        edge(b.x, b.y, c.x, c.y, px0, py),
        edge(c.x, c.y, a.x, a.y, px0, py),
        edge(a.x, a.y, b.x, b.y, px0, py),
    ];
    let inv_area = setup.inv_area;
    let mut drawn = 0u64;

    for x in setup.x0..=setup.x1 {
        let pass = (setup.tl[0] && e[0] >= 0.0 || !setup.tl[0] && e[0] > 0.0)
            && (setup.tl[1] && e[1] >= 0.0 || !setup.tl[1] && e[1] > 0.0)
            && (setup.tl[2] && e[2] >= 0.0 || !setup.tl[2] && e[2] > 0.0);
        'skip: {
            if !pass {
                break 'skip;
            }
            let l_raw = [e[0] * inv_area, e[1] * inv_area, e[2] * inv_area];
            let l = if setup.perspective {
                let p = l_raw[0] * setup.iw[0] + l_raw[1] * setup.iw[1] + l_raw[2] * setup.iw[2];
                if p <= 0.0 || !p.is_finite() {
                    break 'skip;
                }
                let inv_p = 1.0 / p;
                [
                    l_raw[0] * setup.iw[0] * inv_p,
                    l_raw[1] * setup.iw[1] * inv_p,
                    l_raw[2] * setup.iw[2] * inv_p,
                ]
            } else {
                l_raw
            };

            let z = setup.attr3(l, a.z, b.z, c.z);
            let di = x as usize;
            if setup.depth_test {
                if z >= depth_row[di] {
                    break 'skip;
                }
                depth_row[di] = z;
            }

            let mut col = if setup.vary_color {
                let ch = |v0: u8, v1: u8, v2: u8| -> u8 {
                    (setup.attr3(l, v0 as f32, v1 as f32, v2 as f32) + 0.5).clamp(0.0, 255.0) as u8
                };
                Color {
                    r: ch(a.color.r, b.color.r, c.color.r),
                    g: ch(a.color.g, b.color.g, c.color.g),
                    b: ch(a.color.b, b.color.b, c.color.b),
                    a: ch(a.color.a, b.color.a, c.color.a),
                }
            } else {
                setup.base_color
            };

            if let Some(tex) = setup.texture {
                let u = setup.attr3(l, a.u, b.u, c.u);
                let v = setup.attr3(l, a.v, b.v, c.v);
                col = tex.sample(u, v).modulate(col);
            }

            let bi = di * 4;
            if setup.blend && col.a == 0 {
                break 'skip;
            }
            if setup.blend && col.a < 255 {
                let dst = Color::from_bytes([
                    data_row[bi],
                    data_row[bi + 1],
                    data_row[bi + 2],
                    data_row[bi + 3],
                ])
                .with_alpha(255);
                let out = Color::blend_to_opaque(col, dst);
                data_row[bi..bi + 4].copy_from_slice(&out.to_bytes());
            } else {
                data_row[bi..bi + 4].copy_from_slice(&col.to_bytes());
            }
            drawn += 1;
        }
        e[0] += setup.e_dx[0];
        e[1] += setup.e_dx[1];
        e[2] += setup.e_dx[2];
    }
    drawn
}

/// Fills `row[x0 * 4 .. x1 * 4]` with `color` using alpha-over when `color.a < 255`.
fn fill_row(row: &mut [u8], x0: usize, x1: usize, color: Color) -> usize {
    let start = x0 * 4;
    let end = x1 * 4;
    if color.a == 255 {
        let bytes = color.to_bytes();
        for px in row[start..end].chunks_exact_mut(4) {
            px.copy_from_slice(&bytes);
        }
    } else if color.a != 0 {
        for px in row[start..end].chunks_exact_mut(4) {
            let dst = Color::from_bytes([px[0], px[1], px[2], 255]);
            px.copy_from_slice(&Color::blend_to_opaque(color, dst).to_bytes());
        }
    }
    x1 - x0
}

/// Liang–Barsky line clip to a rectangle.
fn clip_line(
    mut x0: f32,
    mut y0: f32,
    mut x1: f32,
    mut y1: f32,
    r: Rect,
) -> Option<(f32, f32, f32, f32)> {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let mut t0 = 0.0f32;
    let mut t1 = 1.0f32;
    let p = [-dx, dx, -dy, dy];
    let q = [
        x0 - r.left as f32,
        r.right as f32 - x0,
        y0 - r.top as f32,
        r.bottom as f32 - y0,
    ];
    for i in 0..4 {
        if p[i] == 0.0 {
            if q[i] < 0.0 {
                return None;
            }
        } else {
            let t = q[i] / p[i];
            if p[i] < 0.0 {
                if t > t1 {
                    return None;
                }
                if t > t0 {
                    t0 = t;
                }
            } else {
                if t < t0 {
                    return None;
                }
                if t < t1 {
                    t1 = t;
                }
            }
        }
    }
    let nx0 = x0 + t0 * dx;
    let ny0 = y0 + t0 * dy;
    let nx1 = x0 + t1 * dx;
    let ny1 = y0 + t1 * dy;
    x0 = nx0;
    y0 = ny0;
    x1 = nx1;
    y1 = ny1;
    Some((x0, y0, x1, y1))
}

/// Pure-software CPU rasterizer rendering into a [`Framebuffer`].
#[derive(Debug)]
pub struct SoftwareRasterizer {
    fb: Framebuffer,
    depth: Vec<f32>,
    viewport: Rect,
    scissor: Option<Rect>,
    depth_test: bool,
    blend: bool,
    perspective: bool,
    parallel: bool,
    stats: RasterStats,
}

impl SoftwareRasterizer {
    /// Creates a rasterizer with a transparent framebuffer, depth buffer cleared to `1.0`,
    /// viewport covering the whole framebuffer, no scissor, depth test off, alpha blending
    /// on, affine interpolation and automatic rayon parallelization for large draws.
    pub fn new(width: u32, height: u32) -> Result<Self, GraphicsError> {
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(GraphicsError::InvalidDimensions { width, height });
        }
        let fb = Framebuffer::new(width, height)?;
        let n = width as usize * height as usize;
        Ok(Self {
            fb,
            depth: vec![1.0; n],
            viewport: Rect {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            },
            scissor: None,
            depth_test: false,
            blend: true,
            perspective: false,
            parallel: true,
            stats: RasterStats::default(),
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.fb.width()
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.fb.height()
    }

    /// The framebuffer being rendered into.
    pub fn framebuffer(&self) -> &Framebuffer {
        &self.fb
    }

    /// Mutable access to the framebuffer (the caller is responsible for marking damage if
    /// it writes through this reference).
    pub fn framebuffer_mut(&mut self) -> &mut Framebuffer {
        &mut self.fb
    }

    /// Consumes the rasterizer and returns the rendered framebuffer (with damage intact).
    pub fn into_framebuffer(self) -> Framebuffer {
        self.fb
    }

    /// Statistics accumulated since the last [`Self::reset_stats`].
    pub fn stats(&self) -> RasterStats {
        self.stats
    }

    /// Resets statistics counters.
    pub fn reset_stats(&mut self) {
        self.stats = RasterStats::default();
    }

    /// Enables or disables the depth test (default off). When enabled, a fragment is kept
    /// only if its interpolated `z` is strictly less than the stored depth, and it writes
    /// `z` to the depth buffer. When off, the depth buffer is neither read nor written.
    pub fn set_depth_test(&mut self, enabled: bool) {
        self.depth_test = enabled;
    }

    /// Whether the depth test is enabled.
    pub fn depth_test(&self) -> bool {
        self.depth_test
    }

    /// Enables or disables alpha blending for triangles (default on). Rect fills and lines
    /// always alpha-blend when their color has `a < 255`.
    pub fn set_blend(&mut self, enabled: bool) {
        self.blend = enabled;
    }

    /// Enables or disables perspective-correct interpolation of `z`, `u`, `v` and vertex
    /// color (default off = affine/screen-linear). Requires `w > 0` on all vertices.
    pub fn set_perspective(&mut self, enabled: bool) {
        self.perspective = enabled;
    }

    /// Enables or disables rayon row parallelization for large primitives (default on).
    /// Parallel and sequential paths produce identical pixels.
    pub fn set_parallel(&mut self, enabled: bool) {
        self.parallel = enabled;
    }

    /// Sets the viewport rectangle in pixels; all draws are clipped to it.
    pub fn set_viewport(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.viewport = rect_from_xywh(x, y, w, h);
    }

    /// Resets the viewport to the full framebuffer.
    pub fn reset_viewport(&mut self) {
        self.viewport = Rect {
            left: 0,
            top: 0,
            right: self.fb.width() as i32,
            bottom: self.fb.height() as i32,
        };
    }

    /// Current viewport.
    pub fn viewport(&self) -> Rect {
        self.viewport
    }

    /// Sets an additional scissor rectangle (intersected with the viewport).
    pub fn set_scissor(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.scissor = Some(rect_from_xywh(x, y, w, h));
    }

    /// Removes the scissor rectangle.
    pub fn clear_scissor(&mut self) {
        self.scissor = None;
    }

    /// Current scissor rectangle, if any.
    pub fn scissor(&self) -> Option<Rect> {
        self.scissor
    }

    /// Effective clip rectangle: framebuffer ∩ viewport ∩ scissor.
    pub fn clip_rect(&self) -> Option<Rect> {
        let fb = Rect {
            left: 0,
            top: 0,
            right: self.fb.width() as i32,
            bottom: self.fb.height() as i32,
        };
        let mut r = intersect(fb, self.viewport)?;
        if let Some(s) = self.scissor {
            r = intersect(r, s)?;
        }
        Some(r)
    }

    /// Clears the color buffer to `color` (written verbatim) and the depth buffer to `1.0`.
    /// The whole framebuffer is marked dirty.
    pub fn clear(&mut self, color: Color) {
        self.clear_with_depth(color, 1.0);
    }

    /// Clears the color buffer to `color` and the depth buffer to `depth_value`.
    pub fn clear_with_depth(&mut self, color: Color, depth_value: f32) {
        self.fb.fill(color);
        self.depth.fill(depth_value);
    }

    /// Clears only the depth buffer to `depth_value`.
    pub fn clear_depth(&mut self, depth_value: f32) {
        self.depth.fill(depth_value);
    }

    /// Depth buffer value at pixel `(x, y)`, or `None` when out of bounds.
    pub fn depth_at(&self, x: u32, y: u32) -> Option<f32> {
        if x >= self.fb.width() || y >= self.fb.height() {
            return None;
        }
        Some(self.depth[y as usize * self.fb.width() as usize + x as usize])
    }

    /// Fills integer pixel rectangle `(x, y, w, h)`, clipped to the effective clip rect.
    /// Pixel `(px, py)` is affected when `x <= px < x+w && y <= py < y+h` (top-left fill
    /// convention). Always alpha-blends with `color.a` onto the opaque framebuffer when
    /// `color.a < 255`. Does not touch the depth buffer and ignores the depth test.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        let Some(clip) = self.clip_rect() else {
            return;
        };
        let Some(r) = intersect(clip, rect_from_xywh(x, y, w, h)) else {
            return;
        };
        self.fill_rect_clipped(r, color);
    }

    /// Fills the float rectangle `[x0, x1) x [y0, y1)` using the pixel-center top-left
    /// rule: pixel `p` is filled when its center `(px + 0.5, py + 0.5)` satisfies
    /// `x0 <= cx < x1 && y0 <= cy < y1`. The corners may be given in any order.
    pub fn fill_rect_f32(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color) {
        if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
            return;
        }
        let Some(clip) = self.clip_rect() else {
            return;
        };
        let (x0, x1) = (x0.min(x1), x0.max(x1));
        let (y0, y1) = (y0.min(y1), y0.max(y1));
        // First pixel whose center is >= x0 is ceil(x0 - 0.5); last pixel whose center
        // is strictly < x1 is ceil(x1 - 0.5) - 1.
        let px0 = (x0 - 0.5).ceil().clamp(clip.left as f32, clip.right as f32) as i32;
        let px1 = ((x1 - 0.5).ceil() - 1.0).clamp(clip.left as f32, clip.right as f32) as i32;
        let py0 = (y0 - 0.5).ceil().clamp(clip.top as f32, clip.bottom as f32) as i32;
        let py1 = ((y1 - 0.5).ceil() - 1.0).clamp(clip.top as f32, clip.bottom as f32) as i32;
        if px1 < px0 || py1 < py0 {
            return;
        }
        let r = Rect {
            left: px0,
            top: py0,
            right: px1 + 1,
            bottom: py1 + 1,
        };
        self.fill_rect_clipped(r, color);
    }

    fn fill_rect_clipped(&mut self, r: Rect, color: Color) {
        let stride = self.fb.stride();
        let width = r.width() as usize;
        let pixels = width * r.height() as usize;
        let rows = r.top as usize..r.bottom as usize;
        let x0 = r.left as usize;
        let x1 = r.right as usize;
        let data = &mut self.fb.data;
        let parallel = self.parallel
            && pixels >= PARALLEL_PIXEL_THRESHOLD
            && rows.len() >= PARALLEL_ROW_THRESHOLD;
        let slice = &mut data[rows.start * stride..rows.end * stride];
        if parallel {
            slice.par_chunks_mut(stride).for_each(|row| {
                fill_row(row, x0, x1, color);
            });
            self.stats.parallel_draws += 1;
        } else {
            for row in slice.chunks_mut(stride) {
                fill_row(row, x0, x1, color);
            }
        }
        self.fb.mark_rect(r);
    }

    /// Draws a one-pixel-wide line from `(x0, y0)` to `(x1, y1)` inclusive (Bresenham,
    /// rounded endpoints, clipped to the effective clip rect). Alpha-blends when
    /// `color.a < 255`. Does not touch depth.
    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: Color) {
        let Some(clip) = self.clip_rect() else {
            return;
        };
        // Clipping against the pixel-grid rect preserves lines that only touch the clip
        // rect at its right/bottom border (e.g. an endpoint at clip.left - 1 rounding into
        // the clip rect). Pixels are filtered against the exact clip rect during the
        // Bresenham walk, so this never draws outside the effective clip.
        let expanded = Rect {
            left: clip.left - 1,
            top: clip.top - 1,
            right: clip.right + 1,
            bottom: clip.bottom + 1,
        };
        let Some((ax0, ay0, ax1, ay1)) =
            clip_line(x0 as f32, y0 as f32, x1 as f32, y1 as f32, expanded)
        else {
            return;
        };
        let mut px = ax0.round() as i32;
        let mut py = ay0.round() as i32;
        let ex = ax1.round() as i32;
        let ey = ay1.round() as i32;
        let dx = (ex - px).abs();
        let dy = -(ey - py).abs();
        let sx = if px < ex { 1 } else { -1 };
        let sy = if py < ey { 1 } else { -1 };
        let mut err = dx + dy;
        let (min_x, max_x, min_y, max_y) = (px.min(ex), px.max(ex), py.min(ey), py.max(ey));

        loop {
            if px >= clip.left && px < clip.right && py >= clip.top && py < clip.bottom {
                let i = (py as usize * self.fb.stride()) + px as usize * 4;
                if color.a == 255 {
                    self.fb.data[i..i + 4].copy_from_slice(&color.to_bytes());
                } else if color.a != 0 {
                    let dst = Color::from_bytes([
                        self.fb.data[i],
                        self.fb.data[i + 1],
                        self.fb.data[i + 2],
                        255,
                    ]);
                    self.fb.data[i..i + 4]
                        .copy_from_slice(&Color::blend_to_opaque(color, dst).to_bytes());
                }
            }
            if px == ex && py == ey {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                px += sx;
            }
            if e2 <= dx {
                err += dx;
                py += sy;
            }
        }
        let _ = (min_x, max_x, min_y, max_y);
        let r = intersect(
            clip,
            Rect {
                left: min_x,
                top: min_y,
                right: max_x + 1,
                bottom: max_y + 1,
            },
        );
        if let Some(r) = r {
            self.fb.mark_rect(r);
        } else {
            // Endpoints outside the clip rect (possible after rounding): mark the whole
            // clip rect conservatively.
            self.fb.mark_rect(clip);
        }
    }

    /// Rasterizes a triangle with the current depth/blend/interpolation settings.
    ///
    /// * `texture`: when `Some`, UVs are interpolated and each texel is modulated by the
    ///   interpolated vertex color; when `None`, the interpolated vertex color is used.
    /// * Coverage uses the top-left fill rule at pixel centers; bounding boxes are clipped
    ///   to the effective clip rect (framebuffer ∩ viewport ∩ scissor).
    /// * With perspective interpolation enabled, all vertices must have `w > 0` (vertices
    ///   with non-positive `w` cause the triangle to be skipped).
    /// * Large triangles are rasterized row-parallel with rayon; results are identical to
    ///   the sequential path.
    pub fn draw_triangle(&mut self, v0: Vertex, v1: Vertex, v2: Vertex, texture: Option<&Texture>) {
        let a = v0;
        let mut b = v1;
        let mut c = v2;
        let finite = |v: &Vertex| {
            v.x.is_finite()
                && v.y.is_finite()
                && v.z.is_finite()
                && v.w.is_finite()
                && v.u.is_finite()
                && v.v.is_finite()
        };
        if !finite(&a) || !finite(&b) || !finite(&c) {
            return;
        }
        if self.perspective && (a.w <= 0.0 || b.w <= 0.0 || c.w <= 0.0) {
            return;
        }
        let mut area = edge(a.x, a.y, b.x, b.y, c.x, c.y);
        if !area.is_finite() || area.abs() < 1e-10 {
            return;
        }
        if area < 0.0 {
            std::mem::swap(&mut b, &mut c);
            area = -area;
        }
        let Some(clip) = self.clip_rect() else {
            return;
        };

        let min_x = a.x.min(b.x).min(c.x);
        let max_x = a.x.max(b.x).max(c.x);
        let min_y = a.y.min(b.y).min(c.y);
        let max_y = a.y.max(b.y).max(c.y);
        let bx0 = (min_x - 0.5).ceil().max(clip.left as f32);
        let bx1 = (max_x - 0.5).floor().min((clip.right - 1) as f32);
        let by0 = (min_y - 0.5).ceil().max(clip.top as f32);
        let by1 = (max_y - 0.5).floor().min((clip.bottom - 1) as f32);
        if bx1 < bx0 || by1 < by0 {
            return;
        }
        let x0 = bx0 as i32;
        let x1 = bx1 as i32;
        let y0 = by0 as i32;
        let y1 = by1 as i32;

        let tl = |p: &Vertex, q: &Vertex| -> bool {
            let dy = q.y - p.y;
            let dx = q.x - p.x;
            dy < 0.0 || (dy == 0.0 && dx > 0.0)
        };
        let setup = TriSetup {
            a,
            b,
            c,
            inv_area: 1.0 / area,
            // For edge(B -> C, P) = (C.x-B.x)*(P.y-B.y) - (C.y-B.y)*(P.x-B.x),
            // stepping P.x by +1 changes the edge value by -(C.y-B.y).
            e_dx: [-(c.y - b.y), -(a.y - c.y), -(b.y - a.y)],
            tl: [tl(&b, &c), tl(&c, &a), tl(&a, &b)],
            x0,
            x1,
            perspective: self.perspective,
            depth_test: self.depth_test,
            blend: self.blend,
            vary_color: !(a.color == b.color && b.color == c.color),
            base_color: a.color,
            texture,
            iw: [1.0 / a.w, 1.0 / b.w, 1.0 / c.w],
        };

        let stride = self.fb.stride();
        let width = self.fb.width as usize;
        let row_start = y0 as usize;
        let row_end = y1 as usize + 1;
        let pixels = (x1 - x0 + 1) as usize * (y1 - y0 + 1) as usize;
        let use_parallel = self.parallel
            && pixels >= PARALLEL_PIXEL_THRESHOLD
            && (row_end - row_start) >= PARALLEL_ROW_THRESHOLD
            && rayon::current_num_threads() > 1;

        self.stats.triangles += 1;
        let drawn;
        {
            let data = &mut self.fb.data;
            let depth = &mut self.depth;
            let data_rows = &mut data[row_start * stride..row_end * stride];
            let depth_rows = &mut depth[row_start * width..row_end * width];
            if use_parallel {
                drawn = data_rows
                    .par_chunks_mut(stride)
                    .zip(depth_rows.par_chunks_mut(width))
                    .enumerate()
                    .map(|(i, (row, dep))| raster_row(&setup, y0 + i as i32, row, dep))
                    .sum::<u64>();
                self.stats.parallel_draws += 1;
            } else {
                let mut total = 0u64;
                for (i, (row, dep)) in data_rows
                    .chunks_mut(stride)
                    .zip(depth_rows.chunks_mut(width))
                    .enumerate()
                {
                    total += raster_row(&setup, y0 + i as i32, row, dep);
                }
                drawn = total;
            }
        }
        self.stats.pixels += drawn;
        if drawn > 0 {
            self.fb.mark_rect(Rect {
                left: x0,
                top: y0,
                right: x1 + 1,
                bottom: y1 + 1,
            });
        }
    }
}

/// Builds a normalized rectangle from x/y/width/height; negative or zero width/height
/// produce an empty rectangle.
#[inline]
fn rect_from_xywh(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect {
        left: x,
        top: y,
        right: x.saturating_add(w.max(0)),
        bottom: y.saturating_add(h.max(0)),
    }
}

/// A texture and its size, exported for demos/benchmarks that share textures across frames.
pub type SharedTexture = Arc<Texture>;
