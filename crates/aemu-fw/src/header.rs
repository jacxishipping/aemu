//! Shared ACPI system description table header helpers.
//!
//! Every ACPI table except the RSDP starts with the 36-byte description
//! header. The length and checksum fields depend on the finished table, so
//! builders fill in a placeholder header and [`finalize`] patches both fields
//! once the body is complete.

/// Length of the common ACPI table header in bytes.
pub const HEADER_LEN: usize = 36;

/// OEM ID written into every table (padded with spaces to six bytes).
pub const OEM_ID: [u8; 6] = *b"AEMU  ";
/// ASL compiler ID written into every table.
pub const COMPILER_ID: [u8; 4] = *b"AEMU";
/// OEM revision number written into every table.
pub const OEM_REVISION: u32 = 1;
/// Compiler revision number written into every table.
pub const COMPILER_REVISION: u32 = 1;

/// Build a 36-byte ACPI table header with zero length and checksum.
pub(crate) fn header(
    signature: &[u8; 4],
    revision: u8,
    oem_table_id: &[u8; 8],
) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    out[0..4].copy_from_slice(signature);
    // length (4..8) and checksum (9) are patched by `finalize`.
    out[4..8].copy_from_slice(&0u32.to_le_bytes());
    out[8] = revision;
    out[9] = 0;
    out[10..16].copy_from_slice(&OEM_ID);
    out[16..24].copy_from_slice(oem_table_id);
    out[24..28].copy_from_slice(&OEM_REVISION.to_le_bytes());
    out[28..32].copy_from_slice(&COMPILER_ID);
    out[32..36].copy_from_slice(&COMPILER_REVISION.to_le_bytes());
    out
}

/// Set the header length to the table's total size and compute the checksum
/// so the bytes of the table sum to zero modulo 256.
pub(crate) fn finalize(mut bytes: Vec<u8>) -> Vec<u8> {
    let len = bytes.len() as u32;
    bytes[4..8].copy_from_slice(&len.to_le_bytes());
    bytes[9] = 0;
    let sum = bytes.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
    bytes[9] = 0u8.wrapping_sub(sum);
    bytes
}

/// Sum of all bytes of an ACPI table (valid when zero).
pub fn table_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte))
}

/// Split a table into its signature and length fields, if it is long enough.
pub fn table_signature(bytes: &[u8]) -> Option<(&[u8], u32)> {
    if bytes.len() < HEADER_LEN {
        return None;
    }
    let length = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    Some((&bytes[0..4], length))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_carries_identity_fields() {
        let h = header(b"DSDT", 2, b"AEMUDSDT");
        assert_eq!(&h[0..4], b"DSDT");
        assert_eq!(&h[4..8], &[0, 0, 0, 0]);
        assert_eq!(h[8], 2);
        assert_eq!(&h[10..16], b"AEMU  ");
        assert_eq!(&h[16..24], b"AEMUDSDT");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 1);
        assert_eq!(&h[28..32], b"AEMU");
    }

    #[test]
    fn finalize_sets_length_and_zero_checksum() {
        let mut table = header(b"TEST", 1, b"TESTTABL").to_vec();
        table.extend_from_slice(&[1, 2, 3, 4, 5]);
        let table = finalize(table);
        assert_eq!(&table[4..8], &(HEADER_LEN as u32 + 5).to_le_bytes());
        assert_eq!(table_checksum(&table), 0);
        assert_eq!(u32::from_le_bytes(table[4..8].try_into().unwrap()), 41);
        assert_eq!(table.len(), 41);
    }
}
