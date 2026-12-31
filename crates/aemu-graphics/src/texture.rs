//! RGBA8888 textures with nearest/bilinear sampling and wrap modes.

use crate::color::Color;
use crate::error::GraphicsError;
use crate::framebuffer::validate_dimensions;

/// How texture coordinates outside `[0, 1]` are resolved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WrapMode {
    /// Clamp to the edge texel.
    #[default]
    Clamp,
    /// Repeat (tile) the texture.
    Repeat,
    /// Repeat mirrored (`0..1`, `1..2` reversed, `2..3` forward, ...).
    Mirror,
}

/// Texel filtering mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FilterMode {
    /// Pick the nearest texel (texel centers at `(i + 0.5) / size`).
    #[default]
    Nearest,
    /// Bilinearly interpolate the four surrounding texels.
    Bilinear,
}

/// An RGBA8888 texture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texture {
    width: u32,
    height: u32,
    data: Vec<u8>,
    wrap: WrapMode,
    filter: FilterMode,
}

impl Texture {
    /// Creates a texture from RGBA8888 data (`width * height * 4` bytes).
    /// Defaults: [`WrapMode::Clamp`], [`FilterMode::Nearest`].
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Result<Self, GraphicsError> {
        let len = validate_dimensions(width, height)?;
        if data.len() != len {
            return Err(GraphicsError::DataLength {
                expected: len,
                actual: data.len(),
            });
        }
        Ok(Self {
            width,
            height,
            data,
            wrap: WrapMode::Clamp,
            filter: FilterMode::Nearest,
        })
    }

    /// Creates a solid-color texture.
    pub fn solid(width: u32, height: u32, color: Color) -> Result<Self, GraphicsError> {
        let len = validate_dimensions(width, height)?;
        let mut data = vec![0u8; len];
        for px in data.chunks_exact_mut(4) {
            px.copy_from_slice(&color.to_bytes());
        }
        Self::new(width, height, data)
    }

    /// Sets the wrap mode for sampling.
    pub fn with_wrap(mut self, wrap: WrapMode) -> Self {
        self.wrap = wrap;
        self
    }

    /// Sets the filter mode for sampling.
    pub fn with_filter(mut self, filter: FilterMode) -> Self {
        self.filter = filter;
        self
    }

    /// Width in texels.
    #[inline]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in texels.
    #[inline]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Wrap mode.
    #[inline]
    pub fn wrap(&self) -> WrapMode {
        self.wrap
    }

    /// Filter mode.
    #[inline]
    pub fn filter(&self) -> FilterMode {
        self.filter
    }

    /// Raw RGBA8888 texel data.
    #[inline]
    pub fn as_rgba(&self) -> &[u8] {
        &self.data
    }

