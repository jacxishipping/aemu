//! Android boot image utilities for the AEMU native emulator.
//!
//! * [`bootimg`]: parse Android boot image v2/v3/v4 and vendor_boot v3/v4.
//! * [`ramdisk`]: gzip helpers and cpio newc initrd concatenation.
//! * [`bootconfig`]: Android bootconfig parse/render and cuttlefish-derived
//!   androidboot key generation.

pub mod bootconfig;
pub mod bootimg;
pub mod ramdisk;

pub use bootconfig::{
    MinimalAndroidConfig, bootconfig_checksum, minimal_android, parse_bootconfig, render_bootconfig,
};
pub use bootimg::{BootImage, BootImgError, VendorBoot};
pub use ramdisk::{RamdiskError, gzip_compress, gzip_decompress, is_gzip, merge_initrd};
