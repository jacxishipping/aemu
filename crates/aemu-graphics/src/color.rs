//! 8-bit RGBA colors and straight-alpha blending helpers.

/// A straight-alpha RGBA8888 color.
///
/// The canvas is opaque in normal use, but the alpha channel is carried through
/// sampling and blending so that overlays work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct Color {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
    /// Alpha channel (0 = transparent, 255 = opaque).
    pub a: u8,
}

impl Color {
    /// Fully transparent black.
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    /// Opaque black.
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    /// Opaque white.
    pub const WHITE: Self = Self::rgb(255, 255, 255);
    /// Opaque red.
    pub const RED: Self = Self::rgb(255, 0, 0);
    /// Opaque green.
    pub const GREEN: Self = Self::rgb(0, 255, 0);
    /// Opaque blue.
    pub const BLUE: Self = Self::rgb(0, 0, 255);

    /// Builds an opaque color from RGB.
    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Builds a color from RGBA.
    #[inline]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Decodes `0xRRGGBBAA` (the byte layout matches the framebuffer exactly).
    #[inline]
    pub const fn from_rgba8(v: u32) -> Self {
        Self {
            r: (v >> 24) as u8,
            g: (v >> 16) as u8,
            b: (v >> 8) as u8,
            a: v as u8,
        }
    }

    /// Encodes the color as `0xRRGGBBAA`.
    #[inline]
    pub const fn to_rgba8(self) -> u32 {
        ((self.r as u32) << 24) | ((self.g as u32) << 16) | ((self.b as u32) << 8) | self.a as u32
    }

    /// Returns the color unpacked from four consecutive RGBA bytes.
    #[inline]
    pub const fn from_bytes(b: [u8; 4]) -> Self {
        Self {
            r: b[0],
            g: b[1],
            b: b[2],
            a: b[3],
        }
    }

    /// Returns the color as four consecutive RGBA bytes.
    #[inline]
    pub const fn to_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Same color with a different alpha.
    #[inline]
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Returns true if the color is fully transparent.
    #[inline]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }

    /// Full straight-alpha "source over destination" blend, returning the
    /// resulting straight-alpha color.
    ///
    /// With `sa = src.a/255`, `da = dst.a/255`:
    /// `out_a = sa + da*(1-sa)`,
    /// `out_c = (src.c*sa + dst.c*da*(1-sa)) / out_a`.
    /// Channels are computed in integer arithmetic with rounding, so the
    /// result is deterministic.
    pub fn blend_over(src: Self, dst: Self) -> Self {
        let (sa, da) = (src.a as u32, dst.a as u32);
        if sa == 255 || da == 0 {
            return src;
        }
        if sa == 0 {
            return dst;
        }
        let inv_sa = 255 - sa;
        // out_a in 0..=255 (precise denominator scaled by 255).
        let out_a_num = sa * 255 + da * inv_sa; // 255 * out_a
        let out_a = (out_a_num + 127) / 255;
        let chan = |sc: u8, dc: u8| -> u8 {
            let num = sc as u32 * sa * 255 + dc as u32 * da * inv_sa;
            ((num + out_a_num / 2) / out_a_num).min(255) as u8
        };
        Self {
            r: chan(src.r, dst.r),
            g: chan(src.g, dst.g),
            b: chan(src.b, dst.b),
            a: out_a as u8,
        }
    }

    /// Fast "source over" blend onto an opaque destination (the framebuffer case).
    ///
    /// `out = (src.c * src.a + dst.c * (255 - src.a)) / 255`, rounded.
    #[inline]
    pub fn blend_to_opaque(src: Self, dst: Self) -> Self {
        if src.a == 255 {
            return src;
        }
        if src.a == 0 {
            return dst;
        }
        let sa = src.a as u32;
        let inv = 255 - sa;
        let mix = |sc: u8, dc: u8| ((sc as u32 * sa + dc as u32 * inv + 127) / 255) as u8;
        Self {
            r: mix(src.r, dst.r),
            g: mix(src.g, dst.g),
            b: mix(src.b, dst.b),
            a: 255,
        }
    }

    /// Multiplies two colors channel-wise (`a*b/255`, rounded); used to
    /// modulate a texture sample by a vertex color.
    #[inline]
    pub fn modulate(self, other: Self) -> Self {
        let m = |x: u8, y: u8| ((x as u32 * y as u32 + 127) / 255) as u8;
        Self {
            r: m(self.r, other.r),
            g: m(self.g, other.g),
            b: m(self.b, other.b),
            a: m(self.a, other.a),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_round_trip() {
        let c = Color::rgba(0x12, 0x34, 0x56, 0x78);
        assert_eq!(c.to_rgba8(), 0x1234_5678);
        assert_eq!(Color::from_rgba8(0x1234_5678), c);
        assert_eq!(Color::from_bytes(c.to_bytes()), c);
    }

    #[test]
    fn blend_over_math() {
        let src = Color::rgba(255, 0, 0, 128);
        let dst = Color::BLUE;
        let out = Color::blend_over(src, dst);
        // out_a = 255; r = 255*128/255-ish -> 128, b = 255*127 -> 127.
        assert_eq!(out, Color::rgba(128, 0, 127, 255));

        // Transparent source leaves destination untouched.
        assert_eq!(Color::blend_over(Color::TRANSPARENT, dst), dst);
        // Opaque source replaces destination.
        assert_eq!(Color::blend_over(Color::RED, dst), Color::RED);
        // Blending onto transparent destination yields the source.
        assert_eq!(
            Color::blend_over(Color::rgba(10, 20, 30, 128), Color::TRANSPARENT),
            Color::rgba(10, 20, 30, 128)
        );
    }

    #[test]
    fn blend_over_two_half_transparent() {
        // Two 50% layers: out_a ~= 75% (192).
        let a = Color::rgba(255, 255, 255, 128);
        let b = Color::rgba(0, 0, 0, 128);
        let out = Color::blend_over(a, b);
        assert_eq!(out.a, 192);
        // r: (255*128*255 + 0) / (128*255 + 128*127 = 48896) = 8323200/48896 = 170.2 -> 170
        assert_eq!(out.r, 170);
        assert_eq!(out.b, 170);
    }

    #[test]
    fn blend_to_opaque_math() {
        let out = Color::blend_to_opaque(Color::rgba(255, 0, 0, 128), Color::WHITE);
        assert_eq!(out, Color::rgb(255, 127, 127));
        // Opaque and transparent fast paths.
        assert_eq!(
            Color::blend_to_opaque(Color::GREEN, Color::WHITE),
            Color::GREEN
        );
        assert_eq!(
            Color::blend_to_opaque(Color::TRANSPARENT, Color::WHITE),
            Color::WHITE
        );
    }

    #[test]
    fn modulate_math() {
        assert_eq!(
            Color::rgb(255, 128, 0).modulate(Color::rgb(255, 255, 255)),
            Color::rgb(255, 128, 0)
        );
        assert_eq!(
            Color::rgb(100, 200, 50).modulate(Color::rgb(128, 128, 128)),
            Color::rgb(50, 100, 25)
        );
    }
}
