# AEMU — an agent-first, CPU-only Android emulator control plane in Rust

AEMU gives coding agents a headless Android target they can drive like a tool:
one call starts an instance, one call returns the accessibility tree as
structured JSON, input is deterministic, and every failure carries a stable
machine-readable code. It speaks MCP (JSON-RPC 2.0) over stdio and Streamable
HTTP and never requires a GPU: software rendering is the default and the only
mode.

AEMU is a Rust workspace with two execution backends behind one contract:

| Backend | What it is today | Status |
|---|---|---|
| `android_avd` | Rust-owned lifecycle and agent layer over the Android SDK `emulator` with mandatory SwiftShader (`-gpu swiftshader_indirect`): full modern Android userspace, ADB shell, APK install, UI dump, input, logs, screenshots, snapshots, sensors | Requires Android SDK tools (`adb`, `emulator`, `avdmanager`) and a system image |
| `native` | Pure-Rust KVM x86_64 microVM: boots a Linux `bzImage` + initramfs through KVM to a 16550 serial console, CPU-only, snapshot metadata | Requires `/dev/kvm`; serial console only in Phase 1 (no Android userspace/GPU yet) |

## Quick start

```bash
cargo build --release -p aemu-cli --bin aemu

# What can this host do?
./target/release/aemu doctor

# Native KVM Linux smoke boot (downloads an Alpine virt kernel once)
scripts/native-smoke.sh

# One-time Android SDK setup (JDK 17, cmdline-tools, emulator, Android 14 image, build-tools)
scripts/setup-android-sdk.sh
export ANDROID_HOME="$HOME/android-sdk" ANDROID_SDK_ROOT="$HOME/android-sdk"
export PATH="$ANDROID_HOME/cmdline-tools/latest/bin:$ANDROID_HOME/platform-tools:$ANDROID_HOME/emulator:$PATH"

# Real Android AVD flow (cold boot, stop, delete)
scripts/android-smoke.sh --image 'system-images;android-34;google_apis;x86_64'

# Full MCP demo on a booted AVD: install APK, launch, UI, tap, type, snapshot,
# stop, restore in a fresh process, verify state (evidence in docs/evidence/)
AEMU_DATA_DIR=/tmp/aemu-data scripts/mcp_demo.py \
  --name aemu-demo --apk examples/AemuHello.apk

# Start an instance
aemu up pixel --backend android_avd --image 'system-images;android-34;google_apis;x86_64'

# List, stop, delete
aemu instances
aemu down pixel
aemu delete pixel

# MCP over stdio for a local agent
aemu mcp-stdio

# Dashboard + JSON API + MCP HTTP
aemu serve --listen 127.0.0.1:8765     # http://127.0.0.1:8765/
```

## CLI

```
aemu mcp-stdio                 MCP JSON-RPC server on stdin/stdout
aemu serve [--listen ADDR]     Dashboard + JSON status API + MCP HTTP
aemu doctor [--json]           Host capabilities, SDK and KVM availability
aemu instances [--json]        List instances
aemu up <name> [options]       Create (if needed) and start an instance
aemu down <name> [--force]     Stop a running instance
aemu delete <name>             Delete an instance (stops it first)
aemu bench [--json]            Local CPU/codec/gesture benchmarks
```

`up` options: `--backend android_avd|native`, `--image`, `--kernel`, `--initrd`,
`--memory`, `--cpus`, `--avd-home`, `--data-dir`, `--no-quick-boot`, `--wait-ms`.

## MCP server

`aemu-mcp` implements the Model Context Protocol (JSON-RPC 2.0, revision
`2025-06-18`; also negotiates `2025-03-26` and `2024-11-05`) with 40 tools and
the resource `aemu://instances/{id}/screenshot` (latest PNG).

- **stdio**: `aemu mcp-stdio` — newline-delimited JSON-RPC.
- **Streamable HTTP**: `aemu serve --listen 127.0.0.1:8765`, then `POST /mcp`
  (JSON responses; notifications → `202`). The same port serves the dashboard
  and JSON API. With `AEMU_MCP_TOKEN` set, `/mcp` requires
  `Authorization: Bearer <token>`.
