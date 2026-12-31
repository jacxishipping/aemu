//! ACPI Root System Description Pointer (RSDP, revision 2).

use crate::header::OEM_ID;

/// Size of an ACPI 2.0+ (revision 2) RSDP in bytes.
pub const RSDP_LEN: usize = 36;
/// RSDP signature.
pub const RSDP_SIGNATURE: [u8; 8] = *b"RSD PTR ";

/// Build a revision-2 RSDP pointing at both the 32-bit RSDT and the 64-bit
/// XSDT.
///
/// Layout (ACPI 6.x, table 5-6):
/// - `0..8` signature `RSD PTR `
/// - `8` checksum of bytes `0..20`
/// - `9..15` OEM ID
/// - `15` revision (2)
/// - `16..20` RSDT physical address
/// - `20..24` length (36)
/// - `24..32` XSDT physical address
/// - `32` checksum of all 36 bytes
/// - `33..36` reserved
pub fn build_rsdp(rsdt_addr: u32, xsdt_addr: u64) -> Vec<u8> {
    let mut out = vec![0u8; RSDP_LEN];
    out[0..8].copy_from_slice(&RSDP_SIGNATURE);
    out[9..15].copy_from_slice(&OEM_ID);
    out[15] = 2;
    out[16..20].copy_from_slice(&rsdt_addr.to_le_bytes());
    out[20..24].copy_from_slice(&(RSDP_LEN as u32).to_le_bytes());
    out[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());

    // First checksum covers the ACPI 1.0 prefix (0..20).
    let prefix = out[0..20]
        .iter()
        .fold(0u8, |acc, byte| acc.wrapping_add(*byte));
    out[8] = 0u8.wrapping_sub(prefix);

    // Extended checksum covers all 36 bytes with the field itself zero.
    let all = out.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
    out[32] = 0u8.wrapping_sub(all);
    out
}

/// Validate the structure of a revision-2 RSDP: signature, length, both
/// checksums, and the addresses it carries.
pub fn validate_rsdp(bytes: &[u8]) -> Result<(u32, u64), &'static str> {
    if bytes.len() < RSDP_LEN {
        return Err("RSDP shorter than 36 bytes");
    }
    if bytes[0..8] != RSDP_SIGNATURE {
        return Err("bad RSDP signature");
    }
    if bytes[15] != 2 {
        return Err("RSDP revision is not 2");
    }
    let length = u32::from_le_bytes(bytes[20..24].try_into().unwrap_or([0; 4]));
    if length != RSDP_LEN as u32 {
        return Err("RSDP length is not 36");
    }
    let prefix = bytes[0..20]
        .iter()
        .fold(0u8, |acc, byte| acc.wrapping_add(*byte));
    if prefix != 0 {
        return Err("RSDP ACPI 1.0 checksum mismatch");
    }
    let all = bytes.iter().fold(0u8, |acc, byte| acc.wrapping_add(*byte));
    if all != 0 {
        return Err("RSDP extended checksum mismatch");
    }
    let rsdt = u32::from_le_bytes(bytes[16..20].try_into().unwrap_or([0; 4]));
    let xsdt = u64::from_le_bytes(bytes[24..32].try_into().unwrap_or([0; 8]));
    Ok((rsdt, xsdt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rsdp_points_at_both_roots_with_valid_checksums() {
        let rsdp = build_rsdp(0x000e_0030, 0x1_0000_0000);
        assert_eq!(rsdp.len(), RSDP_LEN);
        assert_eq!(validate_rsdp(&rsdp), Ok((0x000e_0030, 0x1_0000_0000)));
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(&rsdp[9..15], b"AEMU  ");
        assert_eq!(rsdp[15], 2);
    }

    #[test]
    fn validate_rejects_corruption() {
        let mut rsdp = build_rsdp(0x1000, 0x2000);
        rsdp[5] ^= 0x01;
        assert!(validate_rsdp(&rsdp).is_err());
        let rsdp = build_rsdp(0x1000, 0x2000);
        assert!(validate_rsdp(&rsdp[..20]).is_err());
    }
}
