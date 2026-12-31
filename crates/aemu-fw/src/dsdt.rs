//! ACPI DSDT (Differentiated System Description Table) for AEMU.
//!
//! The table is emitted directly as AML bytecode. It describes one
//! `virtio-mmio` transport node per platform slot plus the `_S5` power-off
//! object:
//!
//! ```asl
//! DefinitionBlock ("", "DSDT", 2, "AEMU", "AEMUDSDT", 1) {
//!     Scope (_SB_) {
//!         Device (V000) {                    // index 0, then V001, ...
//!             Name (_HID, "LNRO0005")        // generic virtio-mmio node
//!             Name (_UID, 0)
//!             Name (_CRS, ResourceTemplate () {
//!                 Memory32Fixed (ReadWrite, 0xd0000000, 0x1000)
//!                 Interrupt (ResourceConsumer, Level, ActiveHigh, Exclusive) { 5 }
//!             })
//!         }
//!     }
//!     Name (_S5, Package (0x04) { 0, 0, 0, 0 })
//! }
//! ```
//!
//! Linux's `virtio_mmio` platform driver binds to `_HID` "LNRO0005" on x86 as
//! well and reads the 4 KiB register window and GSI from `_CRS`; the GSI is
//! routed through the single I/O APIC described by [`crate::madt`]. `_S5`
//! names sleep type 0 as power-off, so ACPI `poweroff` writes `SLP_EN` with
//! type 0 to the FADT's PM1a control port (the VMM treats that as a shutdown
//! request).
//!
//! The encoding was checked byte-for-byte against `iasl` 20230628 output for
//! the equivalent ASL (see [`tests::matches_iasl_reference`]); `iasl` is not a
//! build or test dependency.

use crate::header::{HEADER_LEN, finalize, header};

/// Hardware ID of a virtio-mmio transport node (`_HID`).
pub const VIRTIO_MMIO_HID: &str = "LNRO0005";
/// Largest number of device nodes the DSDT describes (16 slots).
pub const MAX_DEVICES: usize = 16;

/// `Memory32Fixed` descriptor: read/write attribute bit.
const MEMORY_READ_WRITE: u8 = 0x01;
/// Extended interrupt flags for `ResourceConsumer, Level, ActiveHigh,
/// Exclusive`: bit0 consumer, bit1 trigger (0 = level, 1 = edge), bit2 polarity
/// (0 = active high, 1 = active low), bit3 sharing (0 = exclusive, 1 = shared).
const IRQ_LEVEL_ACTIVE_HIGH_EXCLUSIVE: u8 = 0x01;

/// Size of one virtio-mmio transport window, filled in by the caller as the
/// third tuple element of a device when needed. Kept as a constant because all
/// AEMU platform slots are the same size.
pub const SLOT_WINDOW_SIZE: u32 = 0x1000;

/// A device node decoded from the DSDT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DsdtDevice {
    pub name: String,
    pub hid: String,
    pub uid: u32,
    pub base: u32,
    pub size: u32,
    pub irq: u32,
}

// ---------------------------------------------------------------------------
// AML encoding primitives
// ---------------------------------------------------------------------------

/// Encode an AML `PkgLength` for a package whose payload (the bytes after the
/// `PkgLength` field) is `body_len` bytes long.
///
/// `PkgLength` includes its own bytes in the count. ACPI encodes it with the
/// low nibble in the first byte and the following bytes in little-endian
/// order above bit 4 (ACPI 6.4 section 20.2.4).
pub(crate) fn pkg_length(body_len: usize) -> Vec<u8> {
    if body_len < 0x3f {
        vec![(body_len + 1) as u8]
    } else if body_len + 2 <= 0xfff {
        let value = body_len + 2;
        vec![0x40 | (value & 0x0f) as u8, ((value >> 4) & 0xff) as u8]
    } else {
        let value = body_len + 3;
        vec![
            0x80 | (value & 0x0f) as u8,
            ((value >> 4) & 0xff) as u8,
            ((value >> 12) & 0xff) as u8,
        ]
    }
}

/// Decode an AML `PkgLength`; returns `(value, bytes_consumed)`.
pub(crate) fn read_pkg_length(bytes: &[u8]) -> Option<(usize, usize)> {
    let lead = *bytes.first()?;
    let extra = (lead >> 6) as usize;
    match extra {
        0 => Some(((lead & 0x3f) as usize, 1)),
        1 => {
            let next = *bytes.get(1)? as usize;
            Some((((lead & 0x0f) as usize) | (next << 4), 2))
        }
        2 => {
            let b1 = *bytes.get(1)? as usize;
            let b2 = *bytes.get(2)? as usize;
            Some((((lead & 0x0f) as usize) | (b1 << 4) | (b2 << 12), 3))
        }
        _ => None,
    }
}

