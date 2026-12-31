//! CPU RGBA8888 framebuffer, damage tracking, scaling and thumbnails.

use aemu_core::Rect;

use crate::ImageFormat;
use crate::color::Color;
use crate::error::GraphicsError;

/// Largest width or height accepted for a [`Framebuffer`] or [`crate::Texture`].
pub const MAX_DIMENSION: u32 = 16_384;

/// Number of damage rectangles after which they are merged into one bounding box.
pub const DAMAGE_MERGE_THRESHOLD: usize = 24;

/// Validates dimensions and computes the RGBA byte length.
pub(crate) fn validate_dimensions(width: u32, height: u32) -> Result<usize, GraphicsError> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(GraphicsError::InvalidDimensions { width, height });
    }
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or(GraphicsError::InvalidDimensions { width, height })?;
    Ok(len)
}

/// Clips an `(x, y, w, h)` rectangle to `[0, bw) x [0, bh)`. Returns `None` if empty.
pub(crate) fn clip_to_bounds(x: i32, y: i32, w: i32, h: i32, bw: i32, bh: i32) -> Option<Rect> {
    if w <= 0 || h <= 0 || bw <= 0 || bh <= 0 {
        return None;
    }
    let x0 = x.max(0).min(bw);
    let y0 = y.max(0).min(bh);
    let x1 = x.saturating_add(w).max(0).min(bw);
    let y1 = y.saturating_add(h).max(0).min(bh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rect {
        left: x0,
        top: y0,
        right: x1,
        bottom: y1,
    })
}

/// Tracks dirty rectangles produced by framebuffer mutations.
///
/// Rectangles are stored in framebuffer pixel coordinates with exclusive right/bottom
/// edges. Overlapping or touching rectangles are merged on insertion, a rectangle
/// covering the whole framebuffer collapses into a single full-frame rect, and more than
/// [`DAMAGE_MERGE_THRESHOLD`] rectangles collapse into their bounding box.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DamageTracker {
    rects: Vec<Rect>,
    full: bool,
}

impl DamageTracker {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// True when nothing has been marked dirty since the last [`Self::take`].
    pub fn is_empty(&self) -> bool {
        !self.full && self.rects.is_empty()
    }

    /// True when the whole framebuffer was marked dirty.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// Returns the current dirty rectangles without clearing them.
    pub fn rects(&self) -> Vec<Rect> {
        if self.full {
            // `full` is expanded by `take`/`rects` callers that know the bounds;
            // without bounds we only report what was stored.
            return self.rects.clone();
        }
        self.rects.clone()
    }

    /// Marks a rectangle dirty, clipping it to `(bw, bh)`.
    pub fn mark(&mut self, x: i32, y: i32, w: i32, h: i32, bw: i32, bh: i32) {
        let Some(rect) = clip_to_bounds(x, y, w, h, bw, bh) else {
            return;
        };
        self.mark_rect(rect, bw, bh);
    }

    /// Marks an already-clipped rectangle dirty.
    pub fn mark_rect(&mut self, rect: Rect, bw: i32, bh: i32) {
        if rect.width() <= 0 || rect.height() <= 0 {
            return;
        }
        if self.full {
            return;
        }
        if rect.left <= 0 && rect.top <= 0 && rect.right >= bw && rect.bottom >= bh {
            self.mark_all();
            return;
        }
        // Merge with any overlapping/touching rects (loop until stable).
        let mut merged = rect;
        let mut i = 0;
        while i < self.rects.len() {
            if Self::touches(&self.rects[i], &merged) {
                let other = self.rects.swap_remove(i);
                merged = Self::union(&other, &merged);
            } else {
                i += 1;
            }
        }
        if merged.left <= 0 && merged.top <= 0 && merged.right >= bw && merged.bottom >= bh {
            self.mark_all();
            return;
        }
        self.rects.push(merged);
        if self.rects.len() > DAMAGE_MERGE_THRESHOLD {
            let mut bbox = self.rects[0];
            for r in &self.rects[1..] {
                bbox = Self::union(&bbox, r);
            }
            self.rects.clear();
            self.rects.push(bbox);
        }
    }

    /// Marks everything dirty, discarding partial rectangles.
    pub fn mark_all(&mut self) {
        self.full = true;
        self.rects.clear();
    }

