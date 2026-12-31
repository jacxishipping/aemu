use crate::error::kvm_setup_error;
use crate::loader::{BootImage, initial_stack_and_zero_page, write_protected_mode_tables};
use crate::memory::{BOOT_GDT_OFFSET, BOOT_IDT_OFFSET, GuestMemory};
use aemu_core::Result;
use kvm_bindings::{CpuId, kvm_fpu, kvm_regs, kvm_segment, kvm_sregs};
use kvm_ioctls::VcpuFd;

const EFER_LME: u64 = 0x0000_0100;
const EFER_LMA: u64 = 0x0000_0400;
const X86_CR0_PE: u64 = 0x0000_0001;
const X86_CR0_PG: u64 = 0x8000_0000;
const X86_CR4_PAE: u64 = 0x0000_0020;
const BOOT_CPUID_ENTRIES: usize = kvm_bindings::KVM_MAX_CPUID_ENTRIES;

/// Construct a conventional x86 GDT segment descriptor from Linux's
/// `arch/x86/include/asm/segment.h` encoding.
pub fn gdt_entry(flags: u16, base: u32, limit: u32) -> u64 {
    ((u64::from(base) & 0xff00_0000) << (56 - 24))
        | ((u64::from(flags) & 0x0000_f0ff) << 40)
        | ((u64::from(limit) & 0x000f_0000) << (48 - 16))
        | ((u64::from(base) & 0x00ff_ffff) << 16)
        | (u64::from(limit) & 0x0000_ffff)
}

fn base(entry: u64) -> u64 {
    ((entry & 0xff00_0000_0000_0000) >> 32)
        | ((entry & 0x0000_00ff_0000_0000) >> 16)
        | ((entry & 0x0000_0000_ffff_0000) >> 16)
}

fn limit(entry: u64) -> u32 {
    let raw = (((entry & 0x000f_0000_0000_0000) >> 32) | (entry & 0xffff)) as u32;
    if entry & 0x0080_0000_0000_0000 != 0 {
        (raw << 12) | 0xfff
    } else {
        raw
    }
}

fn bit(entry: u64, shift: u32) -> u8 {
    ((entry >> shift) & 1) as u8
}

/// Decode a GDT descriptor into the `kvm_segment` layout expected by
/// `KVM_SET_SREGS`.
pub fn segment_from_gdt(entry: u64, table_index: u8) -> kvm_segment {
    let flags = ((entry >> 40) & 0xff) as u8;
    kvm_segment {
        base: base(entry),
        limit: limit(entry),
        selector: u16::from(table_index) * 8,
        type_: flags & 0x0f,
        present: (flags >> 7) & 1,
        dpl: (flags >> 5) & 0x03,
        db: bit(entry, 54),
        s: (flags >> 4) & 1,
        l: bit(entry, 53),
        g: bit(entry, 55),
        avl: bit(entry, 52),
        padding: 0,
        unusable: u8::from((flags & 0x80) == 0),
    }
}

/// Configure the boot vCPU for the Linux x86_64 direct-boot protocol.
///
/// The guest starts in 64-bit long mode with an identity map of the first
/// 1 GiB, CS/DS revealed from the boot GDT, `rsi` pointing at the zero page,
/// and `rip` at the 64-bit bzImage entry. This mirrors the register state
/// required by `Documentation/arch/x86/boot.rst`.
pub fn configure_boot_vcpu(
    vcpu: &VcpuFd,
    kvm_cpuid: &CpuId,
    mem: &GuestMemory,
    image: &BootImage,
) -> Result<()> {
    vcpu.set_cpuid2(kvm_cpuid)
        .map_err(|err| kvm_setup_error("KVM_SET_CPUID2", err))?;

    let fpu = kvm_fpu {
        fcw: 0x037f,
        mxcsr: 0x1f80,
        ..Default::default()
    };
    vcpu.set_fpu(&fpu)
        .map_err(|err| kvm_setup_error("KVM_SET_FPU", err))?;

    let mut sregs: kvm_sregs = vcpu
        .get_sregs()
        .map_err(|err| kvm_setup_error("KVM_GET_SREGS", err))?;
    let code_seg = segment_from_gdt(gdt_entry(0xa09b, 0, 0xfffff), 1);
    let data_seg = segment_from_gdt(gdt_entry(0xc093, 0, 0xfffff), 2);
    let tss_seg = segment_from_gdt(gdt_entry(0x808b, 0, 0xfffff), 3);

    let cr3 = write_protected_mode_tables(mem)?;
    sregs.gdt.base = BOOT_GDT_OFFSET;
    sregs.gdt.limit = 4 * 8 - 1;
    sregs.idt.base = BOOT_IDT_OFFSET;
    sregs.idt.limit = 7;
    sregs.cs = code_seg;
    sregs.ds = data_seg;
    sregs.es = data_seg;
    sregs.fs = data_seg;
    sregs.gs = data_seg;
    sregs.ss = data_seg;
    sregs.tr = tss_seg;
    sregs.cr3 = cr3;
    sregs.cr4 |= X86_CR4_PAE;
    sregs.efer |= EFER_LME | EFER_LMA;
    sregs.cr0 |= X86_CR0_PE | X86_CR0_PG;
    vcpu.set_sregs(&sregs)
        .map_err(|err| kvm_setup_error("KVM_SET_SREGS", err))?;

    let (stack_pointer, zero_page) = initial_stack_and_zero_page();
    let regs = kvm_regs {
        rflags: 0x0000_0000_0000_0002,
        rip: image.entry,
        rsp: stack_pointer,
        rbp: stack_pointer,
        rsi: zero_page,
        ..Default::default()
    };
    vcpu.set_regs(&regs)
        .map_err(|err| kvm_setup_error("KVM_SET_REGS", err))?;
    Ok(())
}

/// Return KVM's supported CPUID table. Kept here so tests can inspect the
/// entry-count choice without constructing a VM.
pub fn cpuid_entry_limit() -> usize {
    BOOT_CPUID_ENTRIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdt_encoding_matches_linux_descriptors() {
        assert_eq!(gdt_entry(0xa09b, 0, 0xfffff), 0xaf_9b00_0000_ffff);
        assert_eq!(gdt_entry(0xc093, 0, 0xfffff), 0xcf_9300_0000_ffff);
        assert_eq!(gdt_entry(0x808b, 0, 0xfffff), 0x8f_8b00_0000_ffff);
        let seg = segment_from_gdt(gdt_entry(0xa09b, 0, 0xfffff), 1);
        assert_eq!(seg.selector, 0x08);
        assert_eq!(seg.l, 1);
        assert_eq!(seg.db, 0);
        assert!(seg.present == 1 && seg.s == 1 && seg.type_ == 0xb);
        assert_eq!(seg.limit, 0xffff_ffff);
    }
}