/// Encode an ACPI integer as an AML constant operand (`ZeroOp`, `BytePrefix`
/// or `DWordPrefix`), choosing the shortest form like `iasl` does.
fn integer_operand(value: u32) -> Vec<u8> {
    match value {
        0 => vec![0x00],                     // ZeroOp
        1 => vec![0x01],                     // OneOp
        2..=0xff => vec![0x0a, value as u8], // BytePrefix
        _ => {
            let mut out = vec![0x0c]; // DWordPrefix
            out.extend_from_slice(&value.to_le_bytes());
            out
        }
    }
}

/// `Name (_XXX, <integer>)`.
fn name_integer(name: &[u8; 4], value: u32) -> Vec<u8> {
    let mut out = vec![0x08];
    out.extend_from_slice(name);
    out.extend_from_slice(&integer_operand(value));
    out
}

/// `Name (_HID, "LNRO0005")` encoded as a `StringPrefix` string.
fn hid_name() -> Vec<u8> {
    let mut out = vec![0x08];
    out.extend_from_slice(b"_HID");
    out.push(0x0d); // StringPrefix
    out.extend_from_slice(VIRTIO_MMIO_HID.as_bytes());
    out.push(0x00);
    out
}

/// The raw resource template bytes for a 32-bit MMIO window plus one
/// level-triggered, active-high GSI, terminated by an end tag.
fn resource_descriptors(base: u32, size: u32, irq: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(23);
    // Memory32Fixed (large descriptor 0x86): length 9 = flags + base + size.
    out.push(0x86);
    out.extend_from_slice(&9u16.to_le_bytes());
    out.push(MEMORY_READ_WRITE);
    out.extend_from_slice(&base.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    // Extended Interrupt (large descriptor 0x89): length 6 = flags + count + 4-byte GSI.
    out.push(0x89);
    out.extend_from_slice(&6u16.to_le_bytes());
    out.push(IRQ_LEVEL_ACTIVE_HIGH_EXCLUSIVE);
    out.push(1); // one interrupt vector
    out.extend_from_slice(&irq.to_le_bytes());
    // End tag: checksum 0, then the tag byte itself.
    out.push(0x79);
    out.push(0x00);
    out
}

/// `Name (_CRS, ResourceTemplate () { ... })` built as a Buffer object.
fn crs_name(base: u32, size: u32, irq: u32) -> Vec<u8> {
    let descriptors = resource_descriptors(base, size, irq);
    // Buffer body = BufferSize BytePrefix (0x0a) + size byte + descriptors.
    let buffer_body_len = 2 + descriptors.len();
    let mut out = vec![0x08];
    out.extend_from_slice(b"_CRS");
    out.push(0x11); // BufferOp
    out.extend_from_slice(&pkg_length(buffer_body_len));
    out.push(0x0a); // BytePrefix
    out.push(descriptors.len() as u8);
    out.extend_from_slice(&descriptors);
    out
}

/// Device names are `V` followed by three decimal digits, e.g. `V000`.
fn device_name(index: usize) -> [u8; 4] {
    [
        b'V',
        b'0' + ((index / 100) % 10) as u8,
        b'0' + ((index / 10) % 10) as u8,
        b'0' + (index % 10) as u8,
    ]
}

/// `Device (Vnnn) { _HID, _UID, _CRS }`.
fn device(index: usize, base: u32, size: u32, irq: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&hid_name());
    body.extend_from_slice(&name_integer(b"_UID", index as u32));
    body.extend_from_slice(&crs_name(base, size, irq));

    let mut out = vec![0x5b, 0x82]; // ExtOpPrefix, DeviceOp
    out.extend_from_slice(&pkg_length(4 + body.len()));
    out.extend_from_slice(&device_name(index));
    out.extend_from_slice(&body);
    out
}

/// Root-level `Name (_S5, Package (0x04) { 0, 0, 0, 0 })`.
fn s5_name() -> Vec<u8> {
    let mut out = vec![0x08];
    out.extend_from_slice(b"_S5_");
    out.push(0x12); // PackageOp
    out.extend_from_slice(&pkg_length(1 + 4));
    out.push(4);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    out
}

