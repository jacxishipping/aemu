//! Android boot image and vendor_boot header parsing.
//!
//! Layouts follow AOSP `mkbootimg.py` / `bootimg.h` (verified against the
//! upstream sources):
//!
//! * boot v2: 1660-byte header on a 2048-byte page (page size is read from
//!   the header at 0x24). Kernel at `page_size`, ramdisk at the next page
//!   boundary, cmdline is `cmdline` (512 bytes at 0x40) followed by
//!   `extra_cmdline` (1024 bytes at 0x260).
//! * boot v3/v4: 1580-byte header (v4 adds `signature_size` at 0x62c, total
//!   1584) on a fixed 4096-byte page. Kernel at 4096, ramdisk at the next
//!   page, and for v4 a signature section of `signature_size` bytes (padded to
//!   whole pages) after the ramdisk. AOSP v4 boot images do **not** carry a
//!   bootconfig; it lives in vendor_boot v4. For convenience `BootImage::parse`
//!   picks up trailing data after the signature pages as `bootconfig` if the
//!   image has any (size-prefixed u32 or raw trailing bytes).
//! * vendor_boot v3: 2112-byte header; v4 = 2128 bytes adding
//!   `vendor_ramdisk_table_size`, `vendor_ramdisk_table_entry_num`,
//!   `vendor_ramdisk_table_entry_size`, `bootconfig_size` at 0x840..0x850.
//!   Sections after the page-aligned header: vendor ramdisk, dtb, (v4) vendor
//!   ramdisk table, (v4) bootconfig.

use thiserror::Error;

/// Number of bytes in the boot image magic.
pub const BOOT_MAGIC: &[u8; 8] = b"ANDROID!";
/// Number of bytes in the vendor_boot magic.
pub const VENDOR_BOOT_MAGIC: &[u8; 8] = b"VNDRBOOT";
/// Fixed page size for boot header v3/v4 images (AOSP).
pub const BOOT_V3_PAGE_SIZE: u32 = 4096;

/// Errors returned while parsing boot images.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BootImgError {
    /// Input is shorter than the header requires.
    #[error("boot image truncated: need {need} bytes, got {got}")]
    Truncated {
        /// Minimum required length.
        need: usize,
        /// Actual length.
        got: usize,
    },
    /// Magic string did not match.
    #[error("bad magic: expected {expected}, found {found:?}")]
    BadMagic {
        /// Expected magic string.
        expected: &'static str,
        /// First 8 bytes found.
        found: [u8; 8],
    },
    /// Header version is not supported.
    #[error("unsupported header version {version}")]
    UnsupportedVersion {
        /// Version found in the header.
        version: u32,
    },
    /// A declared section extends past the end of the input.
    #[error("section {name} out of bounds: offset {offset} + size {size} > len {len}")]
    OutOfBounds {
        /// Section name.
        name: &'static str,
        /// Byte offset of the section.
        offset: usize,
        /// Declared section length.
        size: usize,
        /// Total input length.
        len: usize,
    },
    /// Page size is zero or not a power of two.
    #[error("invalid page size {0}")]
    InvalidPageSize(u32),
}

/// Parsed Android boot image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootImage {
    /// Boot header version (2, 3 or 4).
    pub header_version: u32,
    /// Page size in bytes (2048 for v2 by default, 4096 for v3/v4).
    pub page_size: u32,
    /// Kernel image bytes.
    pub kernel: Vec<u8>,
    /// Ramdisk bytes, if `ramdisk_size` was non-zero.
    pub ramdisk: Option<Vec<u8>>,
    /// Bootconfig bytes if the image carries trailing bootconfig data.
    pub bootconfig: Option<Vec<u8>>,
    /// Kernel command line (NUL-terminated within its fixed field).
    pub cmdline: String,
    /// v4 signature size in bytes (0 for v2/v3 or unsigned v4).
    pub signature_size: u32,
}

