# Phase 2 boot notes — Android GKI kernel + AOSP image under the AEMU native VMM

Status: research notes for Phase 2 Wave 2/3 (task E). Each claim is tagged.
**Verified** = read from kernel/cuttlefish sources or the local SDK image during
research; **Inferred** = reasoned from those facts but not yet tested on AEMU;
**Open** = needs a measurement before it can be designed around.

## 1. What the native VMM has to provide

AEMU `native` is a KVM x86_64 microVM with a 16550 COM1 UART at port `0x3f8`
(IRQ 4), IN/OUT exits, an MMIO bus (`aemu-vmm` `bus.rs`) with 8 modern
virtio-mmio slots at `0xd000_0000 + n*0x1000`, one IRQ line per slot (legacy
ISA lines 5, 6, 7, 10, 11, 12, 13, 15), and a block device on slot 0 (IRQ 5)
plus virtio-console on slot 1 (IRQ 6). That is enough for a Linux serial
console; Android adds four requirements.

1. **ACPI discovery (Task D, `aemu-fw`).** ACPI HID `LNRO0005` is what
   `virtio_mmio.c` matches (`acpi_device_id virtio_mmio_acpi_match[]`,
   Android `android14-6.1`) — **verified**. So a DSDT with 8 `LNRO0005`
   nodes (`_CRS` = memory range + IRQ, `_STA`) is the discovery path; no PCI
   is needed. The GSI (16..23) vs legacy line question matters: x86 ACPI with
   an interrupt controller must route GSI 16+ through MADT/IOAPIC overrides.
   AEMU's slots currently use legacy lines because in-kernel irqchip cannot
   allocate GSI 16+ from cmdline alone (**verified** by the Task C KVM boot).
   With ACPI, `_CRS` can advertise the legacy line directly (edge-triggered
   ISA IRQ) as an `Interrupt()` descriptor — **Inferred**; if the kernel
   rejects ISA IRQs for `LNRO0005`, the fallback is `virtio_mmio.device=` on
   the cmdline for up to 4 slots, or MADT interrupt-source overrides (**Open**).
2. **GKI kernel + matching modules.** `android14-6.1` x86_64 `gki_defconfig`
   has no `CONFIG_VIRTIO`/`VIRTIO_MMIO` built in — only `VSOCKETS`,
   `VHOST_VSOCK`, `VIRTIO_FS` (**verified**). The device drivers live in
   `kernel/common-modules/virtual-device` `android14-6.1`
   (`virtual_device_core.fragment`): `DRM_VIRTIO_GPU=m`, `VIRTIO_BLK=m`,
   `VIRTIO_NET=m`, `VIRTIO_INPUT=m`, `VIRTIO_CONSOLE=m`, `VIRTIO_VSOCKETS=m`,
   `VIRTIO_PCI=m`; `VIRTIO_MMIO=m` is built through BUILD.bazel /
   `COMMON_GKI_MODULES_LIST` (`virtio_mmio.ko`) — **verified**. So a custom
   VMM needs a GKI x86_64 bzImage **plus** the matching `virtual-device`
   x86_64 `.ko` set (prebuilts: `kernel/prebuilts/6.1/x86-64` and
   `kernel/prebuilts/common-modules/virtual-device/6.1/x86-64`). GKI has
   `CONFIG_MODULE_SIG=y`, `MODULE_SIG_PROTECT=y` (**verified**), so modules
   must be signed by a key in the kernel's keyring: use the prebuilt module
   set from the same build rather than rebuilding modules locally — **Inferred**.
