use crate::error::kvm_error;
use crate::memory::{
    BOOT_GDT_OFFSET, BOOT_IDT_OFFSET, BOOT_PDE_OFFSET, BOOT_PDPTE_OFFSET, BOOT_PML4_OFFSET,
    BOOT_STACK_POINTER, CMDLINE_MAX_SIZE, CMDLINE_START, GuestMemory, HIMEM_START, LOW_RAM_END,
    RESERVED_HOLE_END, ZERO_PAGE_START,
};
use aemu_core::{AemuError, Result};
use linux_loader::loader::bootparam::{boot_e820_entry, boot_params, setup_header};
use linux_loader::loader::{KernelLoader, bzimage::BzImage};
use std::io::Cursor;
use vm_memory::{Address, ByteValued, Bytes, GuestAddress, GuestMemoryBackend, GuestMemoryRegion};

/// x86 boot protocol `XLF_KERNEL_64`: a 64-bit entry point exists at
/// `kernel_load + 0x200`.
const XLF_KERNEL_64: u16 = 0x0001;
/// Offset of the 64-bit entry point from the bzImage load address.
pub const BZIMAGE_64BIT_ENTRY_OFFSET: u64 = 0x200;
/// Linux boot protocol version 2.12 introduced `xloadflags`/64-bit entry.
const MIN_BOOT_PROTOCOL: u16 = 0x020c;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
const KERNEL_LOADER_OTHER: u8 = 0xff;
const KERNEL_BOOT_FLAG_MAGIC: u16 = 0xaa55;
const KERNEL_HDR_MAGIC: u32 = 0x5372_6448;
const KERNEL_MIN_ALIGNMENT: u32 = 0x10_0000;

/// Description of a kernel/initrd successfully written into guest memory.
#[derive(Debug, Clone, PartialEq)]
pub struct BootImage {
    /// 64-bit entry point (`kernel_load + 0x200`).
    pub entry: u64,
    /// Guest physical address where the bzImage payload begins.
    pub kernel_load: u64,
    /// End of the bzImage payload as loaded.
    pub kernel_end: u64,
    /// Conservative end of the kernel's decompression footprint.
    pub boot_end: u64,
    /// Guest physical range occupied by the initrd, when present.
    pub initrd: Option<(u64, u64)>,
    /// Boot protocol header copied into the zero page.
    pub header: setup_header,
}

