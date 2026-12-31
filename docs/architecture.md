# Architecture

## The one contract

Everything an agent can do to an emulator is a method on
`aemu_core::AgentControl` (an `async_trait` with `Send + Sync`). `aemu-mcp`
holds an `Arc<dyn AgentControl>`; it never imports a backend crate. The CLI and
dashboard depend on `aemu-runtime`, which implements `AgentControl` by routing
each instance to its backend. Swapping a tool call from the compatibility
backend to the native backend is a backend swap, not an MCP rewrite.

```
MCP clients (stdio, Streamable HTTP) / CLI / dashboard HTTP
        │ JSON-RPC 2.0 / JSON
        ▼
aemu-mcp  tool registry · typed input schemas · media results · error mapping
        │ Arc<dyn AgentControl>
        ▼
aemu-runtime  registry · lifecycle state machine · condition waits · metrics
        ├──────────────┬───────────────┐
        ▼              ▼               ▼
aemu-compat       aemu-vmm        aemu-android
AVD config,       KVM x86_64      adb runner, logcat/UI parsers,
ports, emulator   loader, boot,   emulator console client,
process, snapshots UART, vCPU     gestures, install/launch
        │              │               │
        └──────────────┴───────────────┘
                       ▼
              aemu-core types
   (aemu-graphics, aemu-input, aemu-storage, aemu-virtio, aemu-fw support the above)
```

Dependency rules:

- `aemu-core` is the root and depends on no other workspace crate.
- `aemu-mcp` depends only on `aemu-core`.
- `aemu-compat` depends on `aemu-android` and `aemu-core`; backend crates never
  depend on MCP or the runtime.
- `aemu-runtime` is the only crate that knows every backend.
- `aemu-cli` composes runtime, MCP and the dashboard HTTP server.

## Lifecycle and state

Each instance moves through `created → starting → running → stopping → stopped`
with `failed` on any error. `running` is only set after the backend confirms
boot:

- `android_avd`: `adb -s emulator-<console_port> shell getprop
  sys.boot_completed` returns `1` before `boot_timeout_ms` (runtime default
  180 s). The emulator itself is spawned detached (`stdin/stdout/stderr` to
  `/dev/null`) and recorded by PID.
- `native`: the VM is prepared and its vCPU loop starts on a thread; `running`
  is set after the serial console shows the guest boot marker
  (`AEMU_BOOT_OK`, printed by the smoke initramfs) or `login:`, up to
  `native_boot_wait_ms`. The vCPU thread keeps running until it exits (guest
  reset/poweroff) or `stop_instance` calls `VmControl::request_stop`.

Starting an already-running instance returns `conflict`; stopping a stopped one
is idempotent. Device/app calls on a non-running instance return `conflict`.

## Compatibility backend (`android_avd`)

1. `create_instance` validates the spec (name, system image package path,
   memory 256–65536 MiB, cpus 1–16, display ≤ 16384², density 72–1000 dpi,
   GPU mode) and invokes `avdmanager create avd -n <name> -k <image> -d
   <profile> --force`. It then rewrites `<avd-home>/<name>.avd/config.ini`
   forcing `hw.gpu.enabled=yes`, `hw.gpu.mode=swiftshader_indirect`,
   `hw.ramSize`, `hw.cpu.ncore`, display density/size, no audio/camera/SD,
   while preserving unrelated `avdmanager` keys.
2. `start_instance` reserves a free console/ADB port pair from the allocator
   (even/odd, 5554–5682; ports are probed by binding `127.0.0.1`), spawns
   `emulator -avd <name> -ports <c>,<a> -gpu swiftshader_indirect -no-audio
   -no-boot-anim -no-metrics -memory <MiB> -cores <n> [-no-window]` and polls
   boot completion over ADB. A cold boot adds `-no-snapshot-load
   -no-snapshot-save`; a named snapshot adds `-snapshot <name>
   -no-snapshot-save`.
3. `stop_instance` sends `adb -s emulator-<c> emu kill`, waits for the PID to
   exit, then falls back to `SIGTERM`/`SIGKILL`. Ports return to the pool.
