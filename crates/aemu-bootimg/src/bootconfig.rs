//! Android bootconfig parsing, rendering, and cuttlefish-derived androidboot keys.
//!
//! Format (Linux `tools/bootconfig` / `init/main.c`): plain lines
//! `key = value` or `key`, optionally double-quoted values. When embedded in an
//! initrd the config is followed by a 4-byte-aligned padding and the footer
//! `[u32 size][u32 checksum]["#BOOTCONFIG\n"]` (12 bytes), where `size` is the
//! padded length of the config data and `checksum` is the wrapping 32-bit sum
//! of the padded config bytes (text + zero padding, per
//! `xbc_calc_checksum` / `get_boot_config_from_initrd` in upstream Linux).
//!
//! Limitation: nested keys (`name { ... }`) are not supported; they are
//! flattened only if written as dotted keys.

use std::collections::BTreeMap;

/// Bootconfig footer magic.
pub const BOOTCONFIG_MAGIC: &[u8; 12] = b"#BOOTCONFIG\n";
/// Footer length: size + checksum + magic.
pub const BOOTCONFIG_FOOTER_SIZE: usize = 16 + BOOTCONFIG_MAGIC.len();

/// Returns the bootconfig footer magic.
pub fn bootconfig_magic() -> &'static [u8; 12] {
    BOOTCONFIG_MAGIC
}

/// Compute the bootconfig checksum: wrapping 32-bit byte sum of `data`.
pub fn bootconfig_checksum(data: &[u8]) -> u32 {
    data.iter().fold(0u32, |acc, &b| acc.wrapping_add(b as u32))
}

/// Parse bootconfig bytes into a map.
///
/// If the bytes end with the `#BOOTCONFIG\n` footer, the footer and its
/// preceding zero padding are stripped before parsing. Checksum validity is
/// not enforced here; use [`parse_bootconfig_checked`] to reject a bad footer.
pub fn parse_bootconfig(bytes: &[u8]) -> BTreeMap<String, String> {
    let (text, _footer) = strip_footer(bytes);
    parse_text(text)
}

/// Like [`parse_bootconfig`] but verifies the footer checksum when a footer is
/// present. Returns `Err` on checksum mismatch.
pub fn parse_bootconfig_checked(bytes: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let (text, footer) = strip_footer(bytes);
    if let Some((padded, csum)) = footer {
        let computed = bootconfig_checksum(padded);
        if computed != csum {
            return Err(format!(
                "bootconfig checksum mismatch: stored {csum:#x}, computed {computed:#x}"
            ));
        }
    }
    Ok(parse_text(text))
}

/// Strip a `#BOOTCONFIG\n` footer if present. The magic may be followed by up
/// to 3 alignment bytes taking it to the end of the initrd.
///
/// Returns the config text (without zero padding) and, when a footer is
/// present, the checksummed padded data plus the stored checksum.
fn strip_footer(bytes: &[u8]) -> (&[u8], Option<(&[u8], u32)>) {
    if bytes.len() < BOOTCONFIG_FOOTER_SIZE {
        return (bytes, None);
    }
    let magic = BOOTCONFIG_MAGIC;
    let max_extra = 3usize.min(bytes.len() - BOOTCONFIG_FOOTER_SIZE);
    let mut magic_pos = None;
    for extra in 0..=max_extra {
        let end = bytes.len() - extra;
        let start = end - magic.len();
        if &bytes[start..end] == magic {
            magic_pos = Some(start);
            break;
        }
    }
    let Some(magic_pos) = magic_pos else {
        return (bytes, None);
    };
    if magic_pos < 8 {
        return (bytes, None);
    }
    let hdr = magic_pos - 8;
    let size =
        u32::from_le_bytes([bytes[hdr], bytes[hdr + 1], bytes[hdr + 2], bytes[hdr + 3]]) as usize;
    let csum = u32::from_le_bytes([
        bytes[hdr + 4],
        bytes[hdr + 5],
        bytes[hdr + 6],
        bytes[hdr + 7],
    ]);
    if size > hdr {
        return (bytes, None);
    }
    let padded = &bytes[hdr - size..hdr];
    let end = padded.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    (&bytes[hdr - size..hdr - size + end], Some((padded, csum)))
}

fn parse_text(text_bytes: &[u8]) -> BTreeMap<String, String> {
    let text = String::from_utf8_lossy(text_bytes);
    let mut map = BTreeMap::new();
    for raw_line in text.split('\n') {
        let line = raw_line.trim_end_matches('\0').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((k, v)) => (k.trim(), unquote(v.trim())),
            None => (line, String::new()),
        };
        if !key.is_empty() {
            map.insert(key.to_string(), value);
        }
    }
    map
}

fn unquote(value: &str) -> String {
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        value.to_string()
    }
}

