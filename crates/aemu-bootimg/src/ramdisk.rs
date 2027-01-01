//! Ramdisk helpers: gzip detection/compression and cpio newc initrd merging.

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use thiserror::Error;

/// Errors from ramdisk decompression/compression.
#[derive(Debug, Error)]
pub enum RamdiskError {
    /// gzip decompression failed.
    #[error("gzip decompress failed: {0}")]
    Decompress(String),
    /// gzip compression failed.
    #[error("gzip compress failed: {0}")]
    Compress(String),
}

/// Returns true when `bytes` start with the gzip magic `1f 8b`.
pub fn is_gzip(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b
}

/// Decompress a gzip stream.
pub fn gzip_decompress(bytes: &[u8]) -> Result<Vec<u8>, RamdiskError> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| RamdiskError::Decompress(e.to_string()))?;
    Ok(out)
}

/// Compress bytes into a gzip stream (default compression level).
pub fn gzip_compress(bytes: &[u8]) -> Result<Vec<u8>, RamdiskError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(bytes)
        .map_err(|e| RamdiskError::Compress(e.to_string()))?;
    encoder
        .finish()
        .map_err(|e| RamdiskError::Compress(e.to_string()))
}

/// Merge a base ramdisk and a vendor ramdisk into one initrd.
///
/// Each input may be gzip-compressed (detected by magic) or raw cpio newc;
/// gzip inputs are decompressed first. The base archive is padded with zero
/// bytes to a 4-byte boundary, then the vendor archive is appended, keeping
/// base first. The Linux initramfs unpacker accepts concatenated newc archives
/// when each ends with a `TRAILER!!!` record padded to 4 bytes, which is what
/// mkinitramfs/Android produce.
pub fn merge_initrd(base: &[u8], vendor: &[u8]) -> Result<Vec<u8>, RamdiskError> {
    let mut base = decompress_maybe(base)?;
    let vendor = decompress_maybe(vendor)?;
    let pad = (4 - base.len() % 4) % 4;
    base.extend(std::iter::repeat_n(0u8, pad));
    base.extend_from_slice(&vendor);
    Ok(base)
}

fn decompress_maybe(bytes: &[u8]) -> Result<Vec<u8>, RamdiskError> {
    if is_gzip(bytes) {
        gzip_decompress(bytes)
    } else {
        Ok(bytes.to_vec())
    }
}