    /// Returns the dirty regions and resets the tracker.
    ///
    /// If the whole framebuffer is dirty, `full_bounds` (the framebuffer dimensions) is
    /// returned as a single rectangle.
    pub fn take(&mut self, full_bounds: (u32, u32)) -> Vec<Rect> {
        let out = if self.full {
            vec![Rect {
                left: 0,
                top: 0,
                right: full_bounds.0 as i32,
                bottom: full_bounds.1 as i32,
            }]
        } else {
            std::mem::take(&mut self.rects)
        };
        self.full = false;
        out
    }

    /// Clears all tracked damage.
    pub fn clear(&mut self) {
        self.full = false;
        self.rects.clear();
    }

    fn touches(a: &Rect, b: &Rect) -> bool {
        a.left <= b.right && b.left <= a.right && a.top <= b.bottom && b.top <= a.bottom
    }

    fn union(a: &Rect, b: &Rect) -> Rect {
        Rect {
            left: a.left.min(b.left),
            top: a.top.min(b.top),
            right: a.right.max(b.right),
            bottom: a.bottom.max(b.bottom),
        }
    }
}

/// A pre-scaled RGBA8888 copy of a framebuffer, cached for cheap dashboard updates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Thumbnail {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Thumbnail {
    /// Thumbnail width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Thumbnail height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Raw RGBA8888 pixels (`width * height * 4` bytes).
    pub fn as_rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// Encodes the thumbnail in the requested format with the default JPEG quality.
    pub fn encode(&self, format: ImageFormat) -> Result<EncodedImage, GraphicsError> {
        crate::encode::encode_rgba(
            self.width,
            self.height,
            &self.rgba,
            format,
            DEFAULT_JPEG_QUALITY,
        )
    }

    /// Copies the thumbnail into a standalone framebuffer.
    pub fn to_framebuffer(&self) -> Result<Framebuffer, GraphicsError> {
        Framebuffer::from_rgba(self.width, self.height, self.rgba.clone())
    }
}

/// Default JPEG quality used by [`crate::encode`] and [`Thumbnail::encode`].
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

/// An RGBA8888 image with damage tracking and a cached thumbnail.
#[derive(Clone, Debug)]
pub struct Framebuffer {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Row-major RGBA8888 pixels, `width * height * 4` bytes.
    pub(crate) data: Vec<u8>,
    damage: DamageTracker,
    thumb: Option<(u32, Thumbnail)>,
}

impl Framebuffer {
    /// Creates a transparent-black framebuffer.
    pub fn new(width: u32, height: u32) -> Result<Self, GraphicsError> {
        let len = validate_dimensions(width, height)?;
        Ok(Self {
            width,
            height,
            data: vec![0; len],
            damage: DamageTracker::new(),
            thumb: None,
        })
    }

    /// Wraps an existing RGBA8888 buffer, validating its length. The resulting
    /// framebuffer is marked fully dirty.
    pub fn from_rgba(width: u32, height: u32, data: Vec<u8>) -> Result<Self, GraphicsError> {
        let len = validate_dimensions(width, height)?;
        if data.len() != len {
            return Err(GraphicsError::DataLength {
                expected: len,
                actual: data.len(),
            });
        }
        let mut damage = DamageTracker::new();
        damage.mark_all();
        Ok(Self {
            width,
            height,
            data,
            damage,
            thumb: None,
        })
    }

    /// Framebuffer width in pixels.
    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Framebuffer height in pixels.
    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Number of pixels (`width * height`).
    #[inline]
    pub fn pixel_count(&self) -> usize {
        self.width as usize * self.height as usize
    }

