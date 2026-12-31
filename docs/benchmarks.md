# Benchmarks

All numbers are measured on the build host (x86_64 Linux, release build,
CPU-only, no GPU) with `aemu bench --json` unless noted. Re-run with:

```bash
cargo build --release -p aemu-cli --bin aemu
./target/release/aemu bench --json
```

## Local CPU benchmarks (synthetic)

| Benchmark | Value | Notes |
|---|---:|---|
| `framebuffer.fill` | 1588.3 fills/s | 1080×2400 RGBA8888 (~8.3 MB per fill) |
| `png.encode` | 2.45 ms | 1080×2400, 55 921 bytes |
| `png.decode` | 14.51 ms | 1080×2400 |
| `jpeg.encode` | 32.81 ms | 1080×2400, quality 80, 41 429 bytes |
| `input.plan_swipe` | 1 494 998 plans/s | 20 samples per plan |
| `input.tap_argv` | 9 542 923 calls/s | argv construction only, no process spawn |

These are pure-CPU microbenchmarks of `aemu-graphics` and `aemu-input`; they
say nothing about a device's rendering speed.

## Software rasterizer (`aemu-graphics`)

Measured on the same host (16 hardware threads, release build, CPU only) with
`cargo run --release -p aemu-graphics --example bench` — 1280×720, 300 frames,
5 triangles / 251,266 pixels per frame:

| Configuration | Total | FPS | Throughput |
|---|---:|---:|---:|
| Sequential, perspective | 5.42 s | 55.4 | 13.9 Mpx/s |
| Sequential, affine | 4.97 s | 60.4 | 15.2 Mpx/s |
| Rayon parallel (16 threads), perspective | 8.01 s | 37.5 | 9.4 Mpx/s |
| Rayon parallel (16 threads), affine | 5.71 s | 52.5 | 13.2 Mpx/s |

PNG encode of a 1280×720 frame: 4.0–8.7 ms (295–303 KB); JPEG: 8.0–11.1 ms
(~66 KB). For this light scene the parallel path is slower than sequential because
per-draw scheduling dominates at five triangles per frame; parallelization pays off for
single primitives above `PARALLEL_PIXEL_THRESHOLD` (16,384 pixels). A 640×360 × 120
frame run measured 84–94 FPS parallel vs 216–247 FPS sequential.

## Native KVM boot

| Measurement | Result |
|---|---|
| Kernel | Alpine Linux 6.6.134 `virt` bzImage (x86_64, `XLF_KERNEL_64`) |
| Initramfs | Alpine `initramfs-virt` + busybox init printing `AEMU_BOOT_OK` |
| RAM / vCPUs | 512 MiB / 1 |
| Wall time to `AEMU_BOOT_OK` | ~4.2 s through `AemuRuntime` (`tests/native_smoke.rs`), ~3.7 s measured for the raw VMM example |

The guest prints the marker, syncs, and powers off; `stop_instance` then joins
the vCPU thread idempotently.

## Android AVD flow (real Android 14, software GPU)

Host: same x86_64 cloud VM, `/dev/kvm` available, 16 host CPUs. AVD:
`system-images;android-34;google_apis;x86_64`, Pixel 6 profile, 1080×2400,
2048 MB RAM, 4 vCPUs, `-gpu swiftshader_indirect -no-window -no-audio
-no-boot-anim`. No host GPU is used. Evidence: `docs/evidence/android-mcp-demo/`.

| Measurement | Result | Notes |
|---|---:|---|
| Cold boot to `sys.boot_completed=1` | 67.19 s / 63.28 s / 56.75 s | Three cold AVD boots via `scripts/android-smoke.sh` / `aemu up` |
| Warm snapshot restore to booted | **5.05 s**, **5.25 s** | Fresh MCP process, `snapshot_restore` of a saved running AVD; under the 12 s target |
| Stop (graceful) | 2.03 s | `stop_instance` via emulator console / process wait |
| APK install (12.7 KB APK, streamed) | 1.36 s (second run), 4.44 s (first) | `install_apk` with base64 bytes |
| Launch to resumed activity | ~3.2 s wait for first button node | `launch_app(wait=true)` returned resumed; then `wait_for(ui_node_exists)` |
| Tap RPC latency | 206.8 ms | MCP `tools/call tap`, including ADB input dispatch |
| Tap to updated UI node | 2.48 s | `wait_for(ui_node_exists text="taps=1")` including 250 ms polling and Android UI frame |
| Type text into EditText | text visible on next hierarchy | `tap` EditText then `type_text("hello agent")`; verified in `ui_restored.json` |
| MCP `ui_hierarchy` | 13 nodes, 12 KB JSON | Compressed dump of the demo app; screenshot downscaled 1080×2400 → 324×720, ~15–35 KB PNG |

The demo app is `examples/AemuHello.apk` (source in `examples/aemu-hello/`): a
label, an `EditText`, a button incrementing `taps`, and a counter label. The
full run is reproducible with `scripts/mcp_demo.py` (see README).

## Unit/integration test timings

- `cargo test --workspace`: **260 passed, 0 failed, 0 ignored** (21 test
  binaries / doc-test groups). Highlights: aemu-android 34, aemu-compat 23,
  aemu-graphics 70, aemu-input 44, aemu-mcp 16, aemu-storage 8, aemu-virtio 26,
  aemu-vmm 15, aemu-cli 8, aemu-runtime 16 including the real KVM smoke test at
  4.35 s. `cargo fmt --all -- --check` and
  `cargo clippy --workspace --all-targets -- -D warnings` are clean.
- `scripts/native-smoke.sh`: Alpine 6.6 virt kernel reaches `/init` at 3.67 s
  kernel time; wall time to the CLI's `AEMU_BOOT_OK` capture is ~3.7–4.3 s.
- `scripts/android-smoke.sh`: 67.19 s cold boot, ~5.8 s graceful stop.
- `scripts/mcp_demo.py`: ~45 s end-to-end on an already-booted AVD (install,
  launch, UI/tap/type, snapshot save, stop, restore, verify).
