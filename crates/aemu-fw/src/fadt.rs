//! ACPI Fixed ACPI Description Table (FADT / `FACP`, revision 6, 276 bytes).
//!
//! AEMU advertises a small "PC-like" ACPI configuration without hardware
//! power management emulation:
//!
//! - SCI interrupt 9, PM1a event block at port `0x600` (4 bytes) and PM1a
//!   control block at port `0x604` (2 bytes). ACPICA requires both blocks (and
//!   their 64-bit `X_` generic address twins) to have a non-zero address and
//!   length unless the FADT declares hardware-reduced ACPI. AEMU does not
//!   emulate the PM1 event registers; it only honours writes with `SLP_EN`
//!   set to the PM1a control port as an ACPI power-off request (the DSDT's
//!   `\_S5` names sleep type 0).
//! - No PM timer (`PmTimerBlock`/`XPmTimerBlock` zero). Linux then keeps its
//!   default clocksource instead of polling an unemulated port.
//! - No GPE blocks, no FACS (`FirmwareCtrl`/`X_Facs` zero), no SMI command.
//! - Reset via port `0xcf9`, value `0x06` (`RESET_REG_SUP`), matching the
//!   VMM's reset control port.
//! - IA-PC boot architecture flags: no VGA probe, no MSI, no ASPM, no CMOS
//!   RTC (the platform has none of them).

use crate::header::{HEADER_LEN, finalize, header};

/// Size of the FADT revision 6 as emitted by AEMU.
pub const FADT_LEN: usize = 276;

/// FADT signature (`FACP`).
pub const FADT_SIGNATURE: &[u8; 4] = b"FACP";
/// System interrupt vector of the SCI.
pub const SCI_INT: u16 = 9;
/// Port address of the PM1a event block (4 bytes; enable + status registers).
pub const PM1A_EVENT_BLOCK: u32 = 0x600;
/// Length of the PM1a event block.
pub const PM1_EVENT_LENGTH: u8 = 4;
/// Port address of the PM1a control block (2 bytes).
pub const PM1A_CONTROL_BLOCK: u32 = 0x604;
/// Length of the PM1a control block.
pub const PM1_CONTROL_LENGTH: u8 = 2;
/// Port written to reset the machine (`RESET_REGISTER`).
pub const RESET_PORT: u64 = 0xcf9;
/// Value written to [`RESET_PORT`] for a hard reset.
pub const RESET_VALUE: u8 = 0x06;

// IA-PC boot architecture flags (FADT offset 109, ACPI 6.x table 5-17).
const BOOT_ARCH_NO_VGA: u16 = 1 << 2;
const BOOT_ARCH_NO_MSI: u16 = 1 << 3;
const BOOT_ARCH_NO_ASPM: u16 = 1 << 4;
const BOOT_ARCH_NO_CMOS_RTC: u16 = 1 << 5;
/// Boot architecture flags emitted by AEMU.
pub const BOOT_ARCH_FLAGS: u16 =
    BOOT_ARCH_NO_VGA | BOOT_ARCH_NO_MSI | BOOT_ARCH_NO_ASPM | BOOT_ARCH_NO_CMOS_RTC;

// Miscellaneous FADT flags (offset 112).
const FADT_WBINVD: u32 = 1 << 0;
const FADT_RESET_REGISTER: u32 = 1 << 10;
/// FADT feature flags emitted by AEMU: WBINVD works (it is a normal CPU
//  instruction on KVM) and the reset register is supported.
pub const FADT_FLAGS: u32 = FADT_WBINVD | FADT_RESET_REGISTER;

const ADDR_SPACE_SYSTEM_IO: u8 = 1;
/// Latency value meaning "C2 not supported" (ACPI: values above 100 mean
/// unsupported; QEMU and SeaBIOS use 101).
const C2_LATENCY_UNSUPPORTED: u16 = 101;
const C3_LATENCY_UNSUPPORTED: u16 = 101;

