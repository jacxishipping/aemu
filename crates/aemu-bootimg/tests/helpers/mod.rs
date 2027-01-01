//! Synthetic image and cpio writers shared by integration tests.
//!
//! These mirror AOSP mkbootimg.py layout math so parser tests are true
//! round-trips against independently constructed bytes.

pub fn align_up(v: usize, page: usize) -> usize {
    v.div_ceil(page) * page
}

pub fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

pub fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

pub fn put_cstr(buf: &mut [u8], off: usize, field_len: usize, s: &str) {
    let b = s.as_bytes();
    assert!(b.len() < field_len, "string too long for field");
    buf[off..off + b.len()].copy_from_slice(b);
}

pub fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let target = align_up(buf.len(), align);
    buf.resize(target, 0);
}

pub struct BootSpec {
    pub version: u32,
    pub page_size: usize,
    pub kernel: Vec<u8>,
    pub ramdisk: Vec<u8>,
    pub cmdline: String,
    pub extra_cmdline: String,
    pub signature_size: u32,
    pub bootconfig_tail: Option<Vec<u8>>,
}

impl Default for BootSpec {
    fn default() -> Self {
        Self {
            version: 2,
            page_size: 2048,
            kernel: Vec::new(),
            ramdisk: Vec::new(),
            cmdline: String::new(),
            extra_cmdline: String::new(),
            signature_size: 0,
            bootconfig_tail: None,
        }
    }
}

/// Build a v2 boot image (header 1660 bytes on `page_size` page).
pub fn build_boot_v2(spec: &BootSpec) -> Vec<u8> {
    let page = spec.page_size;
    let mut buf = vec![0u8; 0x660];
    buf[0..8].copy_from_slice(b"ANDROID!");
    put_u32(&mut buf, 0x08, spec.kernel.len() as u32);
    put_u32(&mut buf, 0x10, spec.ramdisk.len() as u32);
    put_u32(&mut buf, 0x24, page as u32);
    put_u32(&mut buf, 0x28, 2);
    put_cstr(&mut buf, 0x40, 512, &spec.cmdline);
    put_cstr(&mut buf, 0x260, 1024, &spec.extra_cmdline);
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.kernel);
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.ramdisk);
    pad_to(&mut buf, page);
    buf
}

/// Build a v3/v4 boot image on the fixed 4096-byte page.
pub fn build_boot_v34(spec: &BootSpec) -> Vec<u8> {
    let page = 4096usize;
    let hdr_len = if spec.version >= 4 { 1584 } else { 1580 };
    let mut buf = vec![0u8; hdr_len];
    buf[0..8].copy_from_slice(b"ANDROID!");
    put_u32(&mut buf, 0x08, spec.kernel.len() as u32);
    put_u32(&mut buf, 0x0c, spec.ramdisk.len() as u32);
    put_u32(&mut buf, 0x14, hdr_len as u32);
    put_u32(&mut buf, 0x28, spec.version);
    put_cstr(&mut buf, 0x2c, 1536, &spec.cmdline);
    if spec.version >= 4 {
        put_u32(&mut buf, 0x62c, spec.signature_size);
    }
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.kernel);
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.ramdisk);
    if spec.version >= 4 && spec.signature_size > 0 {
        pad_to(&mut buf, page);
        buf.extend(std::iter::repeat_n(0x5Au8, spec.signature_size as usize));
    }
    pad_to(&mut buf, page);
    if let Some(tail) = &spec.bootconfig_tail {
        buf.extend_from_slice(tail);
    }
    buf
}

pub struct VendorSpec {
    pub version: u32,
    pub page_size: usize,
    pub cmdline: String,
    pub vendor_ramdisk: Vec<u8>,
    pub dtb: Vec<u8>,
    pub bootconfig: Option<Vec<u8>>,
}

impl Default for VendorSpec {
    fn default() -> Self {
        Self {
            version: 4,
            page_size: 4096,
            cmdline: String::new(),
            vendor_ramdisk: Vec::new(),
            dtb: Vec::new(),
            bootconfig: None,
        }
    }
}

/// Build a vendor_boot v3/v4 image (2112/2128-byte header, page-aligned).
pub fn build_vendor_boot(spec: &VendorSpec) -> Vec<u8> {
    let page = spec.page_size;
    let hdr_len = if spec.version >= 4 { 2128 } else { 2112 };
    let mut buf = vec![0u8; hdr_len];
    buf[0..8].copy_from_slice(b"VNDRBOOT");
    put_u32(&mut buf, 0x08, spec.version);
    put_u32(&mut buf, 0x0c, page as u32);
    put_u32(&mut buf, 0x10, 0x1000_8000);
    put_u32(&mut buf, 0x14, 0x1100_0000);
    put_u32(&mut buf, 0x18, spec.vendor_ramdisk.len() as u32);
    put_cstr(&mut buf, 0x1c, 2048, &spec.cmdline);
    put_u32(&mut buf, 0x81c, 0x1000_0100);
    put_cstr(&mut buf, 0x820, 16, "aemu");
    put_u32(&mut buf, 0x830, hdr_len as u32);
    put_u32(&mut buf, 0x834, spec.dtb.len() as u32);
    put_u64(&mut buf, 0x838, 0x11f0_0000);
    if spec.version >= 4 {
        let bc = spec.bootconfig.as_ref().map_or(0, |b| b.len());
        put_u32(&mut buf, 0x840, 0); // vendor_ramdisk_table_size
        put_u32(&mut buf, 0x844, 0); // vendor_ramdisk_table_entry_num
        put_u32(&mut buf, 0x848, 108); // vendor_ramdisk_table_entry_size (documented)
        put_u32(&mut buf, 0x84c, bc as u32);
    }
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.vendor_ramdisk);
    pad_to(&mut buf, page);
    buf.extend_from_slice(&spec.dtb);
    pad_to(&mut buf, page);
    if spec.version >= 4 {
        if let Some(bc) = &spec.bootconfig {
            buf.extend_from_slice(bc);
            pad_to(&mut buf, page);
        }
    }
    buf
}

fn newc_entry(out: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    let namesize = name.len() + 1;
    let hdr = format!(
        "070701{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}{:08X}",
        ino,
        mode,
        0, // uid
        0, // gid
        nlink,
        0,          // mtime
        data.len(), // filesize
        0,          // devmajor
        0,          // devminor
        0,          // rdevmajor
        0,          // rdevminor
        namesize,   // namesize
        0,          // check
    );
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    if mode != 0 {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
}

/// Build a minimal cpio newc archive containing one regular file, padded to 4.
pub fn newc_archive(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    newc_entry(&mut out, 1, 0o100644, 1, name, data);
    newc_entry(&mut out, 0, 0, 1, "TRAILER!!!", &[]);
    out
}
