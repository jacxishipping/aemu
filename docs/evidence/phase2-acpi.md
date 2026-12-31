# Phase 2 Task D — ACPI discovery firmware (`aemu-fw`)

Recorded 2027-01-01 on the AEMU native KVM backend (pure-Rust microVM, no QEMU,
no Android SDK emulator) using the Alpine `vmlinuz-virt` kernel and an initramfs
that only loads `virtio_mmio`, `virtio_blk` and `virtio_console` modules. The
kernel command line carries **no** `virtio_mmio.device=` hints.

## What the firmware describes

`crates/aemu-fw` builds and checksums six tables, 16-byte aligned, all inside
the reserved FSEG window below 1 MiB, and the VMM copies them into guest RAM
before boot and hands the RSDP address to Linux in `boot_params.acpi_rsdp_addr`
(offset `0x070`, boot protocol ≥ 2.15):

| Table | Address (default) | Size | Contents |
|-------|-------------------|------|----------|
| RSDP  | `0xe0000` | 36 (`0x24`) | rev 2, legacy + extended checksums, points at RSDT and XSDT |
| XSDT  | `0xe0030` | 60 (`0x3c`) | FADT, MADT, DSDT entries (64-bit) |
| RSDT  | `0xe0070` | 48 (`0x30`) | same three entries (32-bit) |
| FADT  | `0xe00a0` | 276 (`0x114`) | `FACP` rev 6 |
| MADT  | `0xe01c0` | 44 + entries (`0x52` for 1 CPU) | `APIC` rev 3 |
| DSDT  | `0xe0220` | varies | `DSDT` rev 2, AML bytecode |

- **FADT** (`FACP`, ACPI 6 table layout, 276 bytes): SCI interrupt 9; PM1a
  event block `0x600` len 4 and PM1a control block `0x604` len 2 (both also in
  the 64-bit `X_` generic address fields with matching bit widths, which ACPICA
  requires when hardware-reduced ACPI is not declared); no PM timer, GPE, SMI
  command or FACS (all zero, as QEMU microvm and Firecracker omit the FACS);
  reset register = SystemIO port `0xcf9`, value `0x06` (`RESET_REG_SUP`);
  `WBINVD`; IA-PC boot flags: no VGA, no MSI, no ASPM, no CMOS RTC. ACPI has
  no "no PCI" boot flag — Linux still prints "ACPI FADT declares the system
  doesn't support MSI" and reports no PCI host bridge from the empty `\_SB`.
- **MADT** (`APIC`, rev 3): local APIC at `0xfee00000`, `PCAT_COMPAT` set (KVM's
  in-kernel irqchip includes the dual 8259), one Local APIC entry per CPU
  (only the BSP runs, so the VMM advertises 1), one I/O APIC at `0xfec00000`
  with GSI base 0 (the kernel reports GSI 0–23), an IRQ0→GSI2 interrupt source
  override for the 8254 PIT, and a Local APIC NMI on LINT1 for all processors.
- **DSDT**: `Scope (\_SB_)` with one `Device (Vnnn)` per attached virtio-mmio
  slot: `_HID "LNRO0005"`, `_UID` = slot index, `_CRS` = `Memory32Fixed`
  (read/write, slot base, `0x1000`) plus a level-triggered active-high
  exclusive interrupt descriptor carrying the slot's GSI (the extended
  interrupt descriptor is used even for IRQs ≤ 15), and root `Name (_S5,
  Package {0,0,0,0})`. AML bytes were verified against `iasl` 20230628 output
  for the equivalent ASL (unit test `matches_iasl_reference_for_two_slots`;
  `iasl` is not a build dependency).
- **Slot IRQs** stay the legacy lines 5, 6, 7, 10, 11, 12, 13, 15 routed
  through the I/O APIC; the DSDT presents them as GSIs, so this also works for
  higher GSIs later.

## Hand-off and VMM changes

- `VmConfig.acpi: bool` (default `true`). When enabled, `NativeVm::new` builds
  the tables for the attached slots, writes every blob into guest memory and
  passes `RSDP = 0xe0000` into the zero page; `effective_cmdline` then appends
  **no** `virtio_mmio.device=` entries (they would create duplicate platform
  devices for the same register window). `acpi: false` (or
  `boot_linux --no-acpi`) keeps the Task C command-line path; it was re-tested
  and still registers `virtio-mmio.0 at 0xd0000000-0xd0000fff, IRQ 5` and reads
  `vda`.
- The 16-bit PM1a control port `0x604` already existed as a debug poweroff
  port; it now also recognises an ACPI S5 write (`SLP_EN` bit 13 set with
  `SLP_TYP` bits 10–12 = 0) as `VmExitReason::Shutdown`.

## Evidence — virtio-blk + virtio-console discovered through ACPI

Initramfs init: `modprobe virtio_mmio; modprobe virtio_blk; modprobe
virtio_console`, dumps platform devices and `/proc/interrupts`, reads the first
16 bytes of `/dev/vda` (raw image starting with `AEMU-DISK-SECTOR!`), writes
`AEMU_CONSOLE_HELLO` to `/dev/hvc0`, then powers off through sysrq (`o` →
kernel `pm_power_off` → ACPI S5).

Command:

```
target/debug/examples/boot_linux --disk /tmp/vda.img --console \
  /tmp/aemu-boot/vmlinuz-virt /tmp/initramfs-acpi-test.gz 256 30000
```

Serial console:

```
[    0.004519] ACPI: RSDP 0x00000000000E0000 000024 (v02 AEMU  )
[    0.004521] ACPI: XSDT 0x00000000000E0030 00003C (v01 AEMU   AEMUXSDT 00000001 AEMU 00000001)
[    0.004526] ACPI: FACP 0x00000000000E00A0 000114 (v06 AEMU   AEMUFACP 00000001 AEMU 00000001)
[    0.004529] ACPI: DSDT 0x00000000000E0220 0000AF (v02 AEMU   AEMUDSDT 00000001 AEMU 00000001)
[    0.004530] ACPI: APIC 0x00000000000E01C0 000052 (v03 AEMU   AEMUAPIC 00000001 AEMU 00000001)
[    0.023728] ACPI: LAPIC_NMI (acpi_id[0xff] dfl dfl lint[0x1])
[    0.023790] IOAPIC[0]: apic_id 0, version 17, address 0xfec00000, GSI 0-23
[    0.023793] ACPI: INT_SRC_OVR (bus 0 bus_irq 0 global_irq 2 dfl dfl)
[    0.023796] ACPI: Using ACPI (MADT) for SMP configuration information
[    0.222463] ACPI: PM: (supports S0 S5)
[    0.223274] ACPI: Using IOAPIC for interrupt routing
[    0.602691] virtio_blk virtio0: 1/0/0 default/read/poll queues
[    0.604344] virtio_blk virtio0: [vda] 8 512-byte logical blocks (4.10 kB/4.00 KiB)
AEMU-PROBE: platform: LNRO0005:00 LNRO0005:01 serial8250
AEMU-PROBE: dev LNRO0005:00 hid=LNRO0005 uid=0 path=\_SB_.V000
AEMU-PROBE: dev LNRO0005:01 hid=LNRO0005 uid=1 path=\_SB_.V001
AEMU-PROBE: /sys/block: vda
AEMU-PROBE: disk=8 sectors
AEMU-PROBE: first16=41454d552d4449534b2d534543544f52
AEMU_VIRTIO_OK
AEMU-PROBE: hvc=/dev/hvc0 /dev/hvc1 /dev/hvc2 /dev/hvc3 /dev/hvc4 /dev/hvc5 /dev/hvc6 /dev/hvc7
AEMU-PROBE: gsi:  5: 2 IO-APIC 5-fasteoi virtio0; 6: 2 IO-APIC 6-fasteoi virtio1;
[    1.618372] sysrq: Power Off
[    1.618886] ACPI: PM: Preparing to enter system sleep state S5
[    1.619617] reboot: Power down
summary: elapsed_ms=1985 serial_bytes=16306 exit=Shutdown
--- virtio-console ---
AEMU_CONSOLE_HELLO
```

- `LNRO0005:00` lives at ACPI path `\_SB_.V000` (slot 0, `0xd0000000`, GSI 5)
  and binds `virtio_blk`; `LNRO0005:01` is `\_SB_.V001` (slot 1, `0xd0001000`,
  GSI 6) and binds `virtio_console`.
- Both devices take their register window and IRQ from `_CRS` (no command line
  hints): `/proc/interrupts` shows GSI 5 and GSI 6 as `IO-APIC ...-fasteoi`
  lines for `virtio0` and `virtio1`.
- `first16=41454d55 2d444953 4b2d5345 43544f52` is ASCII `AEMU-DISK-SECTOR`,
  so block reads completed through the split virtqueue with `KVM_IRQ_LINE`
  delivery to the I/O APIC pin.
- ACPI poweroff works: the `_S5` sleep type 0 write to PM1a control `0x604`
  ends the VM with `exit=Shutdown` in 1.985 s (no timeout).

## Tests

`crates/aemu-fw` unit tests (30): RSDP checksums and validation; XSDT/RSDT
entry round-trip; FADT length, checksum, required PM1a blocks and matching
`X_` generic addresses, reset register; MADT entry parse for 1 and 4 CPUs;
DSDT byte-for-byte match against the `iasl` reference, device/CRS decoder
round-trips for 0..16 slots, package-length widths, OneOp/ZeroOp `_UID`
encoding; layout, alignment, FSEG bounds, maximum 16 slots + 255 CPUs, and
rejection of bad configurations.

`crates/aemu-vmm` adds tests for the `acpi` config switch, firmware built from
the attached bus slots, no hints appended when ACPI is on, zero-page
`acpi_rsdp_addr` hand-off, writing blobs into guest memory, and S5 write
detection. `scripts/native-smoke.sh` and the Task C boot commands continue to
pass with ACPI enabled (no devices attached → DSDT with only `_S5`).

## Limits

- The MADT always advertises 1 CPU; AP bring-up (INIT/SIPI) and multi-vCPU
  are Wave 2 work.
- No DSDT `_PRT`/PCI host bridge and no `\_SB` devices beyond the virtio-mmio
  slots and the ACPI-enumerated `serial8250` (which Linux finds through its
  PNP/8250 platform probe, not through our DSDT).
- The PM1 blocks are declared for ACPICA validation but not emulated; only the
  S5 control write is interpreted. There is no SCI event source and no GPE.