    /// Bytes per row (`width * 4`).
    #[inline]
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }

    /// Raw RGBA8888 pixel data (row-major, top-left origin).
    #[inline]
    pub fn as_rgba(&self) -> &[u8] {
        &self.data
    }

    /// Returns the pixel at `(x, y)`, or `None` when out of bounds.
    #[inline]
    pub fn get_pixel(&self, x: u32, y: u32) -> Option<Color> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        Some(Color::from_bytes([
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]))
    }

    /// Writes a pixel. Out-of-bounds writes are ignored and return `false`.
    #[inline]
    pub fn set_pixel(&mut self, x: u32, y: u32, color: Color) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let i = (y as usize * self.width as usize + x as usize) * 4;
        self.data[i..i + 4].copy_from_slice(&color.to_bytes());
        self.mark_dirty(x as i32, y as i32, 1, 1);
        true
    }

    /// Fills the whole framebuffer with `color` (bytes are written verbatim).
    pub fn fill(&mut self, color: Color) {
        let bytes = color.to_bytes();
        for px in self.data.chunks_exact_mut(4) {
            px.copy_from_slice(&bytes);
        }
        self.mark_dirty_all();
    }

    /// Copies all pixels from `src` into `self` (overwriting alpha too).
    pub fn copy_from(&mut self, src: &Framebuffer) -> Result<(), GraphicsError> {
        if src.width != self.width || src.height != self.height {
            return Err(GraphicsError::InvalidRegion {
                x: 0,
                y: 0,
                w: src.width as i32,
                h: src.height as i32,
            });
        }
        self.data.copy_from_slice(&src.data);
        self.mark_dirty_all();
        Ok(())
    }

    /// Fills the axis-aligned integer rectangle `(x, y, w, h)` with `color`,
    /// clipped to the framebuffer. Follows top-left fill convention: pixel `(px, py)`
    /// is affected when `x <= px < x+w` and `y <= py < y+h`.
    ///
    /// Translucent colors are alpha-blended ("source over", treating the destination
    /// as opaque); fully transparent pixels are left untouched and opaque colors are
    /// written verbatim.
    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        let Some(r) = clip_to_bounds(x, y, w, h, self.width as i32, self.height as i32) else {
            return;
        };
        if color.a == 0 {
            return;
        }
        if color.a == 255 {
            let bytes = color.to_bytes();
            for py in r.top..r.bottom {
                let row = py as usize * self.stride();
                for px in r.left..r.right {
                    let i = row + px as usize * 4;
                    self.data[i..i + 4].copy_from_slice(&bytes);
                }
            }
        } else {
            for py in r.top..r.bottom {
                let row = py as usize * self.stride();
                for px in r.left..r.right {
                    let i = row + px as usize * 4;
                    let dst = Color::from_bytes([
                        self.data[i],
                        self.data[i + 1],
                        self.data[i + 2],
                        self.data[i + 3],
                    ]);
                    let out = Color::blend_to_opaque(color, dst.with_alpha(255));
                    self.data[i..i + 4].copy_from_slice(&out.to_bytes());
                }
            }
        }
        self.mark_rect(r);
    }

    /// Copies `src` to `(dx, dy)` in `self`, clipping to both surfaces. Alpha is copied
    /// verbatim (no blending).
    pub fn blit(&mut self, src: &Framebuffer, dx: i32, dy: i32) {
        self.blit_impl(src, dx, dy, false);
    }

    /// Alpha-blends `src` over `self` at `(dx, dy)` using straight alpha, clipping to
    /// both surfaces and treating the destination as opaque.
    pub fn blit_blended(&mut self, src: &Framebuffer, dx: i32, dy: i32) {
        self.blit_impl(src, dx, dy, true);
    }

    fn blit_impl(&mut self, src: &Framebuffer, dx: i32, dy: i32, blend: bool) {
        let (sw, sh) = (src.width as i32, src.height as i32);
        let Some(dst_rect) = clip_to_bounds(dx, dy, sw, sh, self.width as i32, self.height as i32)
        else {
            return;
        };
        for py in dst_rect.top..dst_rect.bottom {
            let sy = (py - dy) as usize;
            let src_row = sy * src.width as usize * 4;
            let dst_row = py as usize * self.stride();
            for px in dst_rect.left..dst_rect.right {
                let sx = (px - dx) as usize;
                let si = src_row + sx * 4;
                let di = dst_row + px as usize * 4;
                if blend {
                    let s = Color::from_bytes([
                        src.data[si],
                        src.data[si + 1],
                        src.data[si + 2],
                        src.data[si + 3],
                    ]);
                    if s.a == 0 {
                        continue;
                    }
                    if s.a == 255 {
                        self.data[di..di + 4].copy_from_slice(&s.to_bytes());
                    } else {
                        let d = Color::from_bytes([
                            self.data[di],
                            self.data[di + 1],
                            self.data[di + 2],
                            self.data[di + 3],
                        ]);
                        let out = Color::blend_to_opaque(s, d.with_alpha(255));
                        self.data[di..di + 4].copy_from_slice(&out.to_bytes());
                    }
                } else {
                    self.data[di..di + 4].copy_from_slice(&src.data[si..si + 4]);
                }
            }
        }
        self.mark_rect(dst_rect);
    }

    /// Rounds to nearest channel value after bilinear filtering.
    #[inline]
    fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
        let v = a as f32 + (b as f32 - a as f32) * t;
        (v + 0.5).clamp(0.0, 255.0) as u8
    }

    /// Resamples `self` to `(width, height)` using bilinear interpolation at pixel centers.
    ///
    /// Output pixel `(x, y)` maps to source coordinate
    /// `((x + 0.5) * sw / dw - 0.5, (y + 0.5) * sh / dh - 0.5)`, clamped at the borders.
    pub fn resize(&self, width: u32, height: u32) -> Result<Framebuffer, GraphicsError> {
        let len = validate_dimensions(width, height)?;
        if width == self.width && height == self.height {
            let mut out = Framebuffer::from_rgba(width, height, self.data.clone())?;
            out.take_damage();
            return Ok(out);
        }
        let mut out = Framebuffer {
            width,
            height,
            data: vec![0; len],
            damage: DamageTracker::new(),
            thumb: None,
        };
        let sw = self.width as f32;
        let sh = self.height as f32;
        let dw = width as f32;
        let dh = height as f32;
        let max_sx = (self.width - 1) as f32;
        let max_sy = (self.height - 1) as f32;
        let stride = self.stride();

        let mut y_cache: Vec<(usize, usize, f32)> = Vec::with_capacity(height as usize);
        for y in 0..height {
            let sy = ((y as f32 + 0.5) * sh / dh - 0.5).clamp(0.0, max_sy);
            let y0 = sy.floor() as usize;
            let y1 = (y0 + 1).min(self.height as usize - 1);
            y_cache.push((y0, y1, sy - y0 as f32));
        }
        let mut x_cache: Vec<(usize, usize, f32)> = Vec::with_capacity(width as usize);
        for x in 0..width {
            let sx = ((x as f32 + 0.5) * sw / dw - 0.5).clamp(0.0, max_sx);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(self.width as usize - 1);
            x_cache.push((x0, x1, sx - x0 as f32));
        }

        for (y, &(y0, y1, fy)) in y_cache.iter().enumerate() {
            let row0 = y0 * stride;
            let row1 = y1 * stride;
            let out_row = y * out.stride();
            for (x, &(x0, x1, fx)) in x_cache.iter().enumerate() {
                let i00 = row0 + x0 * 4;
                let i10 = row0 + x1 * 4;
                let i01 = row1 + x0 * 4;
                let i11 = row1 + x1 * 4;
                let oi = out_row + x * 4;
                for c in 0..4 {
                    let top = Self::lerp_u8(self.data[i00 + c], self.data[i10 + c], fx);
                    let bottom = Self::lerp_u8(self.data[i01 + c], self.data[i11 + c], fx);
                    // Interpolate in f32 to avoid double rounding bias.
                    let v = top as f32 + (bottom as f32 - top as f32) * fy;
                    out.data[oi + c] = (v + 0.5).clamp(0.0, 255.0) as u8;
                }
            }
        }
        out.mark_dirty_all();
        Ok(out)
    }

    /// Extracts the rectangle `(x, y, w, h)`, clipped to the framebuffer.
    /// Returns an error if the clipped region is empty.
    pub fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> Result<Framebuffer, GraphicsError> {
        let Some(r) = clip_to_bounds(x, y, w, h, self.width as i32, self.height as i32) else {
            return Err(GraphicsError::InvalidRegion { x, y, w, h });
        };
        let cw = r.width() as u32;
        let ch = r.height() as u32;
        let mut data = vec![0u8; cw as usize * ch as usize * 4];
        let src_stride = self.stride();
        let dst_stride = cw as usize * 4;
        for row in 0..ch as usize {
            let sy = r.top as usize + row;
            let sx = r.left as usize;
            let si = sy * src_stride + sx * 4;
            data[row * dst_stride..(row + 1) * dst_stride]
                .copy_from_slice(&self.data[si..si + dst_stride]);
        }
        Framebuffer::from_rgba(cw, ch, data)
    }

    /// Computes `(width, height)` that fits inside `max_dim` on the longest edge,
    /// preserving aspect ratio. Never upscales: if the framebuffer already fits,
    /// the native size is returned.
    pub fn thumbnail_size(&self, max_dim: u32) -> Result<(u32, u32), GraphicsError> {
        if max_dim == 0 {
            return Err(GraphicsError::InvalidMaxDim(max_dim));
        }
        if self.width.max(self.height) <= max_dim {
            return Ok((self.width, self.height));
        }
        if self.width >= self.height {
            let h = ((self.height as u64 * max_dim as u64 + self.width as u64 / 2)
                / self.width as u64)
                .max(1) as u32;
            Ok((max_dim, h))
        } else {
            let w = ((self.width as u64 * max_dim as u64 + self.height as u64 / 2)
                / self.height as u64)
                .max(1) as u32;
            Ok((w, max_dim))
        }
    }

    /// Computes the thumbnail for `max_dim` and caches it inside `self`.
    ///
    /// The cache is invalidated by any tracked mutation (`set_pixel`, `fill`, `fill_rect`,
    /// `blit`, `mark_dirty`, ...). Returns a reference to the cached buffer.
    pub fn thumbnail_now(&mut self, max_dim: u32) -> Result<&Thumbnail, GraphicsError> {
        let (w, h) = self.thumbnail_size(max_dim)?;
        let needs = match &self.thumb {
            Some((m, _)) => *m != max_dim,
            None => true,
        };
        if needs {
            let scaled = self.resize(w, h)?;
            self.thumb = Some((
                max_dim,
                Thumbnail {
                    width: w,
                    height: h,
                    rgba: scaled.data,
                },
            ));
        }
        Ok(&self.thumb.as_ref().expect("thumbnail was just stored").1)
    }

    /// Returns the cached thumbnail previously produced by [`Self::thumbnail_now`].
    pub fn thumbnail(&self) -> Option<&Thumbnail> {
        self.thumb.as_ref().map(|(_, t)| t)
    }

    /// Drops the cached thumbnail without marking the framebuffer dirty.
    pub fn invalidate_thumbnail(&mut self) {
        self.thumb = None;
    }

    /// Marks the whole framebuffer dirty (and drops the thumbnail cache).
    pub fn mark_dirty_all(&mut self) {
        self.damage.mark_all();
        self.thumb = None;
    }

    /// Marks a rectangle dirty, clipped to the framebuffer (and drops the thumbnail cache).
    pub fn mark_dirty(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.damage
            .mark(x, y, w, h, self.width as i32, self.height as i32);
        self.thumb = None;
    }

    pub(crate) fn mark_rect(&mut self, r: Rect) {
        self.damage
            .mark_rect(r, self.width as i32, self.height as i32);
        self.thumb = None;
    }

    /// Read-only view of the damage tracker.
    pub fn damage(&self) -> &DamageTracker {
        &self.damage
    }

    /// Returns and clears the pending damage rectangles. A fully dirty framebuffer
    /// yields a single full-size rectangle.
    pub fn take_damage(&mut self) -> Vec<Rect> {
        self.damage.take((self.width, self.height))
    }

    /// Discards pending damage without reporting it.
    pub fn clear_damage(&mut self) {
        self.damage.clear();
    }
}

