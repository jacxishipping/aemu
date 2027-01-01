# Phase 1 status and limitations

_Last updated: 2026-12-31._

## What works and is verified

| Area | Evidence |
|---|---|
| Workspace build & tests | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` pass: **260 tests passed, 0 failed, 0 ignored** (including the real KVM smoke test at 4.35 s) |
| Real Android 14 boot | `scripts/android-smoke.sh --name aemu-real --avd-home /tmp/aemu-avd-home` created an AVD from `system-images;android-34;google_apis;x86_64` and booted headless with `-gpu swiftshader_indirect -no-window -no-audio` in **67.19 s** cold; two further cold boots measured 56.75 s and 63.28 s; `sys.boot_completed=1` before stop, and a fresh CLI process then stopped and deleted it (persistent registry) |
| Real Android through MCP | `scripts/mcp_demo.py --name aemu-demo --apk examples/AemuHello.apk --snapshot-name demo-ready-2` passed end-to-end over `aemu mcp-stdio`: 40 tools listed, APK installed from base64 (1.36 s), launched, UI tree read, button tapped, text typed, screenshots captured, shell/logs/failures read, snapshot saved, instance stopped, new MCP process restored the snapshot in **5.05 s** and confirmed `taps=1` and `hello agent` survived. Evidence: `docs/evidence/android-mcp-demo/` (`evidence.json`, three PNGs, `ui_restored.json`) |
| Warm snapshot restore | **5.05 s** to `Running` and booted (fresh MCP process); a second restore measured **5.25 s**. Both are under the 12 s warm-restore target |
| UI interaction latency | Tap RPC round trip **206.8 ms**; tap-to-`taps=1` observed in UI hierarchy after **2.48 s** including 250 ms polling and Android UI dispatch; install **1.36 s** (second run; first 4.44 s) |
| Native KVM boot | `scripts/native-smoke.sh` boots Alpine Linux 6.6 `virt` bzImage + smoke initramfs under KVM (512 MiB, 1 vCPU, no GPU) and prints `AEMU_BOOT_OK` on ttyS0; guest reaches `/init` at ~3.67 s kernel time, runtime wall time ~4.3 s. Log: `docs/evidence/native-smoke.log` |
| Native runtime lifecycle | start → running → `wait_for(BootCompleted)` / `LogContains` → stop → delete; `unsupported` for ADB-only tools; native snapshots are metadata-only and not restorable |
| Persistence across CLI processes | `instance.json` is written atomically per instance; a fresh runtime reloads records, adopts live running AVDs, downgrades dead PIDs to `Stopped`, and returns persisted snapshots. Covered by `instance_state_persists_across_runtime_restarts`, `dead_running_android_record_downgrades_to_stopped_on_load`, and the real MCP demo's two-process snapshot restore |
| AVD backend unit tests | Fake `CommandRunner` + `ProcessSpawner`: `avdmanager` argv, `config.ini`/`.ini` with forced `swiftshader_indirect`, port allocation, detached headless `emulator` argv, boot polling, snapshot console commands, SIGTERM/SIGKILL stop, manifest persistence, delete cleanup |
| Console/input | `aemu-android` gesture translation against golden argv (`input tap/swipe/text/keyevent`, `sendevent`); `aemu-input` deterministic gesture planner tests; real demo typed into an `EditText` and tapped a button |
| Screenshot pipeline | Real PNG screenshots captured through ADB, decoded, scaled to 324×720 and returned as MCP image content (see evidence PNGs) |
| Dashboard / HTTP MCP | `aemu serve` dashboard + `/health`, `/api/state`, `/api/instances[/<id>[/metrics]]`, and `POST /mcp` on the same port; tested over real TCP |
| MCP protocol | 40 typed tools with JSON Schemas/annotations and `aemu://instances/{id}/screenshot`; JSON-RPC `initialize`/`ping`/`tools/*`/`resources/*`, notifications, batches, structured errors; stdio and Streamable HTTP (JSON responses); 16 fake-backed tests + CLI integration tests |
| Pure-Rust support crates | `aemu-graphics` software framebuffer/rasterizer/codecs (70 tests), `aemu-input` gesture planner (44 tests), `crates/aemu-storage` (blob store, atomic manifests, snapshots, leases, GC, sparse files; unit tests), `crates/aemu-virtio` (split virtqueue, MMIO transport, block and console; unit tests) |

## Known limitations (Phase 1)