fn quote_if_needed(value: &str) -> String {
    let needs = value.is_empty()
        || value.starts_with(' ')
        || value.ends_with(' ')
        || value.contains(['\n', '\t', '"', '\\']);
    if !needs {
        return value.to_string();
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Render a map as bootconfig bytes: `key = value\n` lines, zero-padded to a
/// 4-byte boundary, followed by the `[size][checksum]["#BOOTCONFIG\n"]` footer.
pub fn render_bootconfig(map: &BTreeMap<String, String>) -> Vec<u8> {
    let mut text = Vec::new();
    for (k, v) in map {
        text.extend_from_slice(k.as_bytes());
        text.extend_from_slice(b" = ");
        text.extend_from_slice(quote_if_needed(v).as_bytes());
        text.push(b'\n');
    }
    render_bootconfig_text(&text)
}

/// Wrap already-formatted bootconfig text with padding and the footer.
pub fn render_bootconfig_text(text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    while out.len() % 4 != 0 {
        out.push(0);
    }
    let size = out.len() as u32;
    let csum = bootconfig_checksum(&out);
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&csum.to_le_bytes());
    out.extend_from_slice(BOOTCONFIG_MAGIC);
    out
}

/// Inputs for [`minimal_android`], derived from cuttlefish's bootconfig args
/// (docs/phase2-boot-notes.md section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimalAndroidConfig {
    /// `androidboot.hardware` (cuttlefish uses `cutf_cvm`; AEMU can use `aemu`).
    pub hardware: String,
    /// Console device for `androidboot.console` (default `ttyS0`).
    pub console: String,
    /// Whether to set `androidboot.serialconsole=1`.
    pub serialconsole: bool,
    /// `androidboot.hardware.gralloc` (default `minigbm`).
    pub gralloc: String,
    /// `androidboot.hardware.hwcomposer` (default `drm_hwcomposer`).
    pub hwcomposer: String,
    /// `androidboot.hardware.egl` (default `angle`).
    pub egl: String,
    /// `androidboot.hardware.vulkan` (default `lvp`).
    pub vulkan: String,
    /// `androidboot.opengles.version` (default `196609`, i.e. GLES 3.2).
    pub opengles_version: u32,
    /// When set, adds `androidboot.adbd.tcp.port=<port>` and
    /// `androidboot.adbd.tcp.listen_backlog=4`-free minimal forwarding key.
    pub adb_tcp_port: Option<u16>,
    /// Optional `androidboot.serialno`.
    pub serialno: Option<String>,
    /// Optional VMM name: adds `androidboot.hypervisor.version=cf-<vmm>`,
    /// `androidboot.hypervisor.vm.supported=1`,
    /// `androidboot.hypervisor.protected_vm.supported=0`.
    pub vmm: Option<String>,
    /// Optional `androidboot.fstab_suffix`.
    pub fstab_suffix: Option<String>,
    /// Optional `androidboot.hw_timeout_multiplier`.
    pub hw_timeout_multiplier: Option<u32>,
}

impl Default for MinimalAndroidConfig {
    fn default() -> Self {
        Self {
            hardware: "cutf_cvm".to_string(),
            console: "ttyS0".to_string(),
            serialconsole: true,
            gralloc: "minigbm".to_string(),
            hwcomposer: "drm_hwcomposer".to_string(),
            egl: "angle".to_string(),
            vulkan: "lvp".to_string(),
            opengles_version: 196609,
            adb_tcp_port: None,
            serialno: None,
            vmm: None,
            fstab_suffix: None,
            hw_timeout_multiplier: None,
        }
    }
}

/// Build the minimal `androidboot.*` key set for booting an Android GKI image.
pub fn minimal_android(cfg: MinimalAndroidConfig) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut put = |k: &str, v: &str| {
        map.insert(k.to_string(), v.to_string());
    };
    put("androidboot.hardware", &cfg.hardware);
    put("androidboot.console", &cfg.console);
    put(
        "androidboot.serialconsole",
        if cfg.serialconsole { "1" } else { "0" },
    );
    put("androidboot.hardware.gralloc", &cfg.gralloc);
    put("androidboot.hardware.hwcomposer", &cfg.hwcomposer);
    put("androidboot.hardware.hwcomposer.display_finder_mode", "drm");
    put("androidboot.hardware.egl", &cfg.egl);
    put("androidboot.hardware.vulkan", &cfg.vulkan);
    put(
        "androidboot.opengles.version",
        &cfg.opengles_version.to_string(),
    );
    if let Some(vmm) = &cfg.vmm {
        put("androidboot.hypervisor.version", &format!("cf-{vmm}"));
        put("androidboot.hypervisor.vm.supported", "1");
        put("androidboot.hypervisor.protected_vm.supported", "0");
    }
    if let Some(port) = cfg.adb_tcp_port {
        put("androidboot.adbd.tcp.port", &port.to_string());
    }
    if let Some(serial) = &cfg.serialno {
        put("androidboot.serialno", serial);
    }
    if let Some(suffix) = &cfg.fstab_suffix {
        put("androidboot.fstab_suffix", suffix);
    }
    if let Some(mult) = cfg.hw_timeout_multiplier {
        put("androidboot.hw_timeout_multiplier", &mult.to_string());
    }
    map
}