/// Parsed vendor_boot image (v3/v4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorBoot {
    /// Header version (3 or 4).
    pub header_version: u32,
    /// Page size in bytes.
    pub page_size: u32,
    /// Vendor ramdisk section bytes.
    pub vendor_ramdisk: Vec<u8>,
    /// DTB bytes, if `dtb_size` was non-zero.
    pub dtb: Option<Vec<u8>>,
    /// Vendor bootconfig bytes (v4 only), if `bootconfig_size` was non-zero.
    pub vendor_bootconfig: Option<Vec<u8>>,
    /// Vendor command line.
    pub cmdline: String,
}

fn read_u32(data: &[u8], off: usize, len: usize) -> Result<u32, BootImgError> {
    data.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(BootImgError::Truncated {
            need: off + 4,
            got: len,
        })
}

fn align_up(value: usize, page: usize) -> usize {
    value.div_ceil(page).saturating_mul(page)
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end])
        .trim_end()
        .to_string()
}

fn section(
    data: &[u8],
    name: &'static str,
    offset: usize,
    size: usize,
) -> Result<Option<Vec<u8>>, BootImgError> {
    if size == 0 {
        return Ok(None);
    }
    let end = offset.checked_add(size).ok_or(BootImgError::OutOfBounds {
        name,
        offset,
        size,
        len: data.len(),
    })?;
    data.get(offset..end)
        .map(|s| Some(s.to_vec()))
        .ok_or(BootImgError::OutOfBounds {
            name,
            offset,
            size,
            len: data.len(),
        })
}

fn check_page_size(page: u32) -> Result<usize, BootImgError> {
    if page == 0 || !page.is_power_of_two() {
        return Err(BootImgError::InvalidPageSize(page));
    }
    Ok(page as usize)
}

impl BootImage {
    /// Parse an Android boot image (header versions 2, 3 and 4).
    pub fn parse(data: &[u8]) -> Result<Self, BootImgError> {
        if data.len() < 0x2c {
            return Err(BootImgError::Truncated {
                need: 0x2c,
                got: data.len(),
            });
        }
        check_magic(data, BOOT_MAGIC, "ANDROID!")?;
        let kernel_size = read_u32(data, 0x08, data.len())? as usize;
        let header_version = read_u32(data, 0x28, data.len())?;
        match header_version {
            2 => Self::parse_v2(data, kernel_size),
            3 | 4 => Self::parse_v3(data, header_version, kernel_size),
            version => Err(BootImgError::UnsupportedVersion { version }),
        }
    }

    fn parse_v2(data: &[u8], kernel_size: usize) -> Result<Self, BootImgError> {
        if data.len() < 0x660 {
            return Err(BootImgError::Truncated {
                need: 0x660,
                got: data.len(),
            });
        }
        let ramdisk_size = read_u32(data, 0x10, data.len())? as usize;
        let page_size = read_u32(data, 0x24, data.len())?;
        let page = check_page_size(page_size)?;
        let mut cmdline = cstr(&data[0x40..0x240]);
        let extra = cstr(&data[0x260..0x660]);
        if !extra.is_empty() {
            if !cmdline.is_empty() {
                cmdline.push(' ');
            }
            cmdline.push_str(&extra);
        }
        let kernel_off = page;
        let ramdisk_off = align_up(kernel_off + kernel_size, page);
        let kernel = section(data, "kernel", kernel_off, kernel_size)?.unwrap_or_default();
        let ramdisk = section(data, "ramdisk", ramdisk_off, ramdisk_size)?;
        Ok(Self {
            header_version: 2,
            page_size,
            kernel,
            ramdisk,
            bootconfig: None,
            cmdline,
            signature_size: 0,
        })
    }