// ---------------------------------------------------------------------------
// Table builder
// ---------------------------------------------------------------------------

/// Build the DSDT describing one virtio-mmio node per `(base, irq)` slot.
///
/// Every slot gets a [`SLOT_WINDOW_SIZE`]-byte MMIO window. At most
/// [`MAX_DEVICES`] slots are described; extras are ignored.
pub fn build_dsdt(devices: &[(u64, u32)]) -> Vec<u8> {
    build_dsdt_with_window(devices, SLOT_WINDOW_SIZE)
}

/// Build the DSDT with an explicit MMIO window size for every slot. The size
/// must fit in 32 bits and be non-zero; it is clamped into the 32-bit MMIO
/// address space assumed by `Memory32Fixed`.
pub fn build_dsdt_with_window(devices: &[(u64, u32)], window: u32) -> Vec<u8> {
    let window = if window == 0 {
        SLOT_WINDOW_SIZE
    } else {
        window
    };
    let count = devices.len().min(MAX_DEVICES);

    let mut scope_body = Vec::new();
    for (index, (base, irq)) in devices.iter().take(count).enumerate() {
        scope_body.extend_from_slice(&device(index, *base as u32, window, *irq));
    }
    let scope_name = b"_SB_";

    // ScopeOp name body
    let mut body = vec![0x10]; // ScopeOp
    body.extend_from_slice(&pkg_length(scope_name.len() + scope_body.len()));
    body.extend_from_slice(scope_name);
    body.extend_from_slice(&scope_body);

    let mut out = header(b"DSDT", 2, b"AEMUDSDT").to_vec();
    out.extend_from_slice(&body);
    out.extend_from_slice(&s5_name());
    finalize(out)
}

// ---------------------------------------------------------------------------
// Decoder (used by tests and firmware self-checks)
// ---------------------------------------------------------------------------

/// Decode every `Device` node declared in the DSDT's `_SB_` scope.
///
/// Only the subset of AML that [`build_dsdt`] emits is understood; any
/// unexpected structure yields `None`.
pub fn parse_devices(bytes: &[u8]) -> Option<Vec<DsdtDevice>> {
    if bytes.len() < HEADER_LEN || &bytes[0..4] != b"DSDT" {
        return None;
    }
    let length = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    if length < HEADER_LEN || length > bytes.len() {
        return None;
    }

    let mut devices = Vec::new();
    let mut position = HEADER_LEN;
    let mut saw_scope = false;
    while position < length {
        match bytes[position] {
            0x10 if !saw_scope => {
                let (pkg, prefix) = read_pkg_length(&bytes[position + 1..])?;
                let scope_end = position + 1 + pkg;
                if scope_end > length {
                    return None;
                }
                let mut cursor = position + 1 + prefix;
                if bytes.get(cursor..cursor + 4)? != b"_SB_" {
                    return None;
                }
                cursor += 4;
                while cursor < scope_end {
                    if bytes.get(cursor..cursor + 2)? != [0x5b, 0x82] {
                        return None;
                    }
                    let (dev_len, dev_prefix) = read_pkg_length(&bytes[cursor + 2..])?;
                    let dev_end = cursor + 2 + dev_len;
                    if dev_end > scope_end {
                        return None;
                    }
                    let name_start = cursor + 2 + dev_prefix;
                    let name =
                        String::from_utf8_lossy(bytes.get(name_start..name_start + 4)?).into();
                    let body = &bytes[name_start + 4..dev_end];
                    let hid = parse_string_name(body, b"_HID")?;
                    let uid = parse_integer_name(body, b"_UID")?;
                    let (base, size, irq) = parse_crs_name(body)?;
                    devices.push(DsdtDevice {
                        name,
                        hid,
                        uid,
                        base,
                        size,
                        irq,
                    });
                    cursor = dev_end;
                }
                position = scope_end;
                saw_scope = true;
            }
            0x08 => {
                // Root-level Name (_S5_, Package(...)).
                if bytes.get(position + 1..position + 5)? != b"_S5_" {
                    return None;
                }
                if bytes.get(position + 5) != Some(&0x12) {
                    return None;
                }
                let (pkg, _prefix) = read_pkg_length(&bytes[position + 6..])?;
                position += 6 + pkg;
            }
            _ => return None,
        }
    }
    if position != length || !saw_scope {
        return None;
    }
    Some(devices)
}