/// Load a bzImage and optional initrd, write the command line and construct
/// the Linux boot zero page at `0x7000`.
///
/// `acpi_rsdp` is the guest physical address of the ACPI RSDP handed to the
/// kernel through `boot_params.acpi_rsdp_addr` (zero when no ACPI tables are
/// present, which makes the kernel fall back to scanning the FSEG).
pub fn load_guest(
    mem: &GuestMemory,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    acpi_rsdp: Option<u64>,
) -> Result<BootImage> {
    if cmdline.len() + 1 > CMDLINE_MAX_SIZE as usize {
        return Err(AemuError::InvalidInput(format!(
            "kernel command line is {} bytes; maximum is {}",
            cmdline.len(),
            CMDLINE_MAX_SIZE - 1
        )));
    }
    if cmdline.as_bytes().contains(&0) {
        return Err(AemuError::InvalidInput(
            "kernel command line must not contain NUL bytes".to_string(),
        ));
    }

    let mem_size = mem
        .find_region(GuestAddress(0))
        .map(|region| region.len())
        .ok_or_else(|| AemuError::Backend("guest memory has no region at address 0".to_string()))?;

    let mut cursor = Cursor::new(kernel);
    let loaded = BzImage::load(mem, None, &mut cursor, Some(GuestAddress(HIMEM_START)))
        .map_err(|err| AemuError::InvalidInput(format!("failed to load bzImage: {err}")))?;

    let header = loaded.setup_header.ok_or_else(|| {
        AemuError::InvalidInput("bzImage did not yield a setup header".to_string())
    })?;
    let version = header.version;
    let xloadflags = header.xloadflags;
    if version < MIN_BOOT_PROTOCOL || xloadflags & XLF_KERNEL_64 == 0 {
        return Err(AemuError::Unsupported(format!(
            "bzImage lacks a 64-bit entry point (boot protocol 0x{version:04x}, xloadflags 0x{xloadflags:04x})"
        )));
    }

    let entry = loaded
        .kernel_load
        .raw_value()
        .checked_add(BZIMAGE_64BIT_ENTRY_OFFSET)
        .ok_or_else(|| AemuError::InvalidInput("kernel entry address overflow".to_string()))?;

    // The decompressor writes up to `kernel_load + init_size`; reserve that
    // footprint so the initrd and boot data never sit inside it.
    let init_size = u64::from(header.init_size);
    let boot_end = loaded
        .kernel_end
        .max(loaded.kernel_load.raw_value().saturating_add(init_size));
    if boot_end > mem_size {
        return Err(AemuError::InvalidInput(format!(
            "guest RAM ({mem_size} bytes) is too small for the kernel (needs at least {boot_end} bytes)"
        )));
    }

    let initrd_range = if let Some(bytes) = initrd {
        let initrd_size = bytes.len() as u64;
        if initrd_size == 0 {
            None
        } else {
            // Keep the initrd below the header limit and below 4 GiB so the
            // 32-bit ramdisk_image/ramdisk_size fields are always valid.
            let mem_top = mem_size.min(1u64 << 32);
            let header_max = u64::from(header.initrd_addr_max);
            let limit = if header_max != 0 {
                mem_top.min(header_max)
            } else {
                mem_top
            };
            if initrd_size > limit {
                return Err(AemuError::InvalidInput(format!(
                    "initrd ({initrd_size} bytes) does not fit below the boot limit ({limit} bytes)"
                )));
            }
            let start = (limit - initrd_size) & !0xfff;
            if start < boot_end {
                return Err(AemuError::InvalidInput(format!(
                    "initrd at 0x{start:x} overlaps kernel footprint ending at 0x{boot_end:x}"
                )));
            }
            mem.write_slice(bytes, GuestAddress(start)).map_err(|err| {
                AemuError::Backend(format!("failed to write initrd at 0x{start:x}: {err:?}"))
            })?;
            Some((start, start + initrd_size))
        }
    } else {
        None
    };

    // Command line: NUL-terminated, inside the boot protocol's low buffer.
    let mut cmdline_bytes = Vec::with_capacity(cmdline.len() + 1);
    cmdline_bytes.extend_from_slice(cmdline.as_bytes());
    cmdline_bytes.push(0);
    mem.write_slice(&cmdline_bytes, GuestAddress(CMDLINE_START))
        .map_err(|err| {
            AemuError::Backend(format!("failed to write kernel command line: {err:?}"))
        })?;

    let mut params = boot_params {
        hdr: header,
        ..Default::default()
    };
    params.hdr.type_of_loader = KERNEL_LOADER_OTHER;
    params.hdr.boot_flag = KERNEL_BOOT_FLAG_MAGIC;
    params.hdr.header = KERNEL_HDR_MAGIC;
    params.hdr.cmd_line_ptr = CMDLINE_START as u32;
    params.ext_cmd_line_ptr = 0;
    params.acpi_rsdp_addr = acpi_rsdp.unwrap_or(0);
    params.hdr.ramdisk_image = initrd_range.map(|(start, _)| start as u32).unwrap_or(0);
    params.hdr.ramdisk_size = initrd_range
        .map(|(start, end)| (end - start) as u32)
        .unwrap_or(0);
    params.ext_ramdisk_image = 0;
    params.ext_ramdisk_size = 0;
    if params.hdr.kernel_alignment == 0 {
        params.hdr.kernel_alignment = KERNEL_MIN_ALIGNMENT;
    }
    if params.hdr.cmdline_size == 0 {
        params.hdr.cmdline_size = CMDLINE_MAX_SIZE as u32;
    }

    let mut entries = [boot_e820_entry::default(); 3];
    entries[0] = boot_e820_entry {
        addr: 0,
        size: LOW_RAM_END,
        r#type: E820_RAM,
    };
    entries[1] = boot_e820_entry {
        addr: LOW_RAM_END,
        size: RESERVED_HOLE_END - LOW_RAM_END,
        r#type: E820_RESERVED,
    };
    entries[2] = boot_e820_entry {
        addr: RESERVED_HOLE_END,
        size: mem_size - RESERVED_HOLE_END,
        r#type: E820_RAM,
    };
    params.e820_entries = entries.len() as u8;
    for (slot, entry) in params.e820_table.iter_mut().zip(entries) {
        *slot = entry;
    }

    mem.write_slice(params.as_slice(), GuestAddress(ZERO_PAGE_START))
        .map_err(|err| AemuError::Backend(format!("failed to write boot params: {err:?}")))?;

    Ok(BootImage {
        entry,
        kernel_load: loaded.kernel_load.raw_value(),
        kernel_end: loaded.kernel_end,
        boot_end,
        initrd: initrd_range,
        header,
    })
}

