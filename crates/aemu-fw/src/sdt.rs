//! ACPI XSDT and RSDT root tables.
//!
//! Both tables carry the same list of description-table addresses: the XSDT
//! uses 64-bit entries and is what 64-bit OSes (Linux x86_64) follow, while
//! the RSDT uses 32-bit entries for the ACPI 1.0 path. AEMU places all of its
//! tables below 4 GiB, so the RSDT view is complete.

use crate::header::{HEADER_LEN, finalize, header};

fn root_table(signature: &[u8; 4], oem_table_id: &[u8; 8], entries: &[u8]) -> Vec<u8> {
    let mut out = header(signature, 1, oem_table_id).to_vec();
    out.extend_from_slice(entries);
    finalize(out)
}

/// Build an XSDT listing `addresses` (64-bit physical table addresses).
pub fn build_xsdt(addresses: &[u64]) -> Vec<u8> {
    let mut entries = Vec::with_capacity(addresses.len() * 8);
    for address in addresses {
        entries.extend_from_slice(&address.to_le_bytes());
    }
    root_table(b"XSDT", b"AEMUXSDT", &entries)
}

/// Build an RSDT listing `addresses` (32-bit physical table addresses).
pub fn build_rsdt(addresses: &[u32]) -> Vec<u8> {
    let mut entries = Vec::with_capacity(addresses.len() * 4);
    for address in addresses {
        entries.extend_from_slice(&address.to_le_bytes());
    }
    root_table(b"RSDT", b"AEMURSDT", &entries)
}

/// Parse the 64-bit entry addresses of an XSDT or the 32-bit entries of an
/// RSDT, given its signature.
pub fn parse_root_entries(bytes: &[u8]) -> Option<(bool, Vec<u64>)> {
    if bytes.len() < HEADER_LEN || &bytes[0..4] != b"XSDT" && &bytes[0..4] != b"RSDT" {
        return None;
    }
    let length = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    if length < HEADER_LEN || length > bytes.len() {
        return None;
    }
    let wide = &bytes[0..4] == b"XSDT";
    let width = if wide { 8 } else { 4 };
    let body = &bytes[HEADER_LEN..length];
    if body.len() % width != 0 {
        return None;
    }
    let mut entries = Vec::with_capacity(body.len() / width);
    for chunk in body.chunks_exact(width) {
        let value = if wide {
            u64::from_le_bytes(chunk.try_into().ok()?)
        } else {
            u64::from(u32::from_le_bytes(chunk.try_into().ok()?))
        };
        entries.push(value);
    }
    Some((wide, entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::table_checksum;

    #[test]
    fn xsdt_lists_64_bit_entries() {
        let xsdt = build_xsdt(&[0x000e_0030, 0x1_0000_1000]);
        assert_eq!(xsdt.len(), HEADER_LEN + 16);
        assert_eq!(&xsdt[0..4], b"XSDT");
        assert_eq!(table_checksum(&xsdt), 0);
        assert_eq!(
            parse_root_entries(&xsdt),
            Some((true, vec![0x000e_0030, 0x1_0000_1000]))
        );
    }

    #[test]
    fn rsdt_lists_32_bit_entries() {
        let rsdt = build_rsdt(&[0x000e_0040, 0x000e_0100]);
        assert_eq!(rsdt.len(), HEADER_LEN + 8);
        assert_eq!(&rsdt[0..4], b"RSDT");
        assert_eq!(table_checksum(&rsdt), 0);
        assert_eq!(
            parse_root_entries(&rsdt),
            Some((false, vec![0x000e_0040, 0x000e_0100]))
        );
    }
}
