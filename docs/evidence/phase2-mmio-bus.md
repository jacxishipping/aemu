# Phase 2 Task C — platform MMIO bus for virtio-mmio slots

Recorded 2027-01-01 on the AEMU native KVM backend (pure-Rust microVM, no QEMU,
no Android SDK emulator) using the Alpine `vmlinuz-virt` kernel from
`scripts/native-smoke.sh` plus purpose-built initramfs images.

## Platform facts

- Slots: 8 modern virtio-mmio v2 register blocks at `0xd000_0000 + slot * 0x1000`.
- Interrupt lines per slot (legacy ISA lines unclaimed by a PCI/IDE/PS-2-less
  microVM): 5, 6, 7, 10, 11, 12, 13, 15. RTC (8), ACPI SCI (9) and the 8250s
  (3, 4) are never used. Slots are discovered from `virtio_mmio.device=`
  command line entries appended by `NativeVm::new`; firmware (ACPI DSDT,
  Task D) will supersede this.
- IRQ delivery reuses the existing in-kernel irqchip: after each MMIO write the
  bus interrupt bitmap is compared with the previously applied levels and
  `VmFd::set_irq_line(irq, level)` is called for changed lines.

## Bugs found by booting a real kernel

1. **MMIO feature register offsets were swapped.** The transport had
   `DeviceFeaturesSel` at `0x010` and `DeviceFeatures` at `0x014`; the virtio
   spec (and Linux `virtio_mmio.c`) puts data at `0x010` and the selector at
   `0x014` (same for the driver registers: `0x020` data, `0x024` selector).
   Linux therefore read the high feature word as zero and logged
   `virtio_blk virtio0: New virtio-mmio devices (version 2) must provide VIRTIO_F_VERSION_1 feature!`
   Fixed in `crates/aemu-virtio/src/mmio.rs`.
2. **VERSION_1 was only offered by multiport console.** `BlockDevice` never set
   bit 32 (`VIRTIO_F_VERSION_1`) and `ConsoleDevice` set it only when
   multiport was enabled, so a version-2 MMIO transport always failed feature
   negotiation. Both devices now always offer `VIRTIO_F_VERSION_1`
   (`crates/aemu-virtio/src/block.rs`, `console.rs`).
3. **GSIs above 15 cannot be requested from the command line on x86** without
   firmware IRQ routing tables: `request_irq(16)` returned `-EINVAL`
   (`virtio_blk probe failed with error -22`) even though the mmio slot had been
   registered with `IRQ 16`. The platform now assigns legacy ISA lines (see
   above) for slots 0..7.

## Evidence — virtio-blk over MMIO (slot 0, IRQ 5)

Guest init: `modprobe virtio_mmio; modprobe virtio_blk`, prints its `vda`
capacity and first 16 bytes (raw image `/tmp/vda.img` starting with
`AEMU-DISK-SECTOR!`). Serial console lines:

```
[    0.275786] virtio-mmio: Registering device virtio-mmio.0 at 0xd0000000-0xd0000fff, IRQ 5.
[    2.418190] virtio_blk virtio0: 1/0/0 default/read/poll queues
[    2.419233] virtio_blk virtio0: [vda] 8 512-byte logical blocks (4.10 kB/4.00 KiB)
AEMU-PROBE: /sys/block: vda
AEMU-PROBE: disk=8 sectors
AEMU-PROBE: first16=41454d552d4449534b2d534543544f52
AEMU_VIRTIO_OK
```

`41454d55 2d444953 4b2d5345 43544f52` is ASCII `AEMU-DISK-SECTOR`: the read
completed through the split virtqueue with queue-notify processing in the bus
and interrupt delivery on line 5 (the kernel's block layer waits on that IRQ).

Command:

```
target/debug/examples/boot_linux --disk /tmp/vda.img \
  /tmp/aemu-boot/vmlinuz-virt /tmp/initramfs-virtio-test.gz 256 25000
```

## Evidence — virtio-console over MMIO (slot 1, IRQ 6)

Guest init: `modprobe virtio_mmio; modprobe virtio_console`, writes
`AEMU_CONSOLE_HELLO` to `/dev/hvc0`; the VMM captures host-side console output
into `BootOutcome.virtio_console` (example prints it on stderr).

```
[    0.290210] virtio-mmio: Registering device virtio-mmio.0 at 0xd0001000-0xd0001fff, IRQ 6.
AEMU-PROBE: hvc=/dev/hvc0 /dev/hvc1 /dev/hvc2 /dev/hvc3 /dev/hvc4 /dev/hvc5 /dev/hvc6 /dev/hvc7
AEMU_CONSOLE_OK
--- virtio-console ---
AEMU_CONSOLE_HELLO
```

## Tests

- `crates/aemu-vmm/src/bus.rs` (no KVM): slot mapping and IRQ table, attach
  range/conflict errors, magic/version/device-id/vendor reads, VERSION_1
  offered adjacent to the selector, config space reads, inert
  unassigned/out-of-range/cross-slot accesses, sub-word register reads, a full
  block read round trip with IRQ status raise/ack and bitmap mapping,
  progress preserved across repeated notifies, device reset and bus reset,
  console transmit reaching host output, console receive notify without input
  leaving buffers queued, FEATURES_OK rejected without DRIVER.
- `crates/aemu-vmm/src/vm.rs`: cmdline `virtio_mmio.device=` append/dedup and
  slot-conflict attach.
- `cargo test -p aemu-virtio -p aemu-vmm -p aemu-runtime` passes
  (virtio 26, vmm 29, runtime native smoke 1); clippy `-D warnings` and
  `cargo fmt --check` clean for the touched crates.

## Not yet done

- Firmware (ACPI) discovery for the slots landed in Task D (`docs/evidence/phase2-acpi.md`)
  and is now the default; the command line entries
  are appended automatically until then.
- Only virtio-blk (slot 0) and virtio-console (slot 1) are configurable in
  `VmConfig` (`virtio_blk: Option<PathBuf>`, `virtio_console: bool`); GPU and
  input attach in Wave 2.
- Interrupts are level-synced after MMIO writes only (no IOMMU/MSI-X);
  device-to-guest notifications happen on queue notify and config reads do not
  raise `INTERRUPT_CONFIG`.
