# AEMU — Agent-First Android Emulator in Rust (Design)

**Date:** 2026-12-31
**Status:** Approved scope for Phase 1 (build now)
**Owners:** AEMU engineering agents

## 1. Intent and why

Agents need an Android target that behaves like a tool, not a desktop Android
Studio project: one call starts it, one call returns structured UI, input and
observation are deterministic, and every failure has a stable machine-readable
code. AEMU is a Rust workspace whose primary control plane is an MCP server and
whose default rendering path is CPU-only software rendering.

The full long-term target is a from-scratch Rust Android device model. Android's
userspace graphics stack and vendor HAL surface make a single-step replacement
of QEMU/Android Emulator unrealistic. Phase 1 therefore ships two backends behind
one contract:

1. **`native`** — a pure-Rust KVM microVM that directly boots an x86_64 Linux
   (and, later, Android GKI) kernel with a serial console, software framebuffer,
   virtio devices and snapshot primitives. This is the path that grows into the
   pure-Rust Android emulator.
2. **`android_avd`** — a Rust-owned lifecycle and agent layer that drives an
   Android SDK emulator instance with a mandatory software GPU
   (`swiftshader_indirect`) for a complete modern Android userspace today.

The MCP layer, agent control traits, software rasterizer, input engine, storage
and snapshot format do not know which backend is used. Moving a tool call from
the compatibility backend to the native backend is a backend swap, not an MCP
rewrite.

## 2. Goals

- G1. **No GPU required.** Software rendering is the default and is never
  downgraded to a host-GPU requirement. Headless operation works on CI/cloud VMs.
- G2. **MCP-native control plane.** One Rust process exposes stdio JSON-RPC 2.0
  (for local agents) and Streamable HTTP (for remote agents) with typed tools,
  progress/error semantics, and complete coverage of lifecycle, UI, input,
  observation, APK, shell, files, sensors and snapshots.
- G3. **Fast agent loop.** Warm snapshot restore, lazy initialization, parallel
  device bring-up and per-instance resource isolation. Targets: native boot
  under 12 s on KVM with 4 vCPU; warm Android AVD restore under 12 s on this
  host; tap-to-next-screenshot p95 under 150 ms.
- G4. **Real Android.** Install and run APKs, read the accessibility tree,
  inject touch/key/text, run shell, collect logcat/ANR/crash evidence, control
  location, battery, sensors, network and files.
- G5. **Many instances per host.** Port allocation, per-instance workspace,
  name-scoped snapshots, no shared mutable ADB state.
- G6. **Agent reliability.** Idempotent lifecycle where possible, structured
  errors (`code`, `message`, `retryable`), bounded outputs, timeouts, explicit
  wait primitives and deterministic input timing.

## 3. Non-goals for Phase 1

- Matching every real-device sensor curve or vendor HAL.
- Booting a full Android UI *inside* the pure-Rust native VMM. Phase 1 proves
  native KVM boot + software framebuffer + MCP lifecycle; Android userspace uses
  the compatibility backend until the Android HAL/graphics workstream lands.
- Host GPU passthrough, audio fidelity, camera image quality, telephony calls.
- A hosted multi-tenant SaaS control plane or authentication layer. Remote
  security is a deployment concern (TLS-terminating proxy / private network).

## 4. Constraints and anti-goals

- Default `GpuMode::Software`; `Auto` may probe, `Host` may fail. `Software`
  must never invoke a GPU.
- No shell string interpolation for untrusted values in host commands; use
  `Command` arguments. Guest shell commands are explicit user/agent input.
- MCP tool results are bounded (screenshot/log/UI payload caps) so an agent
  cannot accidentally blow its context window with a 50 MB logcat dump.
- Workspace must build on stable Rust on x86_64 Linux with no C++ toolchain
  requirement for Phase 1 crates. Linux/KVM is required only for `native` boot.
- Avoid unsafe unless it is required by KVM/virtio MMIO. Every `unsafe` block
  documents its invariant.

## 5. Architecture