/// Write the GDT, IDT and identity page tables used by the direct 64-bit
/// Linux boot path. The returned page-table root is loaded into CR3.
pub fn write_protected_mode_tables(mem: &GuestMemory) -> Result<u64> {
    use crate::boot::gdt_entry;

    let gdt = [
        0u64,
        gdt_entry(0xa09b, 0, 0xfffff),
        gdt_entry(0xc093, 0, 0xfffff),
        gdt_entry(0x808b, 0, 0xfffff),
    ];
    for (index, entry) in gdt.iter().enumerate() {
        mem.write_obj(*entry, GuestAddress(BOOT_GDT_OFFSET + (index as u64) * 8))
            .map_err(|err| kvm_error("write GDT", format!("{err:?}")))?;
    }
    mem.write_obj(0u64, GuestAddress(BOOT_IDT_OFFSET))
        .map_err(|err| kvm_error("write IDT", format!("{err:?}")))?;

    // PML4[0] -> PDPTE page (present + writable).
    mem.write_obj(BOOT_PDPTE_OFFSET | 0x03, GuestAddress(BOOT_PML4_OFFSET))
        .map_err(|err| kvm_error("write PML4", format!("{err:?}")))?;
    // PDPTE[0] -> PDE page.
    mem.write_obj(BOOT_PDE_OFFSET | 0x03, GuestAddress(BOOT_PDPTE_OFFSET))
        .map_err(|err| kvm_error("write PDPTE", format!("{err:?}")))?;
    // 512 x 2 MiB identity mappings covering [0, 1 GiB): present, writable, PS.
    for i in 0..512u64 {
        mem.write_obj((i << 21) | 0x83, GuestAddress(BOOT_PDE_OFFSET + i * 8))
            .map_err(|err| kvm_error("write PDE", format!("{err:?}")))?;
    }
    Ok(BOOT_PML4_OFFSET)
}