fn write_u16(out: &mut [u8], offset: usize, value: u16) {
    out[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(out: &mut [u8], offset: usize, value: u32) {
    out[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(out: &mut [u8], offset: usize, value: u64) {
    out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// Write a 12-byte generic address structure (GAS).
fn write_gas(out: &mut [u8], offset: usize, space: u8, bit_width: u8, address: u64) {
    out[offset] = space;
    out[offset + 1] = bit_width;
    out[offset + 2] = 0; // bit offset
    out[offset + 3] = 0; // access width: undefined
    write_u64(out, offset + 4, address);
}

/// Build the `FACP` table pointing at the DSDT at `dsdt_addr`.
///
/// `dsdt_addr` must fit in 32 bits because both the legacy `Dsdt` field and
/// the 64-bit `X_Dsdt` field are populated with the same value.
pub fn build_fadt(dsdt_addr: u64) -> Vec<u8> {
    let mut out = vec![0u8; HEADER_LEN + (FADT_LEN - HEADER_LEN)];
    out[..HEADER_LEN].copy_from_slice(&header(FADT_SIGNATURE, 6, b"AEMUFACP"));

    let dsdt = dsdt_addr as u32;
    write_u32(&mut out, 36, 0); // FirmwareCtrl (no FACS)
    write_u32(&mut out, 40, dsdt); // Dsdt
    out[44] = 0; // Model (unused in ACPI 2.0+)
    out[45] = 0; // PreferredProfile: unspecified
    write_u16(&mut out, 46, SCI_INT);
    write_u32(&mut out, 48, 0); // SmiCommand
    out[52] = 0; // AcpiEnable
    out[53] = 0; // AcpiDisable
    out[54] = 0; // S4BiosRequest
    out[55] = 0; // PstateControl
    write_u32(&mut out, 56, PM1A_EVENT_BLOCK);
    write_u32(&mut out, 60, 0); // Pm1bEventBlock
    write_u32(&mut out, 64, PM1A_CONTROL_BLOCK);
    write_u32(&mut out, 68, 0); // Pm1bControlBlock
    write_u32(&mut out, 72, 0); // Pm2ControlBlock
    write_u32(&mut out, 76, 0); // PmTimerBlock (absent)
    write_u32(&mut out, 80, 0); // Gpe0Block
    write_u32(&mut out, 84, 0); // Gpe1Block
    out[88] = PM1_EVENT_LENGTH;
    out[89] = PM1_CONTROL_LENGTH;
    out[90] = 0; // Pm2ControlLength
    out[91] = 0; // PmTimerLength
    out[92] = 0; // Gpe0BlockLength
    out[93] = 0; // Gpe1BlockLength
    out[94] = 0; // Gpe1Base
    out[95] = 0; // CstControl
    write_u16(&mut out, 96, C2_LATENCY_UNSUPPORTED);
    write_u16(&mut out, 98, C3_LATENCY_UNSUPPORTED);
    write_u16(&mut out, 100, 0); // FlushSize
    write_u16(&mut out, 102, 0); // FlushStride
    out[104] = 0; // DutyOffset
    out[105] = 0; // DutyWidth
    out[106] = 0; // DayAlarm
    out[107] = 0; // MonthAlarm
    out[108] = 0; // Century
    write_u16(&mut out, 109, BOOT_ARCH_FLAGS);
    out[111] = 0; // Reserved
    write_u32(&mut out, 112, FADT_FLAGS);
    write_gas(&mut out, 116, ADDR_SPACE_SYSTEM_IO, 8, RESET_PORT);
    out[128] = RESET_VALUE;
    write_u16(&mut out, 129, 0); // ArmBootFlags
    out[131] = 0; // MinorRevision
    write_u64(&mut out, 132, 0); // X_Facs
    write_u64(&mut out, 140, dsdt_addr); // X_Dsdt
    write_gas(
        &mut out,
        148,
        ADDR_SPACE_SYSTEM_IO,
        PM1_EVENT_LENGTH * 8,
        u64::from(PM1A_EVENT_BLOCK),
    );
    write_gas(&mut out, 160, 0, 0, 0); // X_Pm1bEventBlock
    write_gas(
        &mut out,
        172,
        ADDR_SPACE_SYSTEM_IO,
        PM1_CONTROL_LENGTH * 8,
        u64::from(PM1A_CONTROL_BLOCK),
    );
    write_gas(&mut out, 184, 0, 0, 0); // X_Pm1bControlBlock
    write_gas(&mut out, 196, 0, 0, 0); // X_Pm2ControlBlock
    write_gas(&mut out, 208, 0, 0, 0); // X_PmTimerBlock
    write_gas(&mut out, 220, 0, 0, 0); // X_Gpe0Block
    write_gas(&mut out, 232, 0, 0, 0); // X_Gpe1Block
    write_gas(&mut out, 244, 0, 0, 0); // SleepControl (unused, non-reduced)
    write_gas(&mut out, 256, 0, 0, 0); // SleepStatus (unused, non-reduced)
    write_u64(&mut out, 268, 0); // HypervisorId

    finalize(out)
}

/// Parse the DSDT physical address from an AEMU-built FADT (checks the
/// signature and both 32-bit and 64-bit DSDT fields agree).
pub fn parse_dsdt_address(bytes: &[u8]) -> Option<u64> {
    if bytes.len() < HEADER_LEN + (FADT_LEN - HEADER_LEN) || &bytes[0..4] != FADT_SIGNATURE {
        return None;
    }
    let dsdt32 = u32::from_le_bytes(bytes[40..44].try_into().ok()?);
    let dsdt64 = u64::from_le_bytes(bytes[140..148].try_into().ok()?);
    if u64::from(dsdt32) != dsdt64 {
        return None;
    }
    Some(dsdt64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::table_checksum;

    #[test]
    fn fadt_has_expected_length_and_checksum() {
        let fadt = build_fadt(0x000e_0100);
        assert_eq!(fadt.len(), FADT_LEN);
        assert_eq!(&fadt[0..4], b"FACP");
        assert_eq!(fadt[8], 6);
        assert_eq!(
            u32::from_le_bytes(fadt[4..8].try_into().unwrap()) as usize,
            FADT_LEN
        );
        assert_eq!(table_checksum(&fadt), 0);
        assert_eq!(parse_dsdt_address(&fadt), Some(0x000e_0100));
    }

    #[test]
    fn fadt_declares_required_pm_blocks_and_matching_x_fields() {
        let fadt = build_fadt(0x000e_0100);
        assert_eq!(
            u32::from_le_bytes(fadt[56..60].try_into().unwrap()),
            PM1A_EVENT_BLOCK
        );
        assert_eq!(
            u32::from_le_bytes(fadt[64..68].try_into().unwrap()),
            PM1A_CONTROL_BLOCK
        );
        assert_eq!(fadt[88], 4);
        assert_eq!(fadt[89], 2);
        // X_Pm1aEventBlock at offset 148: SystemIO, 32 bits, address 0x600.
        assert_eq!(fadt[148], ADDR_SPACE_SYSTEM_IO);
        assert_eq!(fadt[149], 32);
        assert_eq!(
            u64::from_le_bytes(fadt[152..160].try_into().unwrap()),
            0x600
        );
        // X_Pm1aControlBlock at offset 172: SystemIO, 16 bits, address 0x604.
        assert_eq!(fadt[172], ADDR_SPACE_SYSTEM_IO);
        assert_eq!(fadt[173], 16);
        assert_eq!(
            u64::from_le_bytes(fadt[176..184].try_into().unwrap()),
            0x604
        );
        // No PM timer, no GPE blocks, no FACS.
        assert_eq!(u32::from_le_bytes(fadt[76..80].try_into().unwrap()), 0);
        assert_eq!(fadt[91], 0);
        assert_eq!(u32::from_le_bytes(fadt[36..40].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(fadt[132..140].try_into().unwrap()), 0);
        // Not hardware reduced.
        assert_eq!(FADT_FLAGS & (1 << 20), 0);
    }

    #[test]
    fn fadt_reset_register_matches_vmm_port() {
        let fadt = build_fadt(0x000e_0100);
        assert_eq!(fadt[116], ADDR_SPACE_SYSTEM_IO);
        assert_eq!(fadt[117], 8);
        assert_eq!(
            u64::from_le_bytes(fadt[120..128].try_into().unwrap()),
            RESET_PORT
        );
        assert_eq!(fadt[128], RESET_VALUE);
    }
}