4. Snapshots call `adb -s emulator-<c> emu avd snapshot save|load|delete
   [name]` and additionally write an atomic JSON manifest under
   `<data-dir>/instances/<id>/snapshots/<name>.json`. Restoring a stopped
   instance boots the emulator with `-snapshot <name>`; restoring a running one
   issues `load` over the console.
5. All device work goes through `aemu-android`: `AdbClient` runs
   `adb [-s serial] <args>` with timeouts and caps; the emulator console client
   speaks the emulator's ASCII console protocol (`auth`, `geo fix`, `power`,
   `sensor`, `network`).

`GpuMode::Host` is rejected with `unsupported`; `Software` and `Auto` both map
to `swiftshader_indirect`.

## Native backend (`native`)

- x86_64 KVM with one active vCPU, guest RAM `memory_mb` (default 512 MiB).
- `linux-loader` `BzImage::load` places the kernel at `0x100000` and honours the
  bzImage `pref_address`/`init_size`; the boot protocol zero page lives at
  `0x7000`, the command line at `0x20000`, and an optional initrd is placed
  below the kernel's `initrd_addr_max`.
- Long-mode entry: identity page tables at `0x9000` (512 × 2 MiB pages cover
  the first GiB), GDT/IDT, segments and control registers follow the
  Firecracker x86_64 Linux-boot recipe; the 64-bit entry point is
  `kernel_load + 0x200` when `XLF_KERNEL_64` is set.
- Devices: 16550 UART on COM1 (polled THRE for output, captured in a bounded
  `SerialOutput` buffer with a condition variable for waits), i8042 reset port
  and ACPI-style poweroff, plus the `aemu-virtio` MMIO bus and queue/device
  state used by the virtio workstream.
- Discovery: `aemu-fw` builds RSDP/XSDT/RSDT/FADT/MADT/DSDT tables (16-byte
  aligned in the reserved FSEG below 1 MiB) describing attached virtio-mmio
  slots as `LNRO0005` devices with their MMIO window and GSI, plus `_S5`
  poweroff. `NativeVm` copies them into guest RAM, passes the RSDP address in
  `boot_params.acpi_rsdp_addr` and stops appending `virtio_mmio.device=`
  command line hints; `VmConfig.acpi = false` keeps the legacy hint path.
- `native` instances expose only `start/stop/delete`, `wait_for`
  (`BootCompleted` and `LogContains` read the serial console), snapshots
  (metadata-only, not restorable) and metrics. ADB-based tools return
  `unsupported` with an explanatory message.

## Input, graphics and storage

- `aemu-input` plans deterministic timestamped pointer samples for tap, swipe,
  drag, long-press and multi-touch, validates coordinates against display
  bounds, and produces backend-ready timelines. `aemu-android` translates
  requests into `input tap/swipe/text/keyevent` and `sendevent` commands.
- `aemu-graphics` is a pure-Rust RGBA8888 framebuffer with damage rectangles, a
  tile-parallel triangle rasterizer (alpha blending, bilinear sampling, depth
  buffer), scaling, and PNG/JPEG encode plus PNG decode. The runtime decodes
  device screenshots with it and re-encodes to the requested format/size.
- `aemu-storage` provides content-addressed blobs, manifests, per-instance
  workspaces and snapshot trees for native snapshots; AVD snapshots use the
  emulator's own mechanism plus runtime manifests.
- `aemu-virtio` provides queue/transport and device state consumed by the VMM.
- `aemu-fw` provides the ACPI tables and the guest hand-off contract consumed
  by the VMM.

## Errors and limits

`AemuError` maps to `code` + `message` + `retryable`: `not_found`,
`invalid_input`, `conflict`, `unavailable`, `timeout`, `unsupported`,
`backend_error`, `io_error`. HTTP status mapping in `aemu serve`:
`not_found`→404, `invalid_input`→400, `conflict`→409, `unavailable`/
`unsupported`→503, `timeout`→504.

Limits enforced by the runtime: names and snapshot names are
`[A-Za-z0-9._-]{1,64}` and cannot start with `-` or `.`; snapshot names cannot
traverse paths; file pushes/pulls, logs and UI dumps carry explicit byte/line
limits; wait primitives take `timeout_ms` and `poll_ms` and return
`satisfied: false` on timeout instead of hanging.
