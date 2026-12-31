//! # aemu-graphics
//!
//! A pure-software, CPU-only graphics crate for the Android emulator: no GPU, no OpenGL,
//! no `unsafe`. Everything is deterministic safe Rust.
//!
//! ## What is inside
//!
//! * [`color::Color`] — RGBA8 color with `over`/`blend_to_opaque` blending math.
//! * [`framebuffer::Framebuffer`] — RGBA8888 pixel buffer with fill, pixel access,
//!   rectangle fill, blitting (with/without alpha), bilinear [`resize`](framebuffer::Framebuffer::resize),
//!   [`crop`](framebuffer::Framebuffer::crop), damage tracking, cached pre-scaled
//!   [`Thumbnail`](framebuffer::Thumbnail), and PNG/JPEG encoding.
//! * [`texture::Texture`] — RGBA8888 texture with nearest/bilinear sampling and
//!   clamp/repeat/mirror wrap modes.
//! * [`raster::SoftwareRasterizer`] — clears color/depth, fills rectangles, draws lines
//!   and triangles (top-left fill rule, affine or perspective-correct UV/z/color
//!   interpolation, vertex-color gradients, texture modulation, alpha blending, optional
//!   depth test, viewport + scissor clipping, rayon row parallelization for large draws
//!   with deterministic output).
//! * [`display::FrameStream`] / [`display::DisplaySurface`] — lock-light latest-frame
//!   store exposing cheap `Arc` snapshots with a sequence number, and conversion to
//!   [`aemu_core::Screenshot`].
//! * [`demo`] and the `bench` example — a deterministic procedural scene and CPU
//!   frame-rate benchmark.
//!
//! ## Conventions
//!
//! * Origin is the top-left pixel, +x right, +y down.
//! * Pixels are sampled at centers `(x + 0.5, y + 0.5)`.
//! * Integer rectangles follow the top-left fill rule: `x <= px < x + w`,
//!   `y <= py < y + h`.
//! * Depth `z` is in `0..=1`, smaller is nearer; the depth test is a strict "less than"
//!   compare against a buffer cleared to `1.0`.
//! * Colors are straight (non-premultiplied) alpha. Blending is "source over opaque
//!   destination", so the destination alpha is treated as 255 and stored as 255.
//! * [`aemu_core::Rect`] uses exclusive `right`/`bottom` edges.
//! * `ImageFormat::Jpeg` encoding ignores alpha and encodes RGB as-is.
//!
//! ## Example
//!
//! ```
//! use aemu_graphics::{Color, Framebuffer, ImageFormat};
//!
//! let mut fb = Framebuffer::new(64, 64).unwrap();
//! fb.fill(Color::rgb(20, 20, 30));
//! fb.fill_rect(10, 10, 20, 10, Color::rgb(255, 0, 0));
//! let png = fb.encode(ImageFormat::Png).unwrap();
//! assert_eq!(&png.data[..8], b"\x89PNG\r\n\x1a\n");
//! assert_eq!((png.width, png.height), (64, 64));
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod color;
pub mod demo;
pub mod display;
pub mod encode;
pub mod error;
pub mod framebuffer;
pub mod raster;
pub mod texture;

pub use color::Color;
pub use display::{DisplaySurface, Frame, FrameStream};
pub use encode::{decode_png, encode_rgba, encode_rgba_jpeg, encode_rgba_png};
pub use error::GraphicsError;
pub use framebuffer::{
    DAMAGE_MERGE_THRESHOLD, DEFAULT_JPEG_QUALITY, DamageTracker, EncodedImage, Framebuffer,
    MAX_DIMENSION, Thumbnail,
};
pub use raster::{RasterStats, SoftwareRasterizer, Vertex, ndc_to_screen};
pub use texture::{FilterMode, Texture, WrapMode};

// Re-export the `aemu-core` type this crate converts to so callers do not need to add a
// direct dependency for the common case.
pub use aemu_core::{ImageFormat, Rect, Screenshot};
