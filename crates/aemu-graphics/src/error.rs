//! Error type for the graphics crate.

use thiserror::Error;

/// Errors produced by `aemu-graphics`.
#[derive(Debug, Error)]
pub enum GraphicsError {
    /// Width or height was zero or exceeded [`crate::MAX_DIMENSION`].
    #[error("invalid framebuffer dimensions {width}x{height} (must be 1..={max})", max = crate::MAX_DIMENSION)]
    InvalidDimensions {
        /// Requested width.
        width: u32,
        /// Requested height.
        height: u32,
    },
    /// A pixel buffer length did not match the expected size.
    #[error("RGBA buffer length {actual} does not match expected {expected} bytes")]
    DataLength {
        /// Expected byte length.
        expected: usize,
        /// Actual byte length.
        actual: usize,
    },
    /// A crop or thumbnail region was empty or out of bounds.
    #[error("empty or invalid region ({x},{y} {w}x{h})")]
    InvalidRegion {
        /// Region x.
        x: i32,
        /// Region y.
        y: i32,
        /// Region width.
        w: i32,
        /// Region height.
        h: i32,
    },
    /// PNG encoding failed.
    #[error("PNG encoding failed: {0}")]
    PngEncode(#[from] png::EncodingError),
    /// PNG decoding failed.
    #[error("PNG decoding failed: {0}")]
    PngDecode(#[from] png::DecodingError),
    /// Decoded image used a pixel format this crate cannot convert.
    #[error("unsupported image format: {0}")]
    UnsupportedFormat(&'static str),
    /// JPEG encoding failed.
    #[error("JPEG encoding failed: {0}")]
    JpegEncode(#[from] jpeg_encoder::EncodingError),
    /// A thumbnail/screenshot `max_dim` was zero.
    #[error("max_dim must be >= 1 (got {0})")]
    InvalidMaxDim(u32),
    /// JPEG quality was outside `1..=100`.
    #[error("JPEG quality {0} out of range (1..=100)")]
    InvalidJpegQuality(u8),
    /// Image dimensions do not fit the format's limits (JPEG uses 16-bit sizes).
    #[error("image dimensions {width}x{height} exceed format limits")]
    FormatDimensions {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
    },
}