3. **Serial console.** Keep `console=ttyS0,115200 earlycon=uart8250,io,0x3f8,115200`
   on AEMU's existing 16550 at `0x3f8`: cuttlefish uses a platform 8250 MMIO
   for earlycon and `console=hvc0` once virtio-console is up (**verified** that
   this is cuttlefish's pattern); AEMU has no virtio-console `hvc0` yet as a
   kernel console, so ttyS0 is the recommendation — **Inferred** (AEMU's
   Alpine smoke boot already prints on it).
4. **Reasonably sized guest RAM.** Android 14 phone images assume ≥2 GB and
   the AOSP cuttlefish phone config uses more; AEMU's `VmConfig` memory size
   should be configurable (2–4 GB) — **Open** (boot test needed).

## 2. Kernel config requirements (what must be true of the image)

| Capability | Source | Status |
| --- | --- | --- |
| virtio-mmio transport (ACPI `LNRO0005`) | `virtio_mmio.ko` (GKI modules) | verified |
| virtio-gpu DRM + 2D scanout | `virtio_gpu.ko` (`DRM_VIRTIO_GPU=m`) | verified module; AEMU model implements 2D only (Task A) |
| virtio-input (keyboard/pointer) | `virtio_input.ko` (`VIRTIO_INPUT=m`) | verified |
| virtio-net | `VIRTIO_NET=m` | verified |
| virtio-blk | `VIRTIO_BLK=m` | verified |
| virtio-console | `VIRTIO_CONSOLE=m` | verified |
| virtio-vsock | `VIRTIO_VSOCKETS=m`, `VHOST_VSOCK` built-in | verified |
| 8250 serial console | built-in on x86_64 GKI | verified (AEMU boots Linux with it) |
| module signature check | `CONFIG_MODULE_SIG=y`, `MODULE_SIG_PROTECT=y` | verified |
| built-in cmdline | `CONFIG_CMDLINE_BOOL=y`, built-in `"console=ttynull stack_depot_disable=on cgroup_disable=pressure bootconfig"` | verified; `CONFIG_CMDLINE_EXTEND` not confirmed (**Open**) |

GKI has `CONFIG_CMDLINE_BOOL=y` with a built-in string, so the cmdline AEMU
passes in the boot params must be appended, not replaced; if the kernel was
built without `CMDLINE_EXTEND`, the built-in one wins and `console=ttyS0` must
be reached some other way (bootconfig `console=` or an edit to the image) —
**Inferred/Open**. Check on first boot by reading `/proc/cmdline` on the
serial console.

## 3. cmdline, bootconfig and initramfs

- **cmdline** AEMU should pass today: `console=ttyS0,115200
  earlycon=uart8250,io,0x3f8,115200 panic=-1 bootconfig`.
- **bootconfig / `androidboot.*` keys** — cuttlefish's launcher builds these
  (`assemble_cvd/bootconfig_args.cpp`, main branch; **verified** from source):
  - console: `androidboot.console=<dev>`, `androidboot.serialconsole=1` (or
    `=0` to keep the console off; Android 14+ accepts 0 instead of the old
    invalid-path workaround);
  - x86_64: `androidboot.hypervisor.version=cf-<vmm>`,
    `androidboot.hypervisor.vm.supported=1`,
    `androidboot.hypervisor.protected_vm.supported=0`;
  - device identity: `androidboot.serialno=<serial>`, `androidboot.lcd_density`
    from the BoardConfig/cmdline side;
  - filesystem: `androidboot.fstab_suffix=cf.<userdata_format>.<filename_encryption_mode>`
    (e.g. `cf.ext4` — **Inferred** from the format string), plus
    `androidboot.wifi_mac_prefix`;
  - timeout: `androidboot.hw_timeout_multiplier=3` on native arch (50 on
    non-native);
  - for a headless device image without audio/camera hosts: cuttlefish sets
    `androidboot.audio.tinyalsa.ignore_output=true`,
    `androidboot.audio.tinyalsa.simulate_input=true`,
    `androidboot.enable_confirmationui=0`, and vsock port keys only when the
    host daemon exists.
  Not all of these are required to reach `init`; the first boot should start
  with the minimal set (`androidboot.serialconsole=1`,
  `androidboot.hypervisor.*`, `androidboot.serialno`, `androidboot.fstab_suffix`)
  and add keys as the vendor init scripts complain — **Inferred**.
- **Initramfs.** Cuttlefish boots with a `vendor_boot` ramdisk and (for SDV)
  a boot ramdisk; phone x86_64 uses the GKI `boot.img` (kernel + generic
  ramdisk with first-stage init) plus `vendor_boot.img` (vendor ramdisk with
  fstab/init scripts) — **verified** that both images exist in the cuttlefish
  artifacts (`boot.img`, `vendor_boot.img`, `super.img`, AVB vbmeta). AEMU's
  loader currently supports a single `initrd`, so Wave 3 either (a) needs
  concatenated/merged ramdisks or (b) uses an uncompressed AOSP ramdisk image
  built for the test — **Open**, main loader work item.

## 4. ADB transport options

From `packages/modules/adb` `daemon/main.cpp` (android14-6.1, **verified**):
ADB reads `service.adb.listen_addrs`, else `persist.adb.tcp.port` /
`service.adb.tcp.port`, and listens on `tcp:<port>` and `vsock:<port>`.
Cuttlefish sets `persist.adb.tcp.port=5555` in `device.mk` and its host
`adb_tunnel` forwards to client vsock port 5555.

- **TCP 5555 over virtio-net (lightest).** Guest: needs `VIRTIO_NET` (module
  exists, **verified**) + a virtio-net device model in AEMU (Wave 2 doesn't
  have one yet — **Open**, plan lists it under "attach gpu/input/net"). Host:
  AEMU's existing ADB client path expects `adb` talking to TCP; the native
  backend can expose the guest port via a user-space slirp-style NAT (AEMU
  would need a minimal one) or by writing `persist.adb.tcp.port=5555` and
  using a host-side forwarder. `ro.adb.secure` controls auth (**verified**);
  `ro.debuggable=1`/`ro.adb.secure=0` on a userdebug image avoids keys —
  **Inferred**.
- **vsock (later).** `VIRTIO_VSOCKETS=m` exists and `VHOST_VSOCK` is built in
  (**verified**), but AEMU has no virtio-vsock device model and KVM vhost-vsock
  is a host-kernel device (not pure device emulation); implementing a
  user-space virtio-vsock device is feasible but more work than TCP — **Inferred**.
  Recommendation: TCP 5555 first, vsock later if isolation matters.

## 5. Graphics path

- AEMU's `aemu-virtio` Task A implements a **virtio-gpu 2D** device (resource
  create/attach/transfer/flush, scanout into `aemu-graphics`). Android's
  `minigbm` + `drm_hwcomposer` can drive the virtio-gpu DRM node for
  framebuffer output, but SurfaceFlinger needs a GLES driver to composite.
  Two CPU-only options (**verified** that cuttlefish uses these modes from
  `crosvm_manager.cpp`):
  - `gpu_mode=guest_lavapipe` (previously `guest_swiftshader`): guest
    `bootconfig` keys `androidboot.hardware.gralloc=minigbm`,
    `androidboot.hardware.hwcomposer=<hwc>`,
    `androidboot.hardware.hwcomposer.display_finder_mode=drm`,
    `androidboot.hardware.egl=angle`,
    `androidboot.hardware.vulkan=lvp`,
    `androidboot.opengles.version=196609` — **verified** from cuttlefish
    source. This is the CPU-only path AEMU wants: all rendering happens in
    the guest, the host only sees the 2D scanout buffer.
  - gfxstream (`virtio-gpu-asg`/`pipe`): host-side render server — out of
    scope for a software-only pure-Rust VMM; AEMU does not implement the
    gfxstream protocol (**Inferred**; not planned).
