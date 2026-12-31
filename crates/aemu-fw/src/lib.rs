//! ACPI discovery firmware for the AEMU native x86_64 microVM.
//!
//! This crate builds the set of ACPI tables a Linux guest needs to discover
//! AEMU's platform devices without any command-line hints:
//!
//! | Table | Purpose |
//! |-------|---------|
//! | RSDP  | root pointer, revision 2, placed in the FSEG at `0xe0000` |
//! | XSDT / RSDT | table directories (64-bit and 32-bit views) |
//! | FADT  | `FACP` rev 6: SCI 9, PM1a blocks at `0x600`/`0x604`, reset via `0xcf9`, no VGA/MSI/ASPM/RTC |
//! | MADT  | `APIC`: one local APIC per CPU, I/O APIC at `0xfec0_0000`, IRQ0→GSI2 override |
//! | DSDT  | one `LNRO0005` virtio-mmio device per platform slot, plus `_S5` |
//!
//! All tables are 16-byte aligned, checksummed and live in the reserved hole
//! below 1 MiB so Linux's memblock allocator can never place data over them.
//!
//! ```
//! use aemu_fw::{Firmware, FirmwareConfig};
//! let fw = Firmware::build(FirmwareConfig::default().with_devices([(0xd000_0000, 5)])).unwrap();
//! assert_eq!(fw.rsdp_address(), 0xe0000);
//! for (gpa, blob) in fw.blobs() {
//!     assert_eq!(gpa % 16, 0);
//!     assert!(!blob.is_empty());
//! }
//! ```

pub mod dsdt;
pub mod fadt;
pub mod header;
pub mod madt;
pub mod rsdp;
pub mod sdt;

use aemu_core::{AemuError, Result};

pub use dsdt::{DsdtDevice, MAX_DEVICES, SLOT_WINDOW_SIZE, VIRTIO_MMIO_HID};
pub use fadt::{
    BOOT_ARCH_FLAGS, FADT_LEN, FADT_SIGNATURE, PM1A_CONTROL_BLOCK, PM1A_EVENT_BLOCK, RESET_PORT,
    RESET_VALUE, SCI_INT,
};
pub use header::{HEADER_LEN, OEM_ID, table_checksum};
pub use madt::{
    IOAPIC_ADDRESS, IOAPIC_GSI_BASE, ISA_IRQ0_GSI, LOCAL_APIC_ADDRESS, MADT_HEADER_LEN, MadtEntry,
};
pub use rsdp::{RSDP_LEN, RSDP_SIGNATURE};

/// Lowest address Linux scans for an RSDP (start of the 128 KiB FSEG window).
pub const RSDP_SEARCH_START: u64 = 0xe_0000;
/// Highest address an RSDP may occupy (inclusive of a 36-byte RSDP at the end
/// of the last 64 KiB of low memory).
pub const RSDP_SEARCH_END: u64 = 0x10_0000;
/// Default address of the RSDP; 16-byte aligned and on a 64 KiB page boundary.
pub const DEFAULT_LOAD_ADDRESS: u64 = 0xe_0000;
/// Alignment applied to every table start.
pub const TABLE_ALIGNMENT: u64 = 16;
/// Number of tables listed in the XSDT/RSDT: FADT, MADT, DSDT.
const ROOT_ENTRIES: usize = 3;

/// Configuration for [`Firmware::build`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareConfig {
    /// CPUs described in the MADT (1..=255).
    pub cpus: u8,
    /// `(base, irq)` of each virtio-mmio platform slot, in slot order.
    pub devices: Vec<(u64, u32)>,
    /// Size in bytes of each slot's MMIO window described by `_CRS`.
    pub slot_window: u32,
    /// Guest physical address of the RSDP (16-byte aligned inside the FSEG).
    pub load_address: u64,
}

impl Default for FirmwareConfig {
    fn default() -> Self {
        Self {
            cpus: 1,
            devices: Vec::new(),
            slot_window: SLOT_WINDOW_SIZE,
            load_address: DEFAULT_LOAD_ADDRESS,
        }
    }
}

impl FirmwareConfig {
    /// Replace the described virtio-mmio slots.
    pub fn with_devices(mut self, devices: impl IntoIterator<Item = (u64, u32)>) -> Self {
        self.devices = devices.into_iter().collect();
        self
    }

    /// Set the CPU count advertised through the MADT.
    pub fn with_cpus(mut self, cpus: u8) -> Self {
        self.cpus = cpus;
        self
    }

    /// Move the table block to another address in the FSEG.
    pub fn with_load_address(mut self, load_address: u64) -> Self {
        self.load_address = load_address;
        self
    }
}