/// An encoded image together with its dimensions and format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Format of `data`.
    pub format: ImageFormat,
    /// Encoded file bytes.
    pub data: Vec<u8>,
}

impl EncodedImage {
    /// Converts the encoded image into an `aemu_core::Screenshot`.
    pub fn into_screenshot(self, captured_at_ms: u64) -> crate::Screenshot {
        crate::Screenshot {
            width: self.width,
            height: self.height,
            format: self.format,
            captured_at_ms,
            data: self.data,
        }
    }
}

impl Framebuffer {
    /// Encodes the framebuffer in `format` (PNG lossless, JPEG at
    /// [`DEFAULT_JPEG_QUALITY`]).
    pub fn encode(&self, format: ImageFormat) -> Result<EncodedImage, GraphicsError> {
        crate::encode::encode_rgba(
            self.width,
            self.height,
            &self.data,
            format,
            DEFAULT_JPEG_QUALITY,
        )
    }

    /// Encodes the framebuffer as PNG.
    pub fn encode_png(&self) -> Result<EncodedImage, GraphicsError> {
        self.encode(ImageFormat::Png)
    }

    /// Encodes the framebuffer as JPEG with an explicit quality in `1..=100`.
    pub fn encode_jpeg(&self, quality: u8) -> Result<EncodedImage, GraphicsError> {
        crate::encode::encode_rgba(
            self.width,
            self.height,
            &self.data,
            ImageFormat::Jpeg,
            quality,
        )
    }

    /// Builds an `aemu_core::Screenshot`: optionally scales down to `max_dim` on the
    /// longest edge (bilinear) and encodes in `format`.
    pub fn to_screenshot(
        &self,
        format: ImageFormat,
        max_dim: Option<u32>,
        captured_at_ms: u64,
    ) -> Result<crate::Screenshot, GraphicsError> {
        let encoded = match max_dim {
            Some(max_dim) => {
                let (w, h) = self.thumbnail_size(max_dim)?;
                if w != self.width || h != self.height {
                    let scaled = self.resize(w, h)?;
                    scaled.encode(format)?
                } else {
                    self.encode(format)?
                }
            }
            None => self.encode(format)?,
        };
        Ok(encoded.into_screenshot(captured_at_ms))
    }
}