    fn parse_v3(
        data: &[u8],
        header_version: u32,
        kernel_size: usize,
    ) -> Result<Self, BootImgError> {
        let need = if header_version >= 4 { 1584 } else { 1580 };
        if data.len() < need {
            return Err(BootImgError::Truncated {
                need,
                got: data.len(),
            });
        }
        let ramdisk_size = read_u32(data, 0x0c, data.len())? as usize;
        let header_size = read_u32(data, 0x14, data.len())?;
        if header_size as usize > BOOT_V3_PAGE_SIZE as usize {
            return Err(BootImgError::InvalidPageSize(header_size));
        }
        let signature_size = if header_version >= 4 {
            read_u32(data, 0x62c, data.len())?
        } else {
            0
        };
        let page = BOOT_V3_PAGE_SIZE as usize;
        let cmdline = cstr(&data[0x2c..0x62c]);
        let kernel_off = page;
        let ramdisk_off = align_up(kernel_off + kernel_size, page);
        let sig_off = align_up(ramdisk_off + ramdisk_size, page);
        let bootconfig_off = align_up(sig_off + signature_size as usize, page);
        let kernel = section(data, "kernel", kernel_off, kernel_size)?.unwrap_or_default();
        let ramdisk = section(data, "ramdisk", ramdisk_off, ramdisk_size)?;
        let bootconfig = if data.len() > bootconfig_off {
            let tail = &data[bootconfig_off..];
            let trimmed_end = tail.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            if trimmed_end >= 4 {
                let declared = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as usize;
                if declared > 0 && declared + 4 == trimmed_end {
                    Some(tail[4..4 + declared].to_vec())
                } else {
                    Some(tail[..trimmed_end].to_vec())
                }
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            header_version,
            page_size: BOOT_V3_PAGE_SIZE,
            kernel,
            ramdisk,
            bootconfig,
            cmdline,
            signature_size,
        })
    }
}

impl VendorBoot {
    /// Parse a vendor_boot image (header versions 3 and 4).
    pub fn parse(data: &[u8]) -> Result<Self, BootImgError> {
        if data.len() < 8 {
            return Err(BootImgError::Truncated {
                need: 8,
                got: data.len(),
            });
        }
        check_magic(data, VENDOR_BOOT_MAGIC, "VNDRBOOT")?;
        if data.len() < 0x28 {
            return Err(BootImgError::Truncated {
                need: 0x28,
                got: data.len(),
            });
        }
        let header_version = read_u32(data, 0x08, data.len())?;
        match header_version {
            3 | 4 => {}
            version => return Err(BootImgError::UnsupportedVersion { version }),
        }
        let need = if header_version >= 4 { 2128 } else { 2112 };
        if data.len() < need {
            return Err(BootImgError::Truncated {
                need,
                got: data.len(),
            });
        }
        let page_size = read_u32(data, 0x0c, data.len())?;
        let page = check_page_size(page_size)?;
        let vendor_ramdisk_size = read_u32(data, 0x18, data.len())? as usize;
        let cmdline = cstr(&data[0x1c..0x81c]);
        let dtb_size = read_u32(data, 0x834, data.len())? as usize;
        let (table_size, bootconfig_size) = if header_version >= 4 {
            (
                read_u32(data, 0x840, data.len())? as usize,
                read_u32(data, 0x84c, data.len())? as usize,
            )
        } else {
            (0, 0)
        };
        let header_size = read_u32(data, 0x830, data.len())? as usize;
        let header_bytes = if header_size >= need {
            header_size
        } else {
            need
        };
        let ramdisk_off = align_up(header_bytes, page);
        let dtb_off = align_up(ramdisk_off + vendor_ramdisk_size, page);
        let table_off = align_up(dtb_off + dtb_size, page);
        let bootconfig_off = align_up(table_off + table_size, page);
        let vendor_ramdisk =
            section(data, "vendor_ramdisk", ramdisk_off, vendor_ramdisk_size)?.unwrap_or_default();
        let dtb = section(data, "dtb", dtb_off, dtb_size)?;
        let vendor_bootconfig =
            section(data, "vendor_bootconfig", bootconfig_off, bootconfig_size)?;
        Ok(Self {
            header_version,
            page_size,
            vendor_ramdisk,
            dtb,
            vendor_bootconfig,
            cmdline,
        })
    }
}

fn check_magic(data: &[u8], expected: &[u8; 8], name: &'static str) -> Result<(), BootImgError> {
    if &data[..8] != expected {
        let mut found = [0u8; 8];
        found.copy_from_slice(&data[..8]);
        return Err(BootImgError::BadMagic {
            expected: name,
            found,
        });
    }
    Ok(())
}
