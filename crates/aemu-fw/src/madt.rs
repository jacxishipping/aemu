//! ACPI Multiple APIC Description Table (MADT / `APIC`).
//!
//! The table describes the x86 interrupt controller topology AEMU exposes
//! through KVM's in-kernel irqchip: one local APIC per CPU at `0xfee0_0000`, a
//! single I/O APIC at `0xfec0_0000` covering GSIs 0..23, the standard ISA
//! IRQ0 -> GSI2 override for the 8254 PIT, and a local APIC NMI on LINT1.
//!
//! `cpus` local-APIC entries are emitted with ACPI processor UIDs and APIC IDs
//! `0..cpus`. The VMM currently runs only the boot CPU, so it passes `1`; AP
//! bring-up (INIT/SIPI) will raise this when it lands.

use crate::header::{HEADER_LEN, finalize, header};

/// Size of the MADT fixed header: SDT header + local APIC address + flags.
pub const MADT_HEADER_LEN: usize = HEADER_LEN + 8;
/// Physical address of the local APIC.
pub const LOCAL_APIC_ADDRESS: u32 = 0xfee0_0000;
/// Physical address of the I/O APIC.
pub const IOAPIC_ADDRESS: u32 = 0xfec0_0000;
/// Base GSI of the I/O APIC.
pub const IOAPIC_GSI_BASE: u32 = 0;
/// ISA IRQ 0 (8254 PIT) is routed to GSI 2.
pub const ISA_IRQ0_GSI: u32 = 2;
/// Largest number of CPUs the MADT builder accepts (`u8` processor UID).
pub const MAX_CPUS: u8 = 255;

/// MADT entry type codes.
pub const ENTRY_LOCAL_APIC: u8 = 0;
pub const ENTRY_IO_APIC: u8 = 1;
pub const ENTRY_INTERRUPT_SOURCE_OVERRIDE: u8 = 2;
pub const ENTRY_LOCAL_APIC_NMI: u8 = 4;

const LOCAL_APIC_ENABLED: u32 = 1;
const LAPIC_NMI_ALL_PROCESSORS: u8 = 0xff;
const LAPIC_NMI_LINT1: u8 = 1;

fn entry(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + body.len());
    out.push(kind);
    out.push((2 + body.len()) as u8);
    out.extend_from_slice(body);
    out
}

fn local_apic_entry(uid: u8) -> Vec<u8> {
    let mut body = Vec::with_capacity(6);
    body.push(uid);
    body.push(uid); // APIC ID
    body.extend_from_slice(&LOCAL_APIC_ENABLED.to_le_bytes());
    entry(ENTRY_LOCAL_APIC, &body)
}

fn io_apic_entry() -> Vec<u8> {
    let mut body = Vec::with_capacity(10);
    body.push(0); // I/O APIC ID
    body.push(0); // reserved
    body.extend_from_slice(&IOAPIC_ADDRESS.to_le_bytes());
    body.extend_from_slice(&IOAPIC_GSI_BASE.to_le_bytes());
    entry(ENTRY_IO_APIC, &body)
}

fn isa_irq0_override() -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    body.push(0); // bus: ISA
    body.push(0); // source: IRQ0
    body.extend_from_slice(&ISA_IRQ0_GSI.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes()); // conforms to bus spec
    entry(ENTRY_INTERRUPT_SOURCE_OVERRIDE, &body)
}

fn local_apic_nmi_entry() -> Vec<u8> {
    let mut body = Vec::with_capacity(4);
    body.push(LAPIC_NMI_ALL_PROCESSORS);
    body.extend_from_slice(&0u16.to_le_bytes()); // conforms to bus spec
    body.push(LAPIC_NMI_LINT1);
    entry(ENTRY_LOCAL_APIC_NMI, &body)
}

/// Build the MADT describing `cpus` processors (1..=255).
pub fn build_madt(cpus: u8) -> Vec<u8> {
    let cpus = cpus.max(1);
    let mut out = header(b"APIC", 3, b"AEMUAPIC").to_vec();
    out.extend_from_slice(&LOCAL_APIC_ADDRESS.to_le_bytes());
    // PCAT_COMPAT: a dual 8259 is present (KVM's in-kernel irqchip includes it).
    out.extend_from_slice(&1u32.to_le_bytes());
    for cpu in 0..cpus {
        out.extend_from_slice(&local_apic_entry(cpu));
    }
    out.extend_from_slice(&io_apic_entry());
    out.extend_from_slice(&isa_irq0_override());
    out.extend_from_slice(&local_apic_nmi_entry());
    finalize(out)
}