```
       +---------------------------------------------------------------+
       | Remote agents (Streamable HTTP)   Local agents (stdio)        |
       +----------------------+-------------------------+--------------+
                              | MCP JSON-RPC 2.0         |
                     +--------v-------------------------v-------+
                     |              aemu-mcp                   |
                     | tool registry, schemas, progress, media  |
                     +---------------------+-------------------+
                                           | Arc<dyn AgentControl>
                     +---------------------v-------------------+
                     |            aemu-runtime                 |
                     | registry | lifecycle | condition waits  |
                     | capability routing | events | metrics   |
                     +----+-----------+-------------+-----------+
                          |           |             |
        +-----------------v--+  +-----v-------+  +--v--------------+
        | aemu-compat        |  | aemu-vmm    |  | aemu-android      |
        | AVD lifecycle,     |  | KVM x86_64  |  | ADB + emulator    |
        | software GPU,      |  | loader, CPU |  | console, parsers, |
        | snapshots          |  | serial, MMIO|  | input translators |
        +---------+----------+  +-----+-------+  +---------+---------+
                  |                   |                    |
                  +----------+--------+--------------------+
                             |         |
          +------------------v---+ +---v-----------------+
          | aemu-graphics        | | aemu-input          |
          | CPU rasterizer, FB,  | | gesture planning,   |
          | PNG/JPEG, damage     | | timing, multi-touch |
          +----------------------+ +---------------------+
          +----------------------+ +---------------------+
          | aemu-storage         | | aemu-virtio         |
          | CoW snapshots, blobs,| | queues, MMIO, blk,  |
          | manifests, GC        | | console, net plumbing|
          +----------------------+ +---------------------+
```

**Dependency rule:** `aemu-core` is the root. `aemu-mcp` depends only on
`aemu-core` (the runtime implements its trait). Backend crates never depend on
MCP. CLI/daemon composes runtime + MCP.

### 5.1 Control-plane contract

`aemu-core::AgentControl` is the sole contract between agents and emulator:

- discovery: `health`, `backend_capabilities`, `device_info`, `metrics`
- lifecycle: `list_instances`, `get_instance`, `create_instance`,
  `start_instance`, `stop_instance`, `delete_instance`
- snapshots: `snapshot_create/list/restore/delete`
- apps: `install_apk`, `uninstall_package`, `list_packages`, `launch_app`,
  `stop_app`
- observation: `ui_hierarchy`, `screenshot`, `read_logs`, `clear_logs`,
  `observe_failures`, `wait_for`
- input: `tap`, `swipe`, `long_press`, `drag`, `type_text`, `key_event`,
  `multi_touch`
- shell/files: `shell`, `push_file`, `pull_file`
- environment: `set_location`, `set_sensor`, `set_battery`, `set_network`,
  `reset_network`

All requests/responses are typed structs with `serde`. Errors are `AemuError`
mapped to stable codes (`not_found`, `invalid_input`, `conflict`, `unavailable`,
`timeout`, `unsupported`, `backend_error`, `io_error`).

### 5.2 Backend technology choices

**Native VMM.** Use Linux KVM through `kvm-ioctls` + `kvm-bindings`, guest
memory via `vm-memory`, x86_64 boot via `linux-loader`. Implement a minimal
x86_64 VM: identity-mapped guest memory, long-mode boot, 16550 serial, i8042
reset/poweroff, MMIO bus for virtio-mmio devices. CPU run loop is a dedicated
thread per vCPU with an eventfd exit. Guest memory is `Arc<GuestMemoryMmap>`.
Snapshot model writes a compact manifest (CPU registers, device state, memory
delta) plus content-addressed blobs. Early snapshots pause vCPUs and serialize
state; quick-boot resumes from a clean stopped state. Full KVM state coverage
expands with device support.

**Graphics.** `aemu-graphics` is a pure-Rust CPU framebuffer (RGBA8888), damage
rectangles, a tile-parallel triangle rasterizer with alpha blending, bilinear
texture sampling, depth buffer, scaling and PNG/JPEG encoding.
`GpuMode::Software` in `aemu-compat` forces SwiftShader (`swiftshader_indirect`)
in the Android emulator so no host GPU is touched. Phase 1 native VMM renders
the framebuffer to the software compositor; wiring virtio-gpu scanout is the next
native milestone.

**Input.** `aemu-input` is a deterministic gesture planner: converts tap, swipe,
drag, long-press and multi-touch into timestamped pointer samples, validates
coordinates, and yields backend-ready command timelines. `aemu-android` maps
those to `input`/sendevent commands; the native VMM maps them to virtio-input
events.

**Networking.** `aemu-compat` uses the emulator's user-mode SLIRP networking
(no host root, no bridge). `aemu-virtio` provides a queue/transport library and
virtio-net device state; a user-space TCP/IP stack integration is a later task.

**Storage.** `aemu-storage` implements a content-addressed blob store, JSON
manifests, per-instance workspace + leases, reflink-or-copy snapshot trees,
atomic manifest writes and garbage collection. It is used for native
snapshots/UID workspaces and complements the Android AVD's own snapshot
mechanism.