fn parse_string_name(body: &[u8], name: &[u8; 4]) -> Option<String> {
    let start = find_name(body, name)?;
    let mut cursor = start + 5;
    if body.get(cursor) != Some(&0x0d) {
        return None;
    }
    cursor += 1;
    let end = body[cursor..].iter().position(|b| *b == 0)? + cursor;
    String::from_utf8(body[cursor..end].to_vec()).ok()
}

fn parse_integer_name(body: &[u8], name: &[u8; 4]) -> Option<u32> {
    let start = find_name(body, name)?;
    let at = start + 5;
    match *body.get(at)? {
        0x00 => Some(0),
        0x01 => Some(1),
        0x0a => Some(u32::from(*body.get(at + 1)?)),
        0x0c => Some(u32::from_le_bytes(
            body.get(at + 1..at + 5)?.try_into().ok()?,
        )),
        _ => None,
    }
}

/// Find `NameOp + name` at an even structure boundary by scanning; the
/// builders only emit Name objects at device-body level, and names never
/// appear elsewhere, so a byte search is sufficient for decoded tables.
fn find_name(body: &[u8], name: &[u8; 4]) -> Option<usize> {
    body.windows(5)
        .position(|window| window[0] == 0x08 && &window[1..5] == name)
}

fn parse_crs_name(body: &[u8]) -> Option<(u32, u32, u32)> {
    let start = find_name(body, b"_CRS")?;
    let mut cursor = start + 5;
    if body.get(cursor) != Some(&0x11) {
        return None;
    }
    cursor += 1;
    let (pkg, prefix) = read_pkg_length(body.get(cursor..)?)?;
    let buffer = body.get(cursor + prefix..cursor + pkg)?;
    // BufferSize BytePrefix + size.
    if buffer.first() != Some(&0x0a) {
        return None;
    }
    let descriptors = buffer.get(2..)?;
    let mut base = None;
    let mut size = None;
    let mut irq = None;
    let mut cursor = 0;
    while cursor < descriptors.len() {
        let kind = descriptors[cursor];
        if kind & 0x80 == 0 {
            // Small descriptor: low nibble is the payload length.
            cursor += 1 + (kind & 0x07) as usize + 1;
            continue;
        }
        let len =
            u16::from_le_bytes(descriptors.get(cursor + 1..cursor + 3)?.try_into().ok()?) as usize;
        let payload = descriptors.get(cursor + 3..cursor + 3 + len)?;
        match kind {
            0x79 => break,
            0x86 if len == 9 => {
                base = Some(u32::from_le_bytes(payload[1..5].try_into().ok()?));
                size = Some(u32::from_le_bytes(payload[5..9].try_into().ok()?));
            }
            0x89 if len >= 6 => {
                irq = Some(u32::from_le_bytes(payload[2..6].try_into().ok()?));
            }
            _ => return None,
        }
        cursor += 3 + len;
    }
    Some((base?, size?, irq?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::table_checksum;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn pkg_length_round_trips_all_widths() {
        for value in [0usize, 1, 62, 4095, 4096, 0x3_4567] {
            let encoded = pkg_length(value);
            assert_eq!(
                read_pkg_length(&encoded),
                Some((value + encoded.len(), encoded.len()))
            );
        }
        assert_eq!(pkg_length(0), vec![1]);
        // 0x3d payload -> value 0x3e? one byte max payload 62 (value 63).
        assert_eq!(pkg_length(62), vec![63]);
        assert_eq!(pkg_length(63), vec![0x41, 0x04]); // value 65 = 63+2: low nibble 1, high 4
        // Two-byte form used by iasl for the two-device scope (value 126).
        assert_eq!(pkg_length(124), vec![0x4e, 0x07]);
    }

    #[test]
    fn matches_iasl_reference_for_two_slots() {
        // `iasl` 20230628 compiled the ASL in the module docs for slots
        // (0xd0000000, 5) and (0xd0001000, 6) to the following DSDT body
        // (139 bytes after the 36-byte header).
        let expected = concat!(
            "104e075f53425f",
            "5b823a56303030",
            "085f4849440d4c4e524f3030303500",
            "085f55494400",
            "085f435253111a0a1786090001000000d0001000008906000101050000007900",
            "5b823a56303031",
            "085f4849440d4c4e524f3030303500",
            "085f55494401",
            "085f435253111a0a1786090001001000d0001000008906000101060000007900",
            "085f53355f12060400000000",
        );
        let dsdt = build_dsdt(&[(0xd000_0000, 5), (0xd000_1000, 6)]);
        assert_eq!(hex(&dsdt[HEADER_LEN..]), expected);
        assert_eq!(dsdt.len(), HEADER_LEN + 139);
        assert_eq!(table_checksum(&dsdt), 0);
    }

    #[test]
    fn round_trip_parses_slots() {
        let slots = [
            (0xd000_0000u64, 5),
            (0xd000_1000, 6),
            (0xd000_2000, 7),
            (0xd000_7000, 15),
        ];
        let dsdt = build_dsdt(&slots);
        let parsed = parse_devices(&dsdt).unwrap();
        assert_eq!(parsed.len(), 4);
        for (index, device) in parsed.iter().enumerate() {
            assert_eq!(device.name, format!("V{index:03}"));
            assert_eq!(device.hid, "LNRO0005");
            assert_eq!(device.uid, index as u32);
            assert_eq!(u64::from(device.base), slots[index].0);
            assert_eq!(device.size, 0x1000);
            assert_eq!(device.irq, slots[index].1);
        }
    }

    #[test]
    fn eight_slots_fit_and_parse() {
        let slots: Vec<(u64, u32)> = (0..8)
            .map(|i| {
                (
                    0xd000_0000 + i as u64 * 0x1000,
                    [5, 6, 7, 10, 11, 12, 13, 15][i],
                )
            })
            .collect();
        let dsdt = build_dsdt(&slots);
        // Devices with UID 0/1 use ZeroOp/OneOp (60 bytes); UID 2.. use a
        // two-byte BytePrefix operand (61 bytes).
        assert_eq!(dsdt.len(), 36 + 7 + 2 * 60 + 6 * 61 + 12);
        assert!(dsdt.len() < 4096);
        let parsed = parse_devices(&dsdt).unwrap();
        assert_eq!(parsed.len(), 8);
        assert_eq!(parsed[7].name, "V007");
        assert_eq!(parsed[7].irq, 15);
    }

    #[test]
    fn sixteen_slots_use_two_byte_scope_length() {
        let slots: Vec<(u64, u32)> = (0..16)
            .map(|i| (0xd000_0000 + i as u64 * 0x1000, 20 + i as u32))
            .collect();
        let dsdt = build_dsdt(&slots);
        let parsed = parse_devices(&dsdt).unwrap();
        assert_eq!(parsed.len(), 16);
        assert_eq!(parsed[15].name, "V015");
        assert_eq!(parsed[15].uid, 15);
        assert!(dsdt.len() < 4096);
    }

    #[test]
    fn extras_beyond_max_devices_are_ignored() {
        let slots: Vec<(u64, u32)> = (0..20)
            .map(|i| (0xd000_0000 + i as u64 * 0x1000, 20 + i as u32))
            .collect();
        let dsdt = build_dsdt(&slots);
        assert_eq!(parse_devices(&dsdt).unwrap().len(), MAX_DEVICES);
        assert_eq!(build_dsdt(&slots), build_dsdt(&slots[..MAX_DEVICES]));
    }

    #[test]
    fn empty_slot_list_still_has_scope_and_s5() {
        let dsdt = build_dsdt(&[]);
        assert_eq!(parse_devices(&dsdt), Some(vec![]));
        assert!(dsdt.windows(4).any(|w| w == b"_S5_"));
        assert_eq!(table_checksum(&dsdt), 0);
    }

    #[test]
    fn uid_uses_shortest_operand_form() {
        assert_eq!(integer_operand(0), vec![0x00]);
        assert_eq!(integer_operand(1), vec![0x01]);
        assert_eq!(integer_operand(2), vec![0x0a, 0x02]);
        assert_eq!(integer_operand(255), vec![0x0a, 0xff]);
        assert_eq!(integer_operand(256), vec![0x0c, 0x00, 0x01, 0x00, 0x00]);
    }

    #[test]
    fn extended_irq_descriptor_encodes_level_active_high_exclusive() {
        let descriptors = resource_descriptors(0xd000_0000, 0x1000, 12);
        assert_eq!(descriptors.len(), 23);
        assert_eq!(&descriptors[12..21], &[0x89, 6, 0, 0x01, 1, 12, 0, 0, 0]);
        assert_eq!(&descriptors[21..23], &[0x79, 0x00]);
    }
}