/// Values needed by the vCPU initial register configuration.
pub fn initial_stack_and_zero_page() -> (u64, u64) {
    (BOOT_STACK_POINTER, ZERO_PAGE_START)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::map_guest_memory;

    fn fake_bzimage(xloadflags: u16, code32_start: u32, initrd_addr_max: u32) -> Vec<u8> {
        const SETUP_SECTS: u8 = 4;
        let setup_len = (SETUP_SECTS as usize + 1) * 512;
        let mut image = vec![0u8; setup_len + 0x1000];
        image[0x1f1] = SETUP_SECTS;
        image[0x1fe] = 0x55;
        image[0x1ff] = 0xaa;
        image[0x202..0x206].copy_from_slice(&KERNEL_HDR_MAGIC.to_le_bytes());
        image[0x206..0x208].copy_from_slice(&MIN_BOOT_PROTOCOL.to_le_bytes());
        image[0x211] = 0x01; // LOADED_HIGH
        image[0x214..0x218].copy_from_slice(&code32_start.to_le_bytes());
        image[0x236..0x238].copy_from_slice(&xloadflags.to_le_bytes());
        image[0x22c..0x230].copy_from_slice(&initrd_addr_max.to_le_bytes());
        image
    }

    #[test]
    fn loads_kernel_initrd_and_zero_page() {
        let mem = map_guest_memory(64).unwrap();
        let kernel = fake_bzimage(XLF_KERNEL_64, 0x10_0000, 0);
        let initrd = vec![0x5a; 0x2000];
        let image =
            load_guest(&mem, &kernel, Some(&initrd), "console=ttyS0 panic=-1", None).unwrap();
        assert_eq!(image.kernel_load, 0x10_0000);
        assert_eq!(image.entry, 0x10_0200);
        let (start, end) = image.initrd.unwrap();
        assert!(start >= image.boot_end);
        assert_eq!(end - start, 0x2000);
        assert_eq!(start % 4096, 0);
        let mut buf = vec![0u8; 0x2000];
        mem.read_slice(&mut buf, GuestAddress(start)).unwrap();
        assert!(buf.iter().all(|b| *b == 0x5a));

        let mut params_bytes = vec![0u8; 4096];
        mem.read_slice(&mut params_bytes, GuestAddress(ZERO_PAGE_START))
            .unwrap();
        assert_eq!(params_bytes[0x1e8], 3, "e820 entry count");
        assert_eq!(params_bytes[0x1f1 + 0x1f], 0xff, "type_of_loader");
        assert_eq!(
            u32::from_le_bytes(params_bytes[0x218..0x21c].try_into().unwrap()) as u64,
            start,
            "ramdisk_image"
        );
        assert_eq!(
            u32::from_le_bytes(params_bytes[0x228..0x22c].try_into().unwrap()) as u64,
            CMDLINE_START,
            "cmd_line_ptr"
        );
        let mut cmd = vec![0u8; 32];
        mem.read_slice(&mut cmd, GuestAddress(CMDLINE_START))
            .unwrap();
        assert!(cmd.starts_with(b"console=ttyS0 panic=-1\0"));
        assert_eq!(
            u64::from_le_bytes(params_bytes[0x070..0x078].try_into().unwrap()),
            0,
            "acpi_rsdp_addr is zero without firmware"
        );
    }

    #[test]
    fn writes_acpi_rsdp_into_boot_params() {
        let mem = map_guest_memory(64).unwrap();
        let kernel = fake_bzimage(XLF_KERNEL_64, 0x10_0000, 0);
        load_guest(&mem, &kernel, None, "console=ttyS0", Some(0xe_0000)).unwrap();
        let mut params_bytes = vec![0u8; 4096];
        mem.read_slice(&mut params_bytes, GuestAddress(ZERO_PAGE_START))
            .unwrap();
        assert_eq!(
            u64::from_le_bytes(params_bytes[0x070..0x078].try_into().unwrap()),
            0xe_0000,
            "boot_params.acpi_rsdp_addr"
        );
    }

    #[test]
    fn rejects_non_64bit_entry() {
        let mem = map_guest_memory(64).unwrap();
        let kernel = fake_bzimage(0, 0x10_0000, 0);
        let err = load_guest(&mem, &kernel, None, "", None).unwrap_err();
        assert!(matches!(err, AemuError::Unsupported(_)), "{err:?}");
    }

    #[test]
    fn rejects_too_small_memory_or_initrd_overlap() {
        let mem = map_guest_memory(32).unwrap();
        let kernel = fake_bzimage(XLF_KERNEL_64, 0x10_0000, 0);
        let err =
            load_guest(&mem, &kernel, Some(&vec![0u8; 31 * 1024 * 1024]), "", None).unwrap_err();
        assert!(matches!(err, AemuError::InvalidInput(_)), "{err:?}");
    }

    #[test]
    fn write_tables_sets_identity_map() {
        let mem = map_guest_memory(32).unwrap();
        let root = write_protected_mode_tables(&mem).unwrap();
        assert_eq!(root, 0x9000);
        let mut entries = [0u8; 8];
        mem.read_slice(&mut entries, GuestAddress(0xb000)).unwrap();
        assert_eq!(u64::from_le_bytes(entries), 0x83);
    }
}
