# AEMU MCP reference

AEMU exposes one MCP server (JSON-RPC 2.0, protocol revision `2025-06-18`;
also negotiates `2025-03-26` and `2024-11-05`) over two transports:

| Transport | Entry point | Notes |
|---|---|---|
| stdio | `aemu mcp-stdio` | newline-delimited JSON-RPC on stdin/stdout; one message per line |
| Streamable HTTP | `aemu serve --listen 127.0.0.1:8765` → `POST /mcp` | JSON responses (no SSE); notifications → `202 Accepted` with empty body; `GET /mcp` → `405`; `DELETE /mcp` → `200`; the same port serves the HTML dashboard (`GET /`) and JSON status API (`/health`, `/api/*`) |

Library entry points (crate `aemu-mcp`): `serve_stdio(Arc<dyn AgentControl>)`,
`serve_http(std::net::TcpListener, Arc<dyn AgentControl>)`,
`serve_listener(TcpListener, Arc<dyn AgentControl>)`,
`handle_mcp_body` / `handle_mcp_body_sync` (embed the MCP endpoint in your own
HTTP server), `McpServer` (protocol handler, transport-free), and
`tool_definitions()` (registry with JSON Schema and annotations).

## Wire behaviour

- `initialize` → `{protocolVersion, capabilities:{tools, resources}, serverInfo:{name:"aemu", version}, instructions}`
- `ping` → `{}`
- `tools/list` → 40 tools, each with `inputSchema` (JSON Schema, `type: "object"`,
  required fields listed) and `annotations` (`readOnlyHint`, `destructiveHint`,
  `idempotentHint`, `openWorldHint: false`).
- `tools/call` success: `content` contains a pretty-printed JSON text block
  (or an image block for screenshots), and `structuredContent` carries the
  machine-readable object (object results only — MCP requires
  `structuredContent` to be an object, so arrays are delivered in the text block).
- `tools/call` failure: `isError: true`, `structuredContent` is
  `{code, message, retryable}` and the text block is `"<code>: <message>"`.
  Protocol errors (unknown tool, bad params, bad JSON) are JSON-RPC errors
  (`-32700`, `-32600`, `-32601`, `-32602`) instead.
- Backend codes: `not_found`, `invalid_input`, `conflict`, `unavailable`,
  `timeout`, `unsupported`, `backend_error`, `io_error`, `serialization_error`.
  Tools validate arguments before calling the backend, so `invalid_input` is
  deterministic and names the offending field.
- `resources/list` lists `aemu://instances/{id}/screenshot` for every instance;
  `resources/templates/list` exposes the template `aemu://instances/{id}/screenshot`;
  `resources/read` returns `contents[0].blob` (base64 PNG) with `mimeType: image/png`.
  Unknown resources → JSON-RPC `-32002`.
- Notifications (messages without `id`) never receive a response. JSON-RPC
  batches are processed element-wise and answered with an array.

If `AEMU_MCP_TOKEN` is set, every `POST /mcp` must send
`Authorization: Bearer <token>` (constant-time compare); otherwise the endpoint
is open (it binds `127.0.0.1` by default).

## Tools (40)

Coordinates are physical pixels in the instance's current display (see
`device_info`). All `id` values reference an instance's unique name.

### Lifecycle
| Tool | Arguments | Notes |
|---|---|---|
| `health` | — | daemon health, versions, host capabilities, backend list |
| `list_backends` | — | per-backend capabilities (`software_gpu`, `snapshots`, `adb_shell`, …) |
| `list_instances` | — | array of instance statuses |
| `get_instance` | `id` | one status |
| `create_instance` | `name`; optional `backend` (`native`\|`android_avd`), `system_image`, `device_profile`, `memory_mb` (64…65536), `cpus` (1…64), `display{width,height,density_dpi,refresh_hz}`, `gpu` (`software`\|`auto`\|`host`), `headless`, `network{…}`, `quick_boot`, `data_dir`, `kernel`, `initrd`, `kernel_cmdline`, `disk_image`, `extra_args[]` | created, not started |
| `start_instance` | `id`; `quick_boot` (default `true`) | waits for boot; returns status, `quick_boot_used`, `boot_ms` |
| `stop_instance` | `id`; `force` | returns status, `forced` |
| `delete_instance` | `id` | stops first; removes snapshots |

### Snapshots
| Tool | Arguments |
|---|---|
| `snapshot_create` | `id`; optional `name` (auto-generated), `description` |
| `snapshot_list` | `id` |
| `snapshot_restore` | `id`, `name` |
| `snapshot_delete` | `id`, `name` |

### Device & apps
| Tool | Arguments |
|---|---|
| `device_info` | `id` |
| `install_apk` | `id`; exactly one of `apk_path` or `apk_base64` (≤128 MiB decoded); optional `replace` (true), `grant_permissions`, `allow_downgrade`, `timeout_ms` (1000…600000, default 120000) |
| `uninstall_package` | `id`, `package`; `keep_data` |
| `list_packages` | `id`; `third_party_only` (default `true`) |
| `launch_app` | `id`, `package`; optional `activity`, `wait` (default `true`) |
| `stop_app` | `id`, `package` |