- Host-side requirement: the guest image must ship ANGLE + SwiftShader/lavapipe
  (AOSP `google_apis`/cuttlefish images do; plain GSI may not) — **Inferred**;
  check with `grep -r "swiftshader" system.img` once an image is available.
- AEMU's virtio-gpu 2D model currently supports one scanout resource at a
  time and no fences; minigbm's dumb-buffer path may issue `GET_CAPSET`/
  `GET_EDID`/`RESOURCE_UUID` — **Open**, likely small compatibility fixes in
  Wave 3.

## 6. Userspace image options

1. **AOSP cuttlefish prebuilts** (recommended target): `aosp_cf_x86_64_phone-userdebug`
   from ci.android.com — `boot.img`, `vendor_boot.img`, `super.img`
   (dynamic partitions inside), AVB `vbmeta` with test keys (**verified** from
   the artifact layout during research). `super.img` needs `lpunpack` (or
   `simg2img` if sparse) to get `system`/`vendor`/`product`; AEMU would either
   unpack it offline in a script or implement a virtio-blk device exposing
   `super.img` plus a bootconfig `androidboot.super_partition` style setup —
   **Inferred**, the exact cmdline/`fstab` handling is **Open**. AVB on x86_64
   test keys means the image expects `androidboot.verifiedbootstate=orange` or
   verity disabled; the AOSP `userdebug` build with `androidboot.vbmeta.*`
   keys omitted usually boots with verification skipped — **Inferred/Open**.