    /// Returns texel `(x, y)` with x/y already wrapped, or `None` if outside.
    #[inline]
    pub fn texel(&self, x: u32, y: u32) -> Option<Color> {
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

    /// Samples the texture at normalized coordinates `(u, v)`.
    ///
    /// `u` runs left to right with texel `i` centered at `(i + 0.5) / width` and
    /// similarly for `v` top to bottom. Nearest filtering takes `floor(coord * size)`.
    /// Bilinear filtering evaluates at `coord * size - 0.5` and blends the four nearest
    /// texels (each index individually wrapped).
    pub fn sample(&self, u: f32, v: f32) -> Color {
        self.sample_with(u, v, self.wrap, self.filter)
    }

    /// Samples the texture with an explicit wrap and filter mode.
    pub fn sample_with(&self, u: f32, v: f32, wrap: WrapMode, filter: FilterMode) -> Color {
        if !u.is_finite() || !v.is_finite() {
            return Color::TRANSPARENT;
        }
        let w = self.width as f32;
        let h = self.height as f32;
        match filter {
            FilterMode::Nearest => {
                let x = Self::wrap_index((u * w).floor() as i64, self.width, wrap);
                let y = Self::wrap_index((v * h).floor() as i64, self.height, wrap);
                self.texel(x, y).unwrap_or(Color::TRANSPARENT)
            }
            FilterMode::Bilinear => {
                let fx = u * w - 0.5;
                let fy = v * h - 0.5;
                let x0f = fx.floor();
                let y0f = fy.floor();
                let tx = fx - x0f;
                let ty = fy - y0f;
                let x0 = Self::wrap_index(x0f as i64, self.width, wrap);
                let x1 = Self::wrap_index(x0f as i64 + 1, self.width, wrap);
                let y0 = Self::wrap_index(y0f as i64, self.height, wrap);
                let y1 = Self::wrap_index(y0f as i64 + 1, self.height, wrap);
                let c00 = self.texel(x0, y0).unwrap_or(Color::TRANSPARENT);
                let c10 = self.texel(x1, y0).unwrap_or(Color::TRANSPARENT);
                let c01 = self.texel(x0, y1).unwrap_or(Color::TRANSPARENT);
                let c11 = self.texel(x1, y1).unwrap_or(Color::TRANSPARENT);
                let lerp = |a: u8, b: u8, t: f32| -> f32 { a as f32 + (b as f32 - a as f32) * t };
                let mut out = [0u8; 4];
                let chans = [
                    [c00.r, c10.r, c01.r, c11.r],
                    [c00.g, c10.g, c01.g, c11.g],
                    [c00.b, c10.b, c01.b, c11.b],
                    [c00.a, c10.a, c01.a, c11.a],
                ];
                for (c, q) in chans.iter().enumerate() {
                    let top = lerp(q[0], q[1], tx);
                    let bottom = lerp(q[2], q[3], tx);
                    let val = top + (bottom - top) * ty;
                    out[c] = (val + 0.5).clamp(0.0, 255.0) as u8;
                }
                Color::from_bytes(out)
            }
        }
    }

    #[inline]
    fn wrap_index(i: i64, size: u32, wrap: WrapMode) -> u32 {
        let n = size as i64;
        let idx = match wrap {
            WrapMode::Clamp => i.clamp(0, n - 1),
            WrapMode::Repeat => i.rem_euclid(n),
            WrapMode::Mirror => {
                let period = 2 * n;
                let m = i.rem_euclid(period);
                if m >= n { period - 1 - m } else { m }
            }
        };
        idx as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_by_one() -> Texture {
        // Texel 0 = red, texel 1 = blue.
        Texture::new(2, 1, vec![255, 0, 0, 255, 0, 0, 255, 255]).unwrap()
    }

    #[test]
    fn rejects_bad_data() {
        assert!(matches!(
            Texture::new(2, 2, vec![0; 4]),
            Err(GraphicsError::DataLength { .. })
        ));
        assert!(matches!(
            Texture::new(0, 1, vec![]),
            Err(GraphicsError::InvalidDimensions { .. })
        ));
    }

    #[test]
    fn nearest_sampling_and_wrap() {
        let t = two_by_one();
        assert_eq!(t.sample(0.0, 0.0), Color::RED);
        assert_eq!(t.sample(0.25, 0.0), Color::RED);
        assert_eq!(t.sample(0.75, 0.0), Color::BLUE);
        // Clamp: outside coordinates stick to edge texels.
        assert_eq!(t.sample(1.5, 0.0), Color::BLUE);
        assert_eq!(t.sample(-0.2, 0.0), Color::RED);
        // Repeat wraps.
        assert_eq!(
            t.sample_with(1.25, 0.0, WrapMode::Repeat, FilterMode::Nearest),
            Color::RED
        );
        assert_eq!(
            t.sample_with(1.75, 0.0, WrapMode::Repeat, FilterMode::Nearest),
            Color::BLUE
        );
        // Mirror: 1.25 -> 0.75 -> blue.
        assert_eq!(
            t.sample_with(1.25, 0.0, WrapMode::Mirror, FilterMode::Nearest),
            Color::BLUE
        );
        assert_eq!(
            t.sample_with(1.75, 0.0, WrapMode::Mirror, FilterMode::Nearest),
            Color::RED
        );
    }

    #[test]
    fn bilinear_blends_at_boundary() {
        let t = two_by_one();
        // At u=0.5 the bilinear kernel sits exactly between the two texels.
        let c = t.sample_with(0.5, 0.0, WrapMode::Clamp, FilterMode::Bilinear);
        assert_eq!(c, Color::rgb(128, 0, 128));
        // At u=0.25 the kernel sits at texel 0's center.
        let c = t.sample_with(0.25, 0.0, WrapMode::Clamp, FilterMode::Bilinear);
        assert_eq!(c, Color::RED);
    }

    #[test]
    fn bilinear_gradient_vertical() {
        // 1x2 texture: top black, bottom white.
        let t = Texture::new(1, 2, vec![0, 0, 0, 255, 255, 255, 255, 255])
            .unwrap()
            .with_filter(FilterMode::Bilinear);
        assert_eq!(t.sample(0.0, 0.25), Color::BLACK);
        assert_eq!(t.sample(0.0, 0.5), Color::rgb(128, 128, 128));
        assert_eq!(t.sample(0.0, 0.75), Color::WHITE);
    }
}
