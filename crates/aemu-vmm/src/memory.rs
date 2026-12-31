use aemu_core::{AemuError, Result};
use vm_memory::{GuestAddress, GuestMemoryBackend, GuestMemoryMmap};

/// Anonymous host-backed guest RAM.
pub type GuestMemory = GuestMemoryMmap<()>;

/// Guest physical address of the Linux boot zero page.
pub const ZERO_PAGE_START: u64 = 0x7000;
/// Guest physical address of the kernel command line buffer.
pub const CMDLINE_START: u64 = 0x20000;
/// Maximum accepted command line length, including the trailing NUL.
pub const CMDLINE_MAX_SIZE: u64 = 2048;
/// First high-memory address accepted by the bzImage loader.
pub const HIMEM_START: u64 = 0x0010_0000;
/// Initial (and only) boot stack pointer.
pub const BOOT_STACK_POINTER: u64 = 0x8ff0;
/// Address of the four-entry boot GDT.
pub const BOOT_GDT_OFFSET: u64 = 0x500;
/// Address of the one-entry boot IDT.
pub const BOOT_IDT_OFFSET: u64 = 0x520;
/// Identity page tables for the first 1 GiB (PML4, PDPTE, 512 x 2 MiB PDEs).
pub const BOOT_PML4_OFFSET: u64 = 0x9000;
pub const BOOT_PDPTE_OFFSET: u64 = 0xa000;
pub const BOOT_PDE_OFFSET: u64 = 0xb000;
/// End of the conventional low-memory RAM reported in the e820 map.
pub const LOW_RAM_END: u64 = 0x9_fc00;
/// End of the reserved hole below 1 MiB.
pub const RESERVED_HOLE_END: u64 = 0x10_0000;

/// Allocate zeroed guest RAM at guest physical address 0.
pub fn map_guest_memory(memory_mb: u32) -> Result<GuestMemory> {
    let bytes = u64::from(memory_mb)
        .checked_mul(1024 * 1024)
        .ok_or_else(|| AemuError::InvalidInput("guest memory size overflow".to_string()))?;
    let bytes = usize::try_from(bytes).map_err(|_| {
        AemuError::InvalidInput("guest memory does not fit in host address space".to_string())
    })?;
    GuestMemoryMmap::<()>::from_ranges(&[(GuestAddress(0), bytes)]).map_err(|err| {
        AemuError::Backend(format!(
            "failed to map {memory_mb} MiB of guest RAM: {err:?}"
        ))
    })
}

/// Host virtual address backing guest physical address 0.
///
/// The returned pointer is valid for as long as the `GuestMemory` mapping is
/// alive and is used only to register KVM's slot 0.
pub fn host_base_address(mem: &GuestMemory) -> Result<u64> {
    let ptr = mem
        .get_host_address(GuestAddress(0))
        .map_err(|err| AemuError::Backend(format!("guest RAM has no host mapping: {err}")))?;
    Ok(ptr as u64)
}