2. **Local Android SDK image** (`~/android-sdk/system-images/android-34/google_apis/x86_64/`):
   `system.img`, `vendor.img`, `userdata.img` and a `kernel-ranchu` that is
   Linux 6.1.23-android14-4 (**verified**). It is the goldfish/ranchu device
   model (PCI virtio + goldfish devices), **not** the GKI + virtio-mmio device
   model, so it is not the target for `native`; useful only as a reference for
   userspace layout — **verified/Inferred**.
3. **Custom minimal image**: build a tiny initramfs with a static `adb`
   or test binary to bring up the first `native` Android boot before the full
   framework; this de-risks the loader/ACPI/gpu work independently of AOSP
   build availability — **Inferred**, recommended first milestone.

## 7. Wave 2/3 task list and risk sizes

| # | Task | Wave | Risk | Notes |
| --- | --- | --- | --- | --- |
| 1 | `aemu-fw` ACPI tables (RSDP/XSDT/FADT/MADT/DSDT with 8 `LNRO0005`) and hand-off in the loader/boot params | 2 | M | Task D done: `docs/evidence/phase2-acpi.md`; MADT advertises 1 CPU (BSP only), up to 16 DSDT nodes |
| 2 | Attach gpu (slot 2), input (slot 3), net (slot 4) to the MMIO bus; irqchip line injection (GSI vs ISA) | 2 | M | `bus.rs` already tolerant |
| 3 | vCPU exit dispatch for KVM_IRQ_LINE / in-kernel irqchip, AP bring-up (INIT/SIPI), 2–4 vCPU | 2 | L | multi-vCPU is the biggest VMM risk |
| 4 | Native snapshot: vCPU regs + RAM + device state into `aemu-storage` content-addressed snapshots, restore | 2 | M | reuse Phase 1 snapshot manifest format |
| 5 | `boot.img`/`vendor_boot.img` ramdisk loading (merged initrd or two-stage) | 3 | M | loader currently single initrd |
| 6 | virtio-net device model + minimal user-space NAT or tap-backed socket; hard-code `persist.adb.tcp.port=5555` via bootconfig | 3 | M | needed for ADB TCP 5555 |
| 7 | virtio-gpu 2D compatibility with minigbm/drm_hwcomposer (capsets/EDID/partial flush) | 3 | M | Task A exists; iterate against real guest |
| 8 | Boot config generation (`androidboot.*` minimal set + cuttlefish-derived keys) | 3 | S | see §3 |
| 9 | First Android userspace milestone: initramfs test binary first, then `aosp_cf_x86_64_phone-userdebug` | 3 | L | boot loop + serial log driven |
| 10 | ADB over TCP 5555 wired to existing `AgentControl`; promote `native` capabilities in `backend_capabilities` | 3 | M | only after a real ADB shell answers |
| 11 | Docs/benchmarks/evidence for native Android boot | 3 | S | `docs/evidence/` conventions |

Sizes: S = <1 day, M = 1–3 days, L = 3+ days / unknown until first boot.

**Recommended first experiment (cheap, de-risks everything):** boot the GKI
`bzImage` + `virtual-device` modules + a tiny initramfs on the current native
VMM with `console=ttyS0,115200` and the Task D ACPI tables, confirm Linux sees
8 `virtio-mmio` devices (`/sys/bus/virtio/devices`, `virtio_mmio.device`),
load the modules, and get `virtio_blk` to expose a disk. Then add minigbm +
drm_hwcomposer on the same initramfs before attempting full AOSP.
