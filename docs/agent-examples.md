# Agent examples

All examples are MCP `tools/call` requests. Parameter objects mirror the
`aemu_core` request structs; see [`mcp-reference.md`](mcp-reference.md) for
the exact tool list and schemas. Tool names are snake_case verbs, and every
result is JSON (screenshots are returned as MCP image content).

## 1. Boot Android, install an APK, drive the UI

```jsonc
// 1. create (validates spec, renders AVD config with swiftshader_indirect)
{"name": "pixel", "backend": "android_avd",
 "system_image": "system-images;android-34;google_apis;x86_64",
 "memory_mb": 2048, "cpus": 4}

// 2. start (polls sys.boot_completed; returns boot_ms, console_port, adb_port)
{"id": "pixel", "quick_boot": true}

// 3. install
{"id": "pixel", "apk": {"bytes": "<base64 apk>"}, "replace": true}

// 4. launch
{"id": "pixel", "package": "com.example.app", "wait": true}

// 5. wait for the UI instead of sleeping
{"id": "pixel", "condition": {"ui_text_contains": {"text": "Sign in"}}, "timeout_ms": 10000}

// 6. structured accessibility tree (bounded, compressed)
{"id": "pixel", "compressed": true}

// 7. tap the node you found (bounds center from the hierarchy above)
{"id": "pixel", "x": 540.0, "y": 1180.0}

// 8. screenshot (PNG or JPEG, optional max_dim to bound payload)
{"id": "pixel", "format": "jpeg", "max_dim": 720}
```

## 2. Fast loop with snapshots

Warm snapshots skip the Android boot (which is the slow part of an agent loop).

```jsonc
// after boot and initial setup:
{"id": "pixel", "name": "ready"}

// restore on a running instance (or start a stopped one from the snapshot):
{"id": "pixel", "name": "ready"}
```

A restored instance starts with `-snapshot ready -no-snapshot-save`, so the
saved state is never overwritten by a test run.

## 3. Observe failures and logs

```jsonc
// structured crash/ANR events (Java crash, native crash, ANR, error logs)
{"id": "pixel"}
{"id": "pixel", "since": "2026-12-31 10:00:00.000"}   // only newer events
{"id": "pixel", "clear": true}                         // clear logcat afterwards

// filtered logcat (level, tag, package, regex, lines cap)
{"id": "pixel", "min_level": "info", "package": "com.example.app", "lines": 200}
```

`wait_for` with `{"log_contains": {"pattern": "IllegalStateException",
"package": "com.example.app"}}` matches the pattern on a line that names the
package or up to six lines above it (Java crash headers name the package a few
lines before the exception message).

## 4. Repeatable input

```jsonc
{"id": "pixel", "from_x": 900.0, "from_y": 1200.0, "to_x": 180.0, "to_y": 1200.0, "duration_ms": 300}   // swipe
{"id": "pixel", "x": 540.0, "y": 1200.0, "duration_ms": 800}                                             // long press
{"id": "pixel", "key": "back"}                                                                           // key_event
{"id": "pixel", "text": "hello world", "submit": true}                                                   // type_text
```

Strings containing shell metacharacters are shell-quoted by the command
builder (`input text '...'`), and host commands never go through a shell.

## 5. Shell, files, sensors

```jsonc
{"id": "pixel", "command": "pm list packages -3", "timeout_ms": 20000}
{"id": "pixel", "remote_path": "/sdcard/aemu.txt", "content": "hello"}     // push_file
{"id": "pixel", "remote_path": "/sdcard/aemu.txt", "max_bytes": 65536}     // pull_file

{"id": "pixel", "latitude": 37.422, "longitude": -122.084, "altitude": 0.0}  // set_location
{"id": "pixel", "sensor": {"kind": "accelerometer", "values": [0.0, 0.0, 9.81]}}
{"id": "pixel", "sensor": {"kind": "light", "values": [42.0]}}
{"id": "pixel", "level": 88, "temperature_c": 31.0}                            // set_battery
{"id": "pixel", "network": {"latency_ms": 150, "throughput_kbps": 256, "packet_loss": 0.01}}
```

## 6. Native KVM Linux boot (no Android userspace)

```jsonc
{"name": "linux-smoke", "backend": "native",
 "kernel": "/path/to/vmlinuz-virt", "initrd": "/path/to/initramfs-aemu-smoke.gz",
 "memory_mb": 512, "cpus": 1}
{"id": "linux-smoke", "quick_boot": false}          // serial tail is in the result
{"id": "linux-smoke", "condition": {"boot_completed": {}}, "timeout_ms": 15000}
{"id": "linux-smoke"}                                // stop
```

Native instances accept `start_instance`, `stop_instance`, `delete_instance`,
`wait_for(BootCompleted | LogContains)` and `metrics`. ADB-based tools return
`unsupported`.

## 7. Multi-instance hygiene

- Instance ids are names: `[A-Za-z0-9._-]{1,64}`, no leading `-` or `.`.
- Each `android_avd` instance gets its own console/ADB port pair and its own
  workspace under `<data-dir>/instances/<id>/`; snapshots are scoped to the
  instance.
- `delete_instance` stops the process, frees the ports and removes the AVD and
  workspace. Unknown ids return `not_found`; device calls on a stopped instance
  return `conflict`.