- **Android userspace still comes from the Android SDK emulator.** The SDK is installed on this host under `~/android-sdk` (command-line tools, platform-tools, emulator, Android 14 Google APIs x86_64 image, build-tools 34.0.0). The `native` backend is pure Rust but boots Linux to a serial console only; it does not yet boot Android userspace, has no GPU/virtio-gpu scanout, ADB, input injection or screenshot. ADB-based MCP tools return `unsupported` for native instances.
- **Cold Android boot is ~57–67 s**, not the 8–12 s cold-boot aspiration. The under-12 s target is met by warm snapshot restore (**~5.05 s**), not by a first cold boot. Snapshot creation itself takes several seconds and writes the emulator's snapshot into the AVD directory; the JSON manifest `size_bytes` is metadata size only.
- **Android cold boot consumes the Android 14 system image** (~1.6 GB download, several GB disk). `scripts/setup-android-sdk.sh` reproduces the host setup.
- **`observe_failures` is noisy on a fresh Google APIs boot.** It reports real app crashes/ANRs/native crashes/system crashes plus generic `FailureKind::Error` exception lines from background Google/system services (14 such events on the demo boot; the demo app itself had no crash). Filter by `kind` for crash-only triage; the tool has no package filter yet.
- **`read_logs` with `package`** returns only lines whose tag/process text matches the package; quiet apps legitimately return zero entries.
- **Native snapshots are metadata-only** (manifest + serial tail) and cannot be restored.
- **`GpuMode::Host` is unsupported** in Phase 1; `Auto` maps to software. Software rendering is enforced on Android via `swiftshader_indirect`.
- **adb CLI dependence.** `aemu-android` wraps platform-tools `adb` rather than speaking the ADB wire protocol in Rust.
- **Multi-touch on Android** is best-effort and honestly returns `unsupported` when the device's input capabilities cannot express it; single-touch gestures are fully verified.
- **Single vCPU for native.** `cpus` above 1 is accepted in config but the native VMM runs one active vCPU.
- **Coarse auth in `aemu serve`.** It binds `127.0.0.1` by default. With `AEMU_MCP_TOKEN` set, `POST /mcp` requires `Authorization: Bearer <token>`; dashboard and `/api` have no auth. Use a TLS-terminating proxy/private network for remote exposure.
- **MCP HTTP is JSON-response only.** No SSE stream (`GET /mcp` → `405`), no sessions (`DELETE /mcp` is a no-op), and `Origin` validation is not enforced.
- **MCP `structuredContent` carries objects only.** Array-valued results (`list_instances`, `snapshot_list`, `list_packages`, `observe_failures`, `list_backends`) appear in the text content block; object results appear in both.
- **Pure-Rust Android remains the Phase 2 milestone.** Phase 1 proves the pure-Rust KVM VMM boots Linux, the software graphics/input/storage/virtio crates are usable building blocks, and the agent-facing MCP contract is stable across backends.

## Phase 3 status (native platform wiring)

- `aemu-virtio` has virtio-net (`net.rs`) and `aemu-net` implements a user-mode
  network (ARP, DHCP, ICMP, DNS stub, TCP forwards); `aemu-bootimg` parses
  boot/vendor_boot images, bootconfig and initrd merges.
- `aemu-vmm` wires virtio-gpu (slot 2), virtio-input (slot 3) and virtio-net
  (slot 4, `VmConfig.virtio_net: Option<NetConfig>`) onto the MMIO bus; native
  instance specs enable all three. A real KVM boot of Alpine Linux gets DHCP
  (`10.0.2.15`) over the native virtio-net device — see
  `docs/evidence/phase3-net.md`.
- TCP port forwards are covered by `aemu-net` unit tests but are not yet
  usable from a real Linux guest (its own address routes over loopback); native
  snapshot save/restore and the runtime/MCP native screenshot/input path are
  still in progress.

## Error codes

| Code | Meaning | HTTP |
|---|---|---|
| `invalid_input` | Bad spec/argument (name, image path, regex, port, NaN coordinate) | 400 |
| `not_found` | Unknown instance, snapshot, or missing kernel file | 404 |
| `conflict` | Already exists/running, device call on stopped instance, snapshot on stopped instance, port in use | 409 |
| `unavailable` | Missing `/dev/kvm`, missing SDK tools, bind/start failure, port range exhausted | 503 |
| `timeout` | Boot or command exceeded its budget | 504 |
| `unsupported` | Feature not valid for this backend/mode (host GPU, ADB tool on native, native snapshot restore) | 503 |
| `backend_error` | Backend command failed (avdmanager/adb/emulator exit code, malformed output) | 500 |
| `io_error` | Host filesystem error | 500 |