/// Where each built table lives in guest physical memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableLayout {
    pub rsdp: u64,
    pub xsdt: u64,
    pub rsdt: u64,
    pub fadt: u64,
    pub madt: u64,
    pub dsdt: u64,
}

/// A completed set of ACPI tables ready to be copied into guest memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    layout: TableLayout,
    /// Tables ordered by ascending address, RSDP first.
    blobs: Vec<(u64, Vec<u8>)>,
    total_len: usize,
}

impl Firmware {
    /// Build and checksum all tables for `config`.
    ///
    /// Returns an error when the configuration cannot be represented: RSDP
    /// address outside the FSEG or unaligned, more than [`MAX_DEVICES`]
    /// devices, more than 255 CPUs, a slot window of zero or one whose address
    /// does not fit in 32 bits, or a table block that would cross the 1 MiB
    /// boundary.
    pub fn build(config: FirmwareConfig) -> Result<Self> {
        // RSDP placement: Linux scans 0xe0000..0x100000 for "RSD PTR " on
        // 16-byte boundaries, and ACPI requires it aligned.
        if config.load_address % TABLE_ALIGNMENT != 0 {
            return Err(AemuError::InvalidInput(format!(
                "firmware load address {:#x} is not 16-byte aligned",
                config.load_address
            )));
        }
        if config.load_address < RSDP_SEARCH_START
            || config.load_address + (RSDP_LEN as u64) > RSDP_SEARCH_END
        {
            return Err(AemuError::InvalidInput(format!(
                "RSDP address {:#x} is outside the ACPI search window [{:#x}, {:#x})",
                config.load_address, RSDP_SEARCH_START, RSDP_SEARCH_END
            )));
        }
        if config.cpus == 0 {
            return Err(AemuError::InvalidInput(
                "firmware requires at least one CPU".to_string(),
            ));
        }
        if config.devices.len() > MAX_DEVICES {
            return Err(AemuError::InvalidInput(format!(
                "{} virtio-mmio slots exceed the {MAX_DEVICES} the DSDT can describe",
                config.devices.len()
            )));
        }
        if config.slot_window == 0 {
            return Err(AemuError::InvalidInput(
                "slot window size must be non-zero".to_string(),
            ));
        }
        for (index, (base, irq)) in config.devices.iter().enumerate() {
            let end = base
                .checked_add(u64::from(config.slot_window))
                .ok_or_else(|| {
                    AemuError::InvalidInput(format!("slot {index} MMIO window overflows"))
                })?;
            if end > u64::from(u32::MAX) {
                return Err(AemuError::InvalidInput(format!(
                    "slot {index} window [{base:#x}, {end:#x}) does not fit in the 32-bit \
                     Memory32Fixed descriptor"
                )));
            }
            // 16 is the legacy ISA IRQ line; higher numbers are GSIs the
            // MADT's I/O APIC can route because every device uses an extended
            // interrupt descriptor.
            if *irq == 0 || *irq == 2 || *irq == 8 || *irq == 9 {
                return Err(AemuError::InvalidInput(format!(
                    "slot {index} uses reserved platform IRQ {irq}"
                )));
            }
        }

        // Build the two address-independent tables first.
        let dsdt = dsdt::build_dsdt_with_window(&config.devices, config.slot_window);
        let madt = madt::build_madt(config.cpus);

        let xsdt_len = (HEADER_LEN + ROOT_ENTRIES * 8) as u64;
        let rsdt_len = (HEADER_LEN + ROOT_ENTRIES * 4) as u64;
        let fadt_len = fadt::FADT_LEN as u64;

        // Lay out RSDP, XSDT, RSDT, FADT, MADT, DSDT with 16-byte alignment.
        let mut cursor = config.load_address;
        let mut place = |size: u64| -> Result<u64> {
            cursor = align_up(cursor);
            let at = cursor;
            cursor = cursor.checked_add(size).ok_or_else(|| {
                AemuError::InvalidInput("firmware table block overflows".to_string())
            })?;
            if cursor > RSDP_SEARCH_END {
                return Err(AemuError::InvalidInput(format!(
                    "ACPI tables end at {cursor:#x}, past the 1 MiB boundary ({RSDP_SEARCH_END:#x})"
                )));
            }
            Ok(at)
        };
        let rsdp_addr = place(RSDP_LEN as u64)?;
        let xsdt_addr = place(xsdt_len)?;
        let rsdt_addr = place(rsdt_len)?;
        let fadt_addr = place(fadt_len)?;
        let madt_addr = place(madt.len() as u64)?;
        let dsdt_addr = place(dsdt.len() as u64)?;

        let fadt = fadt::build_fadt(dsdt_addr);
        let entries = [fadt_addr, madt_addr, dsdt_addr];
        let xsdt = sdt::build_xsdt(&entries);
        let rsdt = sdt::build_rsdt(&[entries[0] as u32, entries[1] as u32, entries[2] as u32]);
        let rsdp = rsdp::build_rsdp(rsdt_addr as u32, xsdt_addr);

        // Sizes are deterministic, so the predicted layout must match.
        for (built, expected, what) in [
            (&fadt, fadt_len, "FADT"),
            (&madt, madt.len() as u64, "MADT"),
            (&dsdt, dsdt.len() as u64, "DSDT"),
            (&xsdt, xsdt_len, "XSDT"),
            (&rsdt, rsdt_len, "RSDT"),
            (&rsdp, RSDP_LEN as u64, "RSDP"),
        ] {
            if built.len() as u64 != expected {
                return Err(AemuError::Backend(format!(
                    "{what} builder produced {} bytes, layout reserved {expected}",
                    built.len()
                )));
            }
        }

        let layout = TableLayout {
            rsdp: rsdp_addr,
            xsdt: xsdt_addr,
            rsdt: rsdt_addr,
            fadt: fadt_addr,
            madt: madt_addr,
            dsdt: dsdt_addr,
        };
        let blobs = vec![
            (rsdp_addr, rsdp),
            (xsdt_addr, xsdt),
            (rsdt_addr, rsdt),
            (fadt_addr, fadt),
            (madt_addr, madt),
            (dsdt_addr, dsdt),
        ];
        Ok(Self {
            layout,
            blobs,
            total_len: (cursor - config.load_address) as usize,
        })
    }