/// A parsed MADT entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MadtEntry {
    LocalApic { uid: u8, apic_id: u8, enabled: bool },
    IoApic { id: u8, address: u32, gsi_base: u32 },
    IsaIrqOverride { source: u8, gsi: u32 },
    LocalApicNmi { uid: u8, lint: u8 },
    Other { kind: u8, len: u8 },
}

/// Parse the entries of an AEMU-built MADT (or any well-formed one).
pub fn parse_madt(bytes: &[u8]) -> Option<(u32, Vec<MadtEntry>)> {
    if bytes.len() < MADT_HEADER_LEN || &bytes[0..4] != b"APIC" {
        return None;
    }
    let length = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    if length < MADT_HEADER_LEN || length > bytes.len() {
        return None;
    }
    let local_apic = u32::from_le_bytes(bytes[HEADER_LEN..HEADER_LEN + 4].try_into().ok()?);
    let mut entries = Vec::new();
    let mut offset = MADT_HEADER_LEN;
    while offset + 2 <= length {
        let kind = bytes[offset];
        let len = bytes[offset + 1] as usize;
        if len < 2 || offset + len > length {
            return None;
        }
        let body = &bytes[offset + 2..offset + len];
        let parsed = match kind {
            ENTRY_LOCAL_APIC if body.len() >= 6 => MadtEntry::LocalApic {
                uid: body[0],
                apic_id: body[1],
                enabled: u32::from_le_bytes(body[2..6].try_into().ok()?) & 1 != 0,
            },
            ENTRY_IO_APIC if body.len() >= 10 => MadtEntry::IoApic {
                id: body[0],
                address: u32::from_le_bytes(body[2..6].try_into().ok()?),
                gsi_base: u32::from_le_bytes(body[6..10].try_into().ok()?),
            },
            ENTRY_INTERRUPT_SOURCE_OVERRIDE if body.len() >= 8 => MadtEntry::IsaIrqOverride {
                source: body[1],
                gsi: u32::from_le_bytes(body[2..6].try_into().ok()?),
            },
            ENTRY_LOCAL_APIC_NMI if body.len() >= 4 => MadtEntry::LocalApicNmi {
                uid: body[0],
                lint: body[3],
            },
            _ => MadtEntry::Other {
                kind,
                len: len as u8,
            },
        };
        entries.push(parsed);
        offset += len;
    }
    Some((local_apic, entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::table_checksum;

    #[test]
    fn single_cpu_madt_describes_apic_topology() {
        let madt = build_madt(1);
        assert_eq!(&madt[0..4], b"APIC");
        assert_eq!(table_checksum(&madt), 0);
        // One LAPIC (8) + IOAPIC (12) + ISO (12) + NMI (6) = 38 bytes of entries.
        assert_eq!(madt.len(), MADT_HEADER_LEN + 38);
        let (lapic_addr, entries) = parse_madt(&madt).unwrap();
        assert_eq!(lapic_addr, LOCAL_APIC_ADDRESS);
        assert_eq!(
            entries,
            vec![
                MadtEntry::LocalApic {
                    uid: 0,
                    apic_id: 0,
                    enabled: true
                },
                MadtEntry::IoApic {
                    id: 0,
                    address: IOAPIC_ADDRESS,
                    gsi_base: 0
                },
                MadtEntry::IsaIrqOverride { source: 0, gsi: 2 },
                MadtEntry::LocalApicNmi { uid: 0xff, lint: 1 },
            ]
        );
    }

    #[test]
    fn cpu_count_controls_local_apic_entries() {
        let madt = build_madt(4);
        let (_, entries) = parse_madt(&madt).unwrap();
        let local_apics: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry {
                MadtEntry::LocalApic { uid, apic_id, .. } => Some((*uid, *apic_id)),
                _ => None,
            })
            .collect();
        assert_eq!(local_apics, vec![(0, 0), (1, 1), (2, 2), (3, 3)]);
        assert_eq!(madt.len(), MADT_HEADER_LEN + 4 * 8 + 12 + 12 + 6);
    }

    #[test]
    fn zero_cpus_is_treated_as_one() {
        assert_eq!(build_madt(0), build_madt(1));
    }
}