- Tools cover lifecycle, snapshots, apps (`install_apk` from host path or
  base64), observation (`ui_hierarchy`, `screenshot`, `read_logs`,
  `observe_failures`, `wait_for`, `metrics`), input (`tap`, `swipe`,
  `long_press`, `drag`, `type_text`, `key_event`, `multi_touch`), `shell` +
  `push_file`/`pull_file`, and environment overrides (`set_location`,
  `set_sensor`, `set_battery`, `set_network`, `reset_network`).
- Successful object results return `structuredContent` plus a JSON text block;
  screenshots return an image block. Failures set `isError: true` with
  `{code, message, retryable}` and a `"<code>: <message>"` text block, so agents
  can branch on `not_found`, `invalid_input`, `conflict`, `timeout`, …

See [`docs/mcp-reference.md`](docs/mcp-reference.md) for every tool's arguments,
limits and wire-level behaviour, and [`docs/agent-examples.md`](docs/agent-examples.md)
for recipes.

Environment: `AEMU_DATA_DIR`, `ANDROID_SDK_ROOT`/`ANDROID_HOME`,
`ANDROID_AVD_HOME`, `AEMU_MCP_TOKEN` (bearer token for MCP HTTP when set).

## Archive layout

| Crate | Responsibility |
|---|---|
| `aemu-core` | `AgentControl` trait and all request/response wire types, error codes |
| `aemu-mcp` | MCP tool registry, schemas, stdio + Streamable HTTP transports |
| `aemu-android` | `adb` runner (argv vectors, timeouts, caps), logcat/UI parsers, emulator console client, input/gesture translation |
| `aemu-compat` | AVD configuration, port allocator, emulator process lifecycle, snapshots, software-GPU enforcement |
| `aemu-vmm` | Pure-Rust KVM x86_64 microVM: bzImage/initrd loader, long-mode boot, 16550 UART, i8042 reset, virtio-mmio bus, ACPI hand-off, vCPU thread |
| `aemu-fw` | ACPI discovery tables for x86_64: RSDP, XSDT/RSDT, FADT, MADT and DSDT with `LNRO0005` virtio-mmio nodes |
| `aemu-graphics` | Pure-Rust framebuffer, damage rectangles, software rasterizer, PNG/JPEG encode/decode, scaling |
| `aemu-input` | Deterministic gesture planning (tap/swipe/drag/long-press/multi-touch), key and text validation |
| `aemu-storage` | Content-addressed blob store, manifests, workspaces, leases, snapshot trees, GC |
| `aemu-virtio` | Virtio queue/transport, MMIO bus and device state |
| `aemu-runtime` | Composes backends behind `AgentControl`: instance registry, backend routing, condition waits, failure observation, metrics |
| `aemu-cli` | The `aemu` binary: subcommands, dashboard HTTP server, MCP adapters |

See [`docs/architecture.md`](docs/architecture.md) for the dependency rule and
data flow, [`docs/mcp-reference.md`](docs/mcp-reference.md) for every tool,
[`docs/agent-examples.md`](docs/agent-examples.md) for agent recipes,
[`docs/benchmarks.md`](docs/benchmarks.md) for measured numbers and
[`docs/status.md`](docs/status.md) for what works today and what does not.

## Try it from any MCP client

```json
{
  "mcpServers": {
    "aemu": {
      "command": "/absolute/path/to/aemu",
      "args": ["mcp-stdio"]
    }
  }
}
```

## Design principles

- **No GPU required.** `GpuMode::Software` is the default and maps to the
  emulator's `swiftshader_indirect`. `Host` GPU is rejected with `unsupported`
  in Phase 1; `Auto` currently maps to software too.
- **No host shell.** Every host command (`adb`, `emulator`, `avdmanager`) runs
  as an argv vector via `std::process::Command`, never through `/bin/sh -c`.
- **Bounded outputs.** Logs, UI trees, screenshots and files have explicit
  caps and `truncated` flags so an agent cannot blow its context window.
- **Stable errors.** `not_found`, `invalid_input`, `conflict`, `unavailable`,
  `timeout`, `unsupported`, `backend_error`, `io_error`, each with `retryable`.
- **Honest about the boundary.** Full Android userspace comes from the SDK
  emulator; the native KVM microVM is the growing pure-Rust path and currently
  boots a Linux kernel to a serial console only.