    /// Addresses of every table.
    pub fn layout(&self) -> TableLayout {
        self.layout
    }

    /// Guest physical address of the RSDP, to be stored in the boot params.
    pub fn rsdp_address(&self) -> u64 {
        self.layout.rsdp
    }

    /// Tables in ascending address order (RSDP first) as `(gpa, bytes)`.
    pub fn blobs(&self) -> &[(u64, Vec<u8>)] {
        &self.blobs
    }

    /// Total guest memory span from the first byte of the RSDP to the end of
    /// the last table, including alignment padding.
    pub fn total_len(&self) -> usize {
        self.total_len
    }

    /// First address after the table block.
    pub fn end_address(&self) -> u64 {
        self.layout.rsdp + self.total_len as u64
    }

    /// Look up a table by its 4-byte signature.
    pub fn table(&self, signature: &[u8; 4]) -> Option<&[u8]> {
        self.blobs.iter().find_map(|(_, bytes)| {
            (bytes.len() >= 4 && &bytes[0..4] == signature).then_some(bytes.as_slice())
        })
    }
}

fn align_up(value: u64) -> u64 {
    (value + (TABLE_ALIGNMENT - 1)) & !(TABLE_ALIGNMENT - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sdt::parse_root_entries;

    fn slots() -> Vec<(u64, u32)> {
        const IRQS: [u32; 8] = [5, 6, 7, 10, 11, 12, 13, 15];
        (0..8)
            .map(|i| (0xd000_0000 + i as u64 * 0x1000, IRQS[i]))
            .collect()
    }

    #[test]
    fn default_config_places_rsdp_at_fseg_start() {
        let fw = Firmware::build(FirmwareConfig::default()).unwrap();
        assert_eq!(fw.rsdp_address(), 0xe_0000);
        assert_eq!(fw.blobs()[0].0, 0xe_0000);
        let (_, rsdp_bytes) = &fw.blobs()[0];
        assert_eq!(&rsdp_bytes[..8], b"RSD PTR ");
        let (rsdt, xsdt) = rsdp::validate_rsdp(rsdp_bytes).unwrap();
        assert_eq!(u64::from(rsdt), fw.layout().rsdt);
        assert_eq!(xsdt, fw.layout().xsdt);
    }

    #[test]
    fn every_table_is_aligned_checksummed_and_within_fseg() {
        let fw = Firmware::build(FirmwareConfig::default().with_devices(slots())).unwrap();
        assert!(fw.total_len() <= 0x10_0000 - 0xe_0000);
        assert!(fw.end_address() <= 0x10_0000);
        let mut previous_end = 0u64;
        for (gpa, bytes) in fw.blobs() {
            assert_eq!(gpa % TABLE_ALIGNMENT, 0, "table at {gpa:#x} unaligned");
            assert!(*gpa >= previous_end, "tables overlap at {gpa:#x}");
            assert_eq!(table_checksum(bytes), 0, "bad checksum at {gpa:#x}");
            if &bytes[0..8] != b"RSD PTR " {
                let len = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
                assert_eq!(len, bytes.len(), "length field mismatch");
            }
            previous_end = gpa + bytes.len() as u64;
        }
        assert_eq!(previous_end, fw.end_address());
    }

    #[test]
    fn root_tables_list_fadt_madt_and_dsdt() {
        let fw = Firmware::build(FirmwareConfig::default().with_devices(slots())).unwrap();
        let expected = vec![fw.layout().fadt, fw.layout().madt, fw.layout().dsdt];
        let (wide, xsdt_entries) = parse_root_entries(fw.table(b"XSDT").unwrap()).unwrap();
        assert!(wide);
        assert_eq!(xsdt_entries, expected);
        let (wide, rsdt_entries) = parse_root_entries(fw.table(b"RSDT").unwrap()).unwrap();
        assert!(!wide);
        assert_eq!(rsdt_entries, expected);
    }

    #[test]
    fn fadt_points_at_the_dsdt() {
        let fw = Firmware::build(FirmwareConfig::default().with_devices(slots())).unwrap();
        let fadt = fw.table(b"FACP").unwrap();
        assert_eq!(fadt::parse_dsdt_address(fadt), Some(fw.layout().dsdt));
    }

    #[test]
    fn dsdt_describes_every_slot_with_gsi() {
        let devices = slots();
        let fw = Firmware::build(FirmwareConfig::default().with_devices(devices.clone())).unwrap();
        let parsed = dsdt::parse_devices(fw.table(b"DSDT").unwrap()).unwrap();
        assert_eq!(parsed.len(), devices.len());
        for (index, (device, (base, irq))) in parsed.iter().zip(&devices).enumerate() {
            assert_eq!(device.name, format!("V{index:03}"));
            assert_eq!(device.hid, VIRTIO_MMIO_HID);
            assert_eq!(device.uid, index as u32);
            assert_eq!(device.base as u64, *base);
            assert_eq!(device.size, SLOT_WINDOW_SIZE);
            assert_eq!(device.irq, *irq);
        }
    }

    #[test]
    fn madt_advertises_configured_cpu_count() {
        let fw = Firmware::build(FirmwareConfig::default().with_cpus(4)).unwrap();
        let (lapic, entries) = madt::parse_madt(fw.table(b"APIC").unwrap()).unwrap();
        assert_eq!(lapic, LOCAL_APIC_ADDRESS);
        let cpus = entries
            .iter()
            .filter(|entry| matches!(entry, MadtEntry::LocalApic { .. }))
            .count();
        assert_eq!(cpus, 4);
        assert!(entries.contains(&MadtEntry::IoApic {
            id: 0,
            address: IOAPIC_ADDRESS,
            gsi_base: IOAPIC_GSI_BASE
        }));
    }

    #[test]
    fn load_address_is_configurable_within_fseg() {
        let fw = Firmware::build(
            FirmwareConfig::default()
                .with_devices(slots())
                .with_load_address(0xf_0000),
        )
        .unwrap();
        assert_eq!(fw.rsdp_address(), 0xf_0000);
        for (gpa, _) in fw.blobs() {
            assert!(*gpa >= 0xf_0000 && *gpa < 0x10_0000);
        }
    }

    #[test]
    fn rejects_bad_configuration() {
        let cases = [
            FirmwareConfig::default().with_load_address(0xd_fff0),
            FirmwareConfig::default().with_load_address(0x10_0000),
            FirmwareConfig::default().with_load_address(0xe_0008),
            FirmwareConfig::default().with_cpus(0),
            FirmwareConfig::default().with_devices((0..17).map(|i| (0xd000_0000 + i * 0x1000, 5))),
            FirmwareConfig::default().with_devices([(0xffff_f000u64, 5)]),
            FirmwareConfig::default().with_devices([(0xd000_0000u64, 0)]),
            FirmwareConfig::default().with_devices([(0xd000_0000u64, 9)]),
        ];
        for config in cases {
            assert!(
                Firmware::build(config.clone()).is_err(),
                "config should be rejected: {config:?}"
            );
        }
    }

    #[test]
    fn full_table_set_fits_in_fseg_even_with_maximum_cpus() {
        let devices: Vec<(u64, u32)> = (0..MAX_DEVICES)
            .map(|i| (0xe000_0000 + i as u64 * 0x1000, 20 + i as u32))
            .collect();
        let fw = Firmware::build(
            FirmwareConfig::default()
                .with_devices(devices)
                .with_cpus(255),
        )
        .unwrap();
        assert!(fw.end_address() <= 0x10_0000);
        assert!(fw.table(b"DSDT").unwrap().len() < 4096);
        assert_eq!(
            dsdt::parse_devices(fw.table(b"DSDT").unwrap())
                .unwrap()
                .len(),
            16
        );
    }
}