**MCP.** `aemu-mcp` exposes MCP tools built on the official Rust SDK (`rmcp`)
when its transport API is suitable; protocol conformance tests exercise
`initialize`, `tools/list`, `tools/call` and error mapping over stdio. Remote
transport is Streamable HTTP with stateless JSON responses (SSE optional),
mounted alongside a small dashboard. Tool names are snake_case verbs; schemas are
generated from typed params with defaults and descriptions.

### 5.3 Compatibility backend (`android_avd`) details

- Rust launches `emulator -avd <name> -no-window -no-audio -gpu
  swiftshader_indirect -no-boot-anim -no-snapshot-save?` according to spec.
- ADB port and console port are reserved from a runtime port allocator, passed
  as `-ports <console>,<adb>`.
- Boot wait polls `adb -s emulator-<port> shell getprop sys.boot_completed`.
- Snapshots use `adb emu avd snapshot save/load <name>` and the emulator's
  quickboot state; restored instances start with `-no-snapshot-save`.
- Software rendering is enforced: `GpuMode::Host` returns `Unsupported` in this
  Phase, `Auto` maps to software when no host GPU is detected, `Software` always
  uses SwiftShader.
- All device interaction goes through `aemu-android`, which shells out to the
  installed `adb`/`emulator` binaries with argument vectors (never `sh -c` on
  host). Tests use fake scripts and golden fixtures.

### 5.4 MCP tools (Phase 1 surface)

Lifecycle: `health`, `list_backends`, `list_instances`, `get_instance`,
`create_instance`, `start_instance`, `stop_instance`, `delete_instance`.
Snapshots: `snapshot_create`, `snapshot_list`, `snapshot_restore`,
`snapshot_delete`.
Device/apps: `device_info`, `install_apk`, `uninstall_package`,
`list_packages`, `launch_app`, `stop_app`.
Observation: `ui_hierarchy`, `screenshot`, `read_logs`, `clear_logs`,
`observe_failures`, `wait_for`, `metrics`.
Input: `tap`, `swipe`, `long_press`, `drag`, `type_text`, `key_event`,
`multi_touch`.
Shell/files: `shell`, `push_file`, `pull_file`.
Environment: `set_location`, `set_sensor`, `set_battery`, `set_network`,
`reset_network`.
Resource: `aemu://instances/{id}/screenshot` returns the latest PNG.

## 6. Phased implementation plan

| Phase | Deliverable | Exit criteria |
|---|---|---|
| 0 | Contract + scaffold | workspace builds; core types compile |
| 1a | MCP server + runtime + CLI | initialize/tools/list/tools/call over stdio; fake backend integration tests |
| 1b | Android/ADB + compat backend | real headless AVD boots with software GPU; install APK + UI dump + tap + screenshot via MCP |
| 1c | Pure-Rust native VMM | KVM microVM boots x86_64 Linux to userspace, serial output captured, lifecycle controlled through MCP |
| 1d | Software graphics/input/storage | rasterizer, gesture planner, CoW snapshot store with unit tests/benchmarks |
| 2 | Native Android device model | virtio-blk/net/input/gpu, GKI kernel + AOSP image boots headless in native VMM |
| 3 | Remote hardening | Streamable HTTP auth, TLS proxy guide, dashboard stream, multi-instance autoscaling, fuzz/protocol conformance |

**Phase 1 critical path (today):** core → MCP/runtime/compat → Android SDK
boot → native KVM boot → tests/benchmarks/docs.

## 7. Risks and trade-offs

- **Pure-Rust Android is not achieved in Phase 1.** The compatibility backend is
  explicitly labeled in capabilities and docs; no claim of native Android UI.
- **SDK download size/time.** First boot needs an Android 14 x86_64 system image
  (~1.5 GB). Warm snapshot restores are the fast path.
- **KVM availability.** Native backend reports `unavailable` without `/dev/kvm`
  rather than silently falling back to an interpreter. Software rendering still
  has no GPU dependency.
- **ADB CLI dependence in compat.** A pure-Rust ADB wire implementation is a
  follow-up; Phase 1 wraps the platform-tools binary.
- **MCP SDK churn.** Protocol conformance tests are written against JSON-RPC
  envelopes, not SDK internals, so the server can be swapped or vendored.

## 8. What is left to the builder

Exact file breakdown, signatures, tests and ordering are in
`docs/superpowers/plans/2026-12-31-aemu-phase1.md`. The design leaves device
model calibration, native virtio-gpu scanout protocol and Android GKI boot
command line to Phase 2.