### Observation
| Tool | Arguments |
|---|---|
| `ui_hierarchy` | `id`; `compressed` (default `false`) — returns nodes with `text`, `resource_id`, `content_desc`, `class`, `bounds{left,top,right,bottom}`, flags |
| `screenshot` | `id`; `format` (`png`\|`jpeg`, default `png`), `max_dim` (1…8192; bounds the longest edge) — image content block + metadata `{width,height,mime_type,captured_at_ms,bytes}` |
| `read_logs` | `id`; optional `package`, `min_level` (`verbose`…`fatal`, default `debug`), `tags[]`, `lines` (1…5000, default 200), `since` (RFC3339) |
| `clear_logs` | `id` |
| `observe_failures` | `id`; optional `since`, `clear` (default `false`) |
| `wait_for` | `id`, `condition`, optional `timeout_ms` (1…300000, default 30000), `poll_ms` (5…10000, default 250). A timeout returns `satisfied: false` — **not** an error |
| `metrics` | `id` |

`wait_for` condition shapes (`type` is required):
`boot_completed {}`, `activity_resumed {package?, activity?}`,
`ui_text_contains {text}`, `ui_text_matches {regex}`,
`ui_node_exists {text?, resource_id?, content_desc?, class?}`,
`package_installed {package}`, `log_contains {pattern, package?}`.

### Input
| Tool | Arguments |
|---|---|
| `tap` | `id`, `x`, `y`; optional `duration_ms` (0…60000) |
| `swipe` | `id`, `from_x`, `from_y`, `to_x`, `to_y`; optional `duration_ms` (1…60000, default 300), `waypoints[{x,y}]` (≤100) |
| `long_press` | `id`, `x`, `y`; optional `duration_ms` (100…60000, default 800) |
| `drag` | `id`, `from_x`, `from_y`, `to_x`, `to_y`; optional `hold_ms` (default 200), `duration_ms` (default 600), `release_hold_ms` (default 100) |
| `type_text` | `id`, `text` (non-empty, ≤100000 bytes); `submit` (default `false`) |
| `key_event` | `id`, `key` (e.g. `home`, `back`, `enter`, `app_switch`, `KEYCODE_VOLUME_UP`) |
| `multi_touch` | `id`, `strokes[{pointer_id, points[{x,y}], start_delay_ms, duration_ms}]` (1…10 strokes, ≤512 points each) |

Coordinates must be finite and non-negative. Boolean/status-only tools return
`{"ok": true}`.

### Shell & files
| Tool | Arguments |
|---|---|
| `shell` | `id`, `command`; optional `timeout_ms` (100…600000, default 30000) — returns `stdout`, `stderr`, `exit_code`, `duration_ms`, `truncated`; a non-zero exit is still a successful tool call |
| `push_file` | `id`, `remote_path`, `content_base64` (≤64 MiB decoded); optional `mode` (0…4095) — returns `path`, `size`, `mode`, `sha256` |
| `pull_file` | `id`, `remote_path`; `max_bytes` (1…16777216, default 1 MiB) — returns `path`, `size`, `truncated`, `sha256`, `encoding: "base64"`, `data_base64`, `bytes_returned` |

### Sensors & environment
| Tool | Arguments |
|---|---|
| `set_location` | `id`, `latitude` (-90…90), `longitude` (-180…180); optional `altitude_m`, `accuracy_m`, `speed_mps`, `bearing_deg` (0…360) |
| `set_sensor` | `id`, `sensor` (`accelerometer`\|`gyroscope`\|`magnetometer`\|`light`\|`proximity`\|`pressure`\|`humidity`\|`temperature`\|`step_counter`), `values[1..16]`; `enabled` (default `true`) |
| `set_battery` | `id`, `level` (0…100); optional `status` (`charging`\|`discharging`\|`full`\|`not_charging`), `temperature_c`, `health` |
| `set_network` | `id`; optional `profile` (`full`\|`gsm`\|`edge`\|`hspa`\|`lte`\|`none`), `latency_ms`, `throughput_kbps`, `packet_loss_pct` (0…100), `wifi_enabled`, `cellular_enabled` |
| `reset_network` | `id` |

## Resources

| URI | Content |
|---|---|
| `aemu://instances/{id}/screenshot` | latest PNG screenshot of instance `{id}` (base64 `blob`, `mimeType: image/png`) |

## Test coverage

`crates/aemu-mcp/tests/mcp_tests.rs` drives an in-memory fake `AgentControl`
through the protocol handler, the stdio transport, and a real TCP HTTP server
(16 tests): registry/schema checks, initialize negotiation, notifications,
batches, protocol errors, lifecycle + app flow, snapshot/quick-boot flow, stable
error codes, argument validation (nothing invalid reaches the backend),
screenshot/resource content, wait/logs/metrics, input defaults, shell/file
round trip, environment tools, dashboard escaping, and wire-level HTTP cases
(200/202/400/405/413/CORS). `crates/aemu-cli/src/http.rs` adds a same-port
integration test showing `POST /mcp` and the human dashboard share one runtime.
