//! MCP tool registry: typed definitions (name, description, JSON Schema,
//! annotations) and the dispatcher that maps a `tools/call` onto
//! [`AgentControl`].
//!
//! Every argument is validated here, before it reaches the backend, so agents
//! receive deterministic `invalid_input` errors with the offending field name.

use crate::schema as s;
use aemu_core::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;

/// Internal result alias (core exports its alias as `Result`, which clashes with
/// `std::result::Result` in this module).
type AemuResult<T> = std::result::Result<T, AemuError>;

/// Coarse hint class attached to each tool definition.
#[derive(Debug, Clone, Copy)]
pub struct Hints {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
}

const READ: Hints = Hints {
    read_only: true,
    destructive: false,
    idempotent: true,
};
const SET: Hints = Hints {
    read_only: false,
    destructive: false,
    idempotent: true,
};
const ACT: Hints = Hints {
    read_only: false,
    destructive: false,
    idempotent: false,
};
const DESTROY: Hints = Hints {
    read_only: false,
    destructive: true,
    idempotent: false,
};

/// One MCP tool definition.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: String,
    pub input_schema: Value,
    pub hints: Hints,
}

impl ToolDef {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "title": self.name,
                "readOnlyHint": self.hints.read_only,
                "destructiveHint": self.hints.destructive,
                "idempotentHint": self.hints.idempotent,
                "openWorldHint": false,
            }
        })
    }
}

fn t(
    name: &'static str,
    description: impl Into<String>,
    input_schema: Value,
    hints: Hints,
) -> ToolDef {
    ToolDef {
        name,
        description: description.into(),
        input_schema,
        hints,
    }
}

/// Result of a successful tool call, before it is wrapped in MCP content blocks.
#[derive(Debug, Clone)]
pub enum ToolOutput {
    /// Structured JSON result (also rendered as a text content block).
    Json(Value),
    /// Encoded image bytes plus metadata.
    Image {
        data: Vec<u8>,
        mime: &'static str,
        meta: Value,
    },
}

/// Canonical list of tools exposed over MCP. Kept in the same order as the
/// design document (§5.4).
pub fn tool_definitions() -> Vec<ToolDef> {
    let id_only = s::obj(json!({"id": s::instance_id()}), &["id"]);
    let id_name = s::obj(
        json!({"id": s::instance_id(), "name": s::string("Snapshot name")}),
        &["id", "name"],
    );
    let id_pkg = s::obj(
        json!({"id": s::instance_id(), "package": s::string("Android package name, e.g. com.example.app")}),
        &["id", "package"],
    );
    let xy = s::screen_xy();
    let nudge =
        "Coordinates are physical pixels in the instance's current display (see device_info).";

    vec![
        // ---- Lifecycle ----------------------------------------------------
        t(
            "health",
            "Report daemon health, versions, and host capabilities (KVM, ADB, SDK emulator, software rendering).",
            s::obj(json!({}), &[]),
            READ,
        ),
        t(
            "list_backends",
            "List execution backends with their capabilities (software GPU, snapshots, ADB shell, multi-instance).",
            s::obj(json!({}), &[]),
            READ,
        ),
        t(
            "list_instances",
            "List all emulator instances with state, boot status, ports and last error.",
            s::obj(json!({}), &[]),
            READ,
        ),
        t(
            "get_instance",
            "Get the current status of one instance.",
            id_only.clone(),
            READ,
        ),
        t(
            "create_instance",
            "Create a new instance (not yet started). `name` must be unique; display defaults to 1080x2400 @ 420 dpi; GPU defaults to software rendering.",
            s::obj(
                json!({
                    "name": s::string("Unique instance name"),
                    "backend": s::enumeration("Execution backend", &["native", "android_avd"], Some("native")),
                    "system_image": s::string("Android SDK system image package path or local image identifier"),
                    "device_profile": s::string("Device profile, e.g. pixel_6"),
                    "memory_mb": s::integer("Guest RAM in MiB", 64, 65536, Some(2048)),
                    "cpus": s::integer("vCPU count", 1, 64, Some(4)),
                    "display": {
                        "type": "object",
                        "description": "Virtual display geometry",
                        "properties": {
                            "width": s::integer("Width in pixels", 1, 8192, Some(1080)),
                            "height": s::integer("Height in pixels", 1, 8192, Some(2400)),
                            "density_dpi": s::integer("Density in dpi", 60, 1000, Some(420)),
                            "refresh_hz": s::integer("Refresh rate", 1, 240, Some(60)),
                        }
                    },
                    "gpu": s::enumeration("Rendering mode; software is always available", &["software", "auto", "host"], Some("software")),
                    "headless": s::boolean("Run without a host window", true),
                    "network": {
                        "type": "object",
                        "properties": {
                            "wifi_enabled": s::boolean("Enable simulated Wi-Fi", true),
                            "cellular_enabled": s::boolean("Enable simulated cellular", true),
                            "adb_port": s::integer("Optional host ADB port", 1024, 65535, None),
                            "console_port": s::integer("Optional host console port", 1024, 65535, None),
                        }
                    },
                    "quick_boot": s::boolean("Prefer the newest snapshot when starting", true),
                    "data_dir": s::string("Optional host directory for instance data"),
                    "kernel": s::string("Native backend: path to uncompressed x86_64 bzImage"),
                    "initrd": s::string("Native backend: path to initramfs"),
                    "kernel_cmdline": s::string("Native backend: extra kernel command line"),
                    "disk_image": s::string("Native backend: path to raw disk image"),
                    "extra_args": s::string_array("Backend-specific extra arguments (never interpreted as shell)"),
                }),
                &["name"],
            ),
            SET,
        ),
        t(
            "start_instance",
            "Start an instance and wait until it is usable (Android boot completed). With quick_boot, restores the newest snapshot when available.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "quick_boot": s::boolean("Prefer the newest quick-boot snapshot", true),
                }),
                &["id"],
            ),
            ACT,
        ),
        t(
            "stop_instance",
            "Stop a running instance. `force=true` kills it immediately.",
            s::obj(
                json!({"id": s::instance_id(), "force": s::boolean("Force immediate stop", false)}),
                &["id"],
            ),
            DESTROY,
        ),
        t(
            "delete_instance",
            "Permanently delete an instance and its snapshots. Stops it first if running.",
            id_only.clone(),
            DESTROY,
        ),
        // ---- Snapshots ----------------------------------------------------
        t(
            "snapshot_create",
            "Save the instance's memory + disk state as a named snapshot for later restore/quick boot.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "name": s::nullable_string("Snapshot name; auto-generated when omitted"),
                    "description": s::nullable_string("Human-readable description"),
                }),
                &["id"],
            ),
            ACT,
        ),
        t(
            "snapshot_list",
            "List snapshots for an instance.",
            id_only.clone(),
            READ,
        ),
        t(
            "snapshot_restore",
            "Restore a snapshot and wait until the instance is usable again.",
            id_name.clone(),
            DESTROY,
        ),
        t(
            "snapshot_delete",
            "Delete a snapshot from an instance.",
            s::obj(
                json!({"id": s::instance_id(), "name": s::string("Snapshot name")}),
                &["id", "name"],
            ),
            DESTROY,
        ),
        // ---- Device / apps ------------------------------------------------
        t(
            "device_info",
            "Get device metadata: Android version, SDK level, ABI, display size, density and boot status.",
            id_only.clone(),
            READ,
        ),
        t(
            "install_apk",
            "Install an APK from a host path (`apk_path`) or from base64 bytes (`apk_base64`). Provide exactly one source. Returns package name and duration.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "apk_path": s::nullable_string("Path to the .apk on the AEMU host"),
                    "apk_base64": s::nullable_string("Base64-encoded .apk bytes (alternative to apk_path)"),
                    "replace": s::boolean("Replace an existing installation", true),
                    "grant_permissions": s::boolean("Grant runtime permissions after install", false),
                    "allow_downgrade": s::boolean("Allow installing an older version code", false),
                    "timeout_ms": s::integer("Install timeout", 1000, 600000, Some(120000)),
                }),
                &["id"],
            ),
            ACT,
        ),
        t(
            "uninstall_package",
            "Uninstall an app by package name.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "package": s::string("Package to uninstall"),
                    "keep_data": s::boolean("Keep app data and cache", false),
                }),
                &["id", "package"],
            ),
            DESTROY,
        ),
        t(
            "list_packages",
            "List installed packages with version and running process info.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "third_party_only": s::boolean("Exclude system packages", true),
                }),
                &["id"],
            ),
            READ,
        ),
        t(
            "launch_app",
            "Launch an app's main activity (or a specific activity) and optionally wait until it resumes in the foreground.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "package": s::string("Package to launch"),
                    "activity": s::nullable_string("Explicit component/activity, e.g. .MainActivity"),
                    "wait": s::boolean("Wait until the activity is resumed", true),
                }),
                &["id", "package"],
            ),
            ACT,
        ),
        t(
            "stop_app",
            "Force-stop a running app.",
            id_pkg.clone(),
            DESTROY,
        ),
        // ---- Observation --------------------------------------------------
        t(
            "ui_hierarchy",
            "Read the accessibility/UI hierarchy (text, resource-id, content-desc, bounds, flags) of the foreground screen. Prefer this over screenshots for locating elements.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "compressed": s::boolean("Drop redundant layout nodes", false),
                }),
                &["id"],
            ),
            READ,
        ),
        t(
            "screenshot",
            "Capture a screenshot. Returns an image content block plus metadata. Use `ui_hierarchy` when you need element bounds.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "format": s::enumeration("Image encoding", &["png", "jpeg"], Some("png")),
                    "max_dim": s::integer("Longest edge in pixels; omit for native resolution", 1, 8192, None),
                }),
                &["id"],
            ),
            READ,
        ),
        t(
            "read_logs",
            "Read logcat-style entries, filtered by package, minimum level, tags and timestamp.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "package": s::nullable_string("Only entries for this package/pid"),
                    "min_level": s::enumeration("Minimum severity", &["verbose", "debug", "info", "warn", "error", "fatal"], Some("debug")),
                    "tags": s::string_array("Only entries with these tags"),
                    "lines": s::integer("Maximum number of entries", 1, 5000, Some(200)),
                    "since": s::nullable_string("RFC3339 timestamp; only newer entries"),
                }),
                &["id"],
            ),
            READ,
        ),
        t(
            "clear_logs",
            "Clear the buffered log entries for an instance.",
            id_only.clone(),
            DESTROY,
        ),
        t(
            "observe_failures",
            "Report app crashes, native crashes, ANRs and system errors since a timestamp; optionally clear them after reporting.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "since": s::nullable_string("RFC3339 timestamp"),
                    "clear": s::boolean("Clear reported failures", false),
                }),
                &["id"],
            ),
            ACT,
        ),
        t(
            "wait_for",
            "Poll until a declarative condition holds (boot completed, activity resumed, UI text/node, package installed, log pattern) or the timeout elapses. A timeout returns satisfied=false, not an error.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "condition": {
                        "type": "object",
                        "description": "Condition; `type` selects the shape. activity_resumed: {package?, activity?}; ui_text_contains: {text}; ui_text_matches: {regex}; ui_node_exists: {text?, resource_id?, content_desc?, class?}; package_installed: {package}; log_contains: {pattern, package?}; boot_completed: {}.",
                        "properties": {
                            "type": s::enumeration("Condition type", &[
                                "boot_completed", "activity_resumed", "ui_text_contains", "ui_text_matches",
                                "ui_node_exists", "package_installed", "log_contains",
                            ], None),
                            "package": s::string("Package filter"),
                            "activity": s::string("Activity filter"),
                            "text": s::string("Substring to find in UI text"),
                            "regex": s::string("Regular expression to match UI text"),
                            "resource_id": s::string("Android resource id, e.g. com.example:id/login"),
                            "content_desc": s::string("Content description"),
                            "class": s::string("View class name"),
                            "pattern": s::string("Log pattern"),
                        },
                        "required": ["type"],
                    },
                    "timeout_ms": s::integer("Maximum wait", 1, 300000, Some(30000)),
                    "poll_ms": s::integer("Poll interval", 5, 10000, Some(250)),
                }),
                &["id", "condition"],
            ),
            READ,
        ),
        t(
            "metrics",
            "Get lightweight runtime metrics: uptime, boot time, RSS, CPU %, snapshot count and host resources.",
            id_only.clone(),
            READ,
        ),
        // ---- Input --------------------------------------------------------
        t(
            "tap",
            format!("Tap a screen coordinate. {nudge}"),
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "x": xy["x"].clone(),
                    "y": xy["y"].clone(),
                    "duration_ms": s::integer("Press duration; omit for the backend's standard tap", 0, 60000, None),
                }),
                &["id", "x", "y"],
            ),
            ACT,
        ),
        t(
            "swipe",
            format!(
                "Swipe/drag a finger from one point to another over a duration, with optional intermediate waypoints. {nudge}"
            ),
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "from_x": s::number("Start x", Some(0.0), None),
                    "from_y": s::number("Start y", Some(0.0), None),
                    "to_x": s::number("End x", Some(0.0), None),
                    "to_y": s::number("End y", Some(0.0), None),
                    "duration_ms": s::integer("Gesture duration", 1, 60000, Some(300)),
                    "waypoints": s::array("Intermediate points", s::obj(json!({"x": s::number("x", Some(0.0), None), "y": s::number("y", Some(0.0), None)}), &["x", "y"])),
                }),
                &["id", "from_x", "from_y", "to_x", "to_y"],
            ),
            ACT,
        ),
        t(
            "long_press",
            format!("Press and hold a screen coordinate. {nudge}"),
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "x": xy["x"].clone(),
                    "y": xy["y"].clone(),
                    "duration_ms": s::integer("Hold duration", 100, 60000, Some(800)),
                }),
                &["id", "x", "y"],
            ),
            ACT,
        ),
        t(
            "drag",
            format!(
                "Press, hold, move to a target, hold again, then release — for drag-and-drop handles. {nudge}"
            ),
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "from_x": s::number("Start x", Some(0.0), None),
                    "from_y": s::number("Start y", Some(0.0), None),
                    "to_x": s::number("End x", Some(0.0), None),
                    "to_y": s::number("End y", Some(0.0), None),
                    "hold_ms": s::integer("Hold before moving", 0, 10000, Some(200)),
                    "duration_ms": s::integer("Move duration", 1, 60000, Some(600)),
                    "release_hold_ms": s::integer("Hold at target before lifting", 0, 10000, Some(100)),
                }),
                &["id", "from_x", "from_y", "to_x", "to_y"],
            ),
            ACT,
        ),
        t(
            "type_text",
            "Type Unicode text into the focused field (uses the emulator IME/ADB keyboard). Set submit=true to press Enter/IME action afterwards.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "text": s::string("Text to type into the focused input"),
                    "submit": s::boolean("Press IME action/Enter after typing", false),
                }),
                &["id", "text"],
            ),
            ACT,
        ),
        t(
            "key_event",
            "Send a hardware key event, e.g. `home`, `back`, `enter`, `app_switch`, `KEYCODE_VOLUME_UP`, `KEYCODE_POWER`.",
            s::obj(
                json!({"id": s::instance_id(), "key": s::string("Android key name or keycode")}),
                &["id", "key"],
            ),
            ACT,
        ),
        t(
            "multi_touch",
            format!(
                "Inject simultaneous multi-finger strokes (pinch, zoom, rotate). Each stroke has a pointer_id and a path of points. {nudge}"
            ),
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "strokes": s::array(
                        "Pointer strokes",
                        s::obj(
                            json!({
                                "pointer_id": s::integer("Stable pointer id", 0, 31, Some(0)),
                                "points": s::array("Path points (at least one)", s::obj(json!({"x": s::number("x", Some(0.0), None), "y": s::number("y", Some(0.0), None)}), &["x", "y"])),
                                "start_delay_ms": s::integer("Delay before this pointer touches down", 0, 60000, Some(0)),
                                "duration_ms": s::integer("Stroke duration", 1, 60000, Some(300)),
                            }),
                            &["pointer_id", "points"],
                        ),
                    ),
                }),
                &["id", "strokes"],
            ),
            ACT,
        ),
        // ---- Shell & files ------------------------------------------------
        t(
            "shell",
            "Run a shell command inside the device via ADB (`adb shell`). Returns stdout, stderr, exit_code, duration and whether output was truncated.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "command": s::string("Shell command executed on the device"),
                    "timeout_ms": s::integer("Command timeout", 100, 600000, Some(30000)),
                }),
                &["id", "command"],
            ),
            ACT,
        ),
        t(
            "push_file",
            "Upload a file to the device. Content is passed as base64 (`content_base64`). Returns the remote path, size and sha256.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "remote_path": s::string("Absolute destination path on the device, e.g. /sdcard/Download/in.txt"),
                    "content_base64": s::string("Base64-encoded file bytes"),
                    "mode": s::integer("Optional POSIX permission bits, e.g. 420 for 0644", 0, 4095, None),
                }),
                &["id", "remote_path", "content_base64"],
            ),
            SET,
        ),
        t(
            "pull_file",
            "Download a file from the device. Returns metadata (size, sha256, truncated) and base64 data capped at `max_bytes`.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "remote_path": s::string("Absolute path on the device"),
                    "max_bytes": s::integer("Maximum bytes returned (default 1 MiB)", 1, 16777216, Some(1048576)),
                }),
                &["id", "remote_path"],
            ),
            READ,
        ),
        // ---- Sensors & environment ----------------------------------------
        t(
            "set_location",
            "Set the GPS location (WGS84).",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "latitude": s::number("Latitude in degrees", Some(-90.0), Some(90.0)),
                    "longitude": s::number("Longitude in degrees", Some(-180.0), Some(180.0)),
                    "altitude_m": s::number("Altitude in meters", None, None),
                    "accuracy_m": s::number("Horizontal accuracy in meters", Some(0.0), None),
                    "speed_mps": s::number("Speed in m/s", Some(0.0), None),
                    "bearing_deg": s::number("Bearing in degrees", Some(0.0), Some(360.0)),
                }),
                &["id", "latitude", "longitude"],
            ),
            SET,
        ),
        t(
            "set_sensor",
            "Override a sensor's readings (accelerometer, gyroscope, magnetometer, light, proximity, pressure, humidity, temperature, step_counter).",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "sensor": s::enumeration("Sensor kind", &["accelerometer", "gyroscope", "magnetometer", "light", "proximity", "pressure", "humidity", "temperature", "step_counter"], None),
                    "values": s::array("Values in canonical units (e.g. m/s^2 for accelerometer)", json!({"type": "number"})),
                    "enabled": s::boolean("Enable the override", true),
                }),
                &["id", "sensor", "values"],
            ),
            SET,
        ),
        t(
            "set_battery",
            "Set battery level, charging state and optional temperature/health.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "level": s::integer("Battery percentage", 0, 100, None),
                    "status": s::enumeration("Charging state", &["charging", "discharging", "full", "not_charging"], Some("charging")),
                    "temperature_c": s::number("Battery temperature in Celsius", None, None),
                    "health": s::nullable_string("Health label, e.g. good"),
                }),
                &["id", "level"],
            ),
            SET,
        ),
        t(
            "set_network",
            "Adjust simulated network conditions: profile, latency, throughput, packet loss, Wi-Fi / cellular toggles.",
            s::obj(
                json!({
                    "id": s::instance_id(),
                    "profile": s::enumeration("Network profile", &["full", "gsm", "edge", "hspa", "lte", "none"], None),
                    "latency_ms": s::integer("Added latency", 0, 60000, None),
                    "throughput_kbps": s::integer("Downstream speed in kbps", 0, 10000000, None),
                    "packet_loss_pct": s::integer("Packet loss percentage", 0, 100, None),
                    "wifi_enabled": s::boolean("Wi-Fi enabled", true),
                    "cellular_enabled": s::boolean("Cellular enabled", true),
                }),
                &["id"],
            ),
            SET,
        ),
        t(
            "reset_network",
            "Reset network conditions to the profile defaults.",
            id_only,
            SET,
        ),
    ]
}

/// Whether `name` is a tool this server exposes (used for JSON-RPC -32602).
pub fn is_known_tool(name: &str) -> bool {
    tool_definitions().iter().any(|d| d.name == name)
}

// ---------------------------------------------------------------------------
// Argument parsing helpers
// ---------------------------------------------------------------------------

fn de<T: DeserializeOwned>(tool: &str, args: Value) -> AemuResult<T> {
    serde_json::from_value(args)
        .map_err(|e| AemuError::InvalidInput(format!("{tool}: invalid arguments: {e}")))
}

fn check_id(tool: &str, id: String) -> AemuResult<InstanceId> {
    if id.trim().is_empty() {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `id` must not be empty"
        )));
    }
    Ok(InstanceId(id))
}

fn non_empty(tool: &str, field: &str, value: &str) -> AemuResult<()> {
    if value.trim().is_empty() {
        Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must not be empty"
        )))
    } else {
        Ok(())
    }
}

fn finite(tool: &str, field: &str, value: f32) -> AemuResult<f32> {
    if value.is_finite() {
        Ok(value)
    } else {
        Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must be a finite number"
        )))
    }
}

fn coord(tool: &str, field: &str, value: f32) -> AemuResult<f32> {
    let v = finite(tool, field, value)?;
    if v < 0.0 {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must be >= 0 (screen coordinates are non-negative pixels)"
        )));
    }
    Ok(v)
}

fn point(tool: &str, px: f32, py: f32) -> AemuResult<Point> {
    Ok(Point::new(coord(tool, "x", px)?, coord(tool, "y", py)?))
}

fn opt_finite64(tool: &str, field: &str, value: Option<f64>) -> AemuResult<Option<f64>> {
    match value {
        Some(v) if !v.is_finite() => Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must be a finite number"
        ))),
        other => Ok(other),
    }
}

fn opt_finite32(tool: &str, field: &str, value: Option<f32>) -> AemuResult<Option<f32>> {
    match value {
        Some(v) if !v.is_finite() => Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must be a finite number"
        ))),
        other => Ok(other),
    }
}

fn timeout(tool: &str, field: &str, value: u64, min: u64, max: u64) -> AemuResult<u64> {
    if value < min || value > max {
        Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must be between {min} and {max} (got {value})"
        )))
    } else {
        Ok(value)
    }
}

fn b64(tool: &str, field: &str, value: &str) -> AemuResult<Vec<u8>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `{field}` must not be empty"
        )));
    }
    // Tolerate missing base64 padding from hand-written agent calls.
    let mut padded = trimmed.to_string();
    if padded.len() % 4 != 0 {
        padded.push_str(&"=".repeat(4 - padded.len() % 4));
    }
    STANDARD
        .decode(&padded)
        .map_err(|e| AemuError::InvalidInput(format!("{tool}: `{field}` is not valid base64: {e}")))
}

fn to_json<T: Serialize>(tool: &str, value: &T) -> AemuResult<ToolOutput> {
    match serde_json::to_value(value) {
        Ok(v) => Ok(ToolOutput::Json(v)),
        Err(e) => Err(AemuError::InvalidInput(format!(
            "{tool}: failed to encode result: {e}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Parameter structs
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct IdArgs {
    id: String,
}

#[derive(serde::Deserialize)]
struct StartArgs {
    id: String,
    quick_boot: Option<bool>,
}

#[derive(serde::Deserialize)]
struct StopArgs {
    id: String,
    #[serde(default)]
    force: bool,
}

#[derive(serde::Deserialize)]
struct SnapshotCreateArgs {
    id: String,
    name: Option<String>,
    description: Option<String>,
}

#[derive(serde::Deserialize)]
struct SnapshotNameArgs {
    id: String,
    name: String,
}

#[derive(serde::Deserialize)]
struct InstallArgs {
    id: String,
    apk_path: Option<String>,
    apk_base64: Option<String>,
    replace: Option<bool>,
    grant_permissions: Option<bool>,
    allow_downgrade: Option<bool>,
    timeout_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
struct UninstallArgs {
    id: String,
    package: String,
    #[serde(default)]
    keep_data: bool,
}

#[derive(serde::Deserialize)]
struct ListPackagesArgs {
    id: String,
    #[serde(default)]
    third_party_only: bool,
}

#[derive(serde::Deserialize)]
struct LaunchAppArgs {
    id: String,
    package: String,
    activity: Option<String>,
    wait: Option<bool>,
}

#[derive(serde::Deserialize)]
struct PackageArgs {
    id: String,
    package: String,
}

#[derive(serde::Deserialize)]
struct UiHierarchyArgs {
    id: String,
    #[serde(default)]
    compressed: bool,
}

#[derive(serde::Deserialize)]
struct ScreenshotArgs {
    id: String,
    #[serde(default)]
    format: ImageFormat,
    max_dim: Option<u32>,
}

#[derive(serde::Deserialize)]
struct ReadLogsArgs {
    id: String,
    package: Option<String>,
    min_level: Option<LogLevel>,
    #[serde(default)]
    tags: Vec<String>,
    lines: Option<u32>,
    since: Option<String>,
}

#[derive(serde::Deserialize)]
struct ObserveFailuresArgs {
    id: String,
    since: Option<String>,
    #[serde(default)]
    clear: bool,
}

#[derive(serde::Deserialize)]
struct WaitForArgs {
    id: String,
    condition: WaitCondition,
    timeout_ms: Option<u64>,
    poll_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
struct TapArgs {
    id: String,
    x: f32,
    y: f32,
    duration_ms: Option<u32>,
}

#[derive(serde::Deserialize)]
struct SwipeArgs {
    id: String,
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
    duration_ms: Option<u32>,
    #[serde(default)]
    waypoints: Vec<Point>,
}

#[derive(serde::Deserialize)]
struct LongPressArgs {
    id: String,
    x: f32,
    y: f32,
    duration_ms: Option<u32>,
}

#[derive(serde::Deserialize)]
struct DragArgs {
    id: String,
    from_x: f32,
    from_y: f32,
    to_x: f32,
    to_y: f32,
    hold_ms: Option<u32>,
    duration_ms: Option<u32>,
    release_hold_ms: Option<u32>,
}

#[derive(serde::Deserialize)]
struct TypeTextArgs {
    id: String,
    text: String,
    #[serde(default)]
    submit: bool,
}

#[derive(serde::Deserialize)]
struct KeyArgs {
    id: String,
    key: String,
}

fn default_stroke_duration() -> u32 {
    300
}

#[derive(serde::Deserialize)]
struct StrokeArg {
    pointer_id: u32,
    points: Vec<Point>,
    #[serde(default)]
    start_delay_ms: u32,
    #[serde(default = "default_stroke_duration")]
    duration_ms: u32,
}

#[derive(serde::Deserialize)]
struct MultiTouchArgs {
    id: String,
    strokes: Vec<StrokeArg>,
}

#[derive(serde::Deserialize)]
struct ShellArgs {
    id: String,
    command: String,
    timeout_ms: Option<u64>,
}

#[derive(serde::Deserialize)]
struct PushFileArgs {
    id: String,
    remote_path: String,
    content_base64: String,
    mode: Option<u32>,
}

#[derive(serde::Deserialize)]
struct PullFileArgs {
    id: String,
    remote_path: String,
    max_bytes: Option<u64>,
}

#[derive(serde::Deserialize)]
struct SetLocationArgs {
    id: String,
    latitude: f64,
    longitude: f64,
    altitude_m: Option<f64>,
    accuracy_m: Option<f64>,
    speed_mps: Option<f64>,
    bearing_deg: Option<f64>,
}

#[derive(serde::Deserialize)]
struct SetSensorArgs {
    id: String,
    sensor: SensorKind,
    values: Vec<f32>,
    enabled: Option<bool>,
}

#[derive(serde::Deserialize)]
struct SetBatteryArgs {
    id: String,
    level: u8,
    status: Option<ChargingState>,
    temperature_c: Option<f32>,
    health: Option<String>,
}

#[derive(serde::Deserialize)]
struct SetNetworkArgs {
    id: String,
    profile: Option<NetworkProfile>,
    latency_ms: Option<u32>,
    throughput_kbps: Option<u32>,
    packet_loss_pct: Option<u8>,
    wifi_enabled: Option<bool>,
    cellular_enabled: Option<bool>,
}

const MAX_APK_BYTES: usize = 128 * 1024 * 1024;
const MAX_PUSH_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------

/// Validate and execute one MCP tool call against the control plane.
pub async fn call_tool(
    control: &Arc<dyn AgentControl>,
    name: &str,
    args: Value,
) -> AemuResult<ToolOutput> {
    // An absent `arguments` object is equivalent to `{}`.
    let args = if args.is_null() { json!({}) } else { args };
    if !args.is_object() {
        return Err(AemuError::InvalidInput(format!(
            "{name}: `arguments` must be a JSON object"
        )));
    }

    match name {
        // ---- Lifecycle ----------------------------------------------------
        "health" => to_json(name, &control.health().await?),
        "list_backends" => to_json(name, &control.backend_capabilities().await?),
        "list_instances" => to_json(name, &control.list_instances().await?),
        "get_instance" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.get_instance(&id).await?)
        }
        "create_instance" => {
            let spec: InstanceSpec = de(name, args)?;
            create_instance_checks(name, &spec)?;
            to_json(name, &control.create_instance(spec).await?)
        }
        "start_instance" => {
            let a: StartArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let quick = a.quick_boot.unwrap_or(true);
            to_json(name, &control.start_instance(&id, quick).await?)
        }
        "stop_instance" => {
            let a: StopArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.stop_instance(&id, a.force).await?)
        }
        "delete_instance" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            control.delete_instance(&id).await?;
            Ok(ok())
        }

        // ---- Snapshots ----------------------------------------------------
        "snapshot_create" => {
            let a: SnapshotCreateArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if let Some(n) = &a.name {
                non_empty(name, "name", n)?;
            }
            let req = SnapshotCreateRequest {
                name: a.name,
                description: a.description,
            };
            to_json(name, &control.snapshot_create(&id, req).await?)
        }
        "snapshot_list" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.snapshot_list(&id).await?)
        }
        "snapshot_restore" => {
            let a: SnapshotNameArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "name", &a.name)?;
            to_json(name, &control.snapshot_restore(&id, &a.name).await?)
        }
        "snapshot_delete" => {
            let a: SnapshotNameArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "name", &a.name)?;
            control.snapshot_delete(&id, &a.name).await?;
            Ok(ok())
        }

        // ---- Device / apps ------------------------------------------------
        "device_info" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.device_info(&id).await?)
        }
        "install_apk" => {
            let a: InstallArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let apk = match (a.apk_path, a.apk_base64) {
                (Some(p), None) => {
                    non_empty(name, "apk_path", &p)?;
                    ApkSource::HostPath(std::path::PathBuf::from(p))
                }
                (None, Some(b)) => {
                    let bytes = b64(name, "apk_base64", &b)?;
                    if bytes.is_empty() {
                        return Err(AemuError::InvalidInput(
                            "install_apk: `apk_base64` decoded to zero bytes".into(),
                        ));
                    }
                    if bytes.len() > MAX_APK_BYTES {
                        return Err(AemuError::InvalidInput(format!(
                            "install_apk: APK is {} bytes; the limit is {MAX_APK_BYTES} bytes",
                            bytes.len()
                        )));
                    }
                    ApkSource::Bytes(bytes)
                }
                (Some(_), Some(_)) => {
                    return Err(AemuError::InvalidInput(
                        "install_apk: provide exactly one of `apk_path` or `apk_base64`, not both"
                            .into(),
                    ));
                }
                (None, None) => {
                    return Err(AemuError::InvalidInput(
                        "install_apk: one of `apk_path` or `apk_base64` is required".into(),
                    ));
                }
            };
            let options = InstallOptions {
                replace: a.replace.unwrap_or(true),
                grant_permissions: a.grant_permissions.unwrap_or(false),
                allow_downgrade: a.allow_downgrade.unwrap_or(false),
                timeout_ms: timeout(
                    name,
                    "timeout_ms",
                    a.timeout_ms.unwrap_or(120_000),
                    1_000,
                    600_000,
                )?,
            };
            to_json(name, &control.install_apk(&id, apk, options).await?)
        }
        "uninstall_package" => {
            let a: UninstallArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "package", &a.package)?;
            control
                .uninstall_package(&id, &a.package, a.keep_data)
                .await?;
            Ok(ok())
        }
        "list_packages" => {
            let a: ListPackagesArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.list_packages(&id, a.third_party_only).await?)
        }
        "launch_app" => {
            let a: LaunchAppArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "package", &a.package)?;
            to_json(
                name,
                &control
                    .launch_app(
                        &id,
                        &a.package,
                        a.activity.as_deref(),
                        a.wait.unwrap_or(true),
                    )
                    .await?,
            )
        }
        "stop_app" => {
            let a: PackageArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "package", &a.package)?;
            control.stop_app(&id, &a.package).await?;
            Ok(ok())
        }

        // ---- Observation --------------------------------------------------
        "ui_hierarchy" => {
            let a: UiHierarchyArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.ui_hierarchy(&id, a.compressed).await?)
        }
        "screenshot" => {
            let a: ScreenshotArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if let Some(m) = a.max_dim {
                if m == 0 || m > 8192 {
                    return Err(AemuError::InvalidInput(
                        "screenshot: `max_dim` must be between 1 and 8192".into(),
                    ));
                }
            }
            let request = ScreenshotRequest {
                format: a.format,
                max_dim: a.max_dim,
            };
            let shot = control.screenshot(&id, request).await?;
            let mime = shot.format.mime_type();
            let meta = json!({
                "width": shot.width,
                "height": shot.height,
                "mime_type": mime,
                "captured_at_ms": shot.captured_at_ms,
                "bytes": shot.data.len(),
            });
            Ok(ToolOutput::Image {
                data: shot.data,
                mime,
                meta,
            })
        }
        "read_logs" => {
            let a: ReadLogsArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let lines = timeout(name, "lines", a.lines.unwrap_or(200) as u64, 1, 5000)? as u32;
            let q = LogQuery {
                package: a.package,
                min_level: a.min_level,
                tags: a.tags,
                lines,
                since: a.since,
            };
            to_json(name, &control.read_logs(&id, q).await?)
        }
        "clear_logs" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            control.clear_logs(&id).await?;
            Ok(ok())
        }
        "observe_failures" => {
            let a: ObserveFailuresArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(
                name,
                &control.observe_failures(&id, a.since, a.clear).await?,
            )
        }
        "wait_for" => {
            let a: WaitForArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let timeout_ms = timeout(
                name,
                "timeout_ms",
                a.timeout_ms.unwrap_or(30_000),
                1,
                300_000,
            )?;
            let poll_ms = timeout(name, "poll_ms", a.poll_ms.unwrap_or(250), 5, 10_000)?;
            let req = WaitRequest {
                condition: a.condition,
                timeout_ms,
                poll_ms,
            };
            to_json(name, &control.wait_for(&id, req).await?)
        }
        "metrics" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            to_json(name, &control.metrics(&id).await?)
        }

        // ---- Input --------------------------------------------------------
        "tap" => {
            let a: TapArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let x = coord(name, "x", a.x)?;
            let y = coord(name, "y", a.y)?;
            if let Some(d) = a.duration_ms {
                timeout(name, "duration_ms", d as u64, 0, 60_000)?;
            }
            control
                .tap(
                    &id,
                    TapRequest {
                        x,
                        y,
                        duration_ms: a.duration_ms,
                    },
                )
                .await?;
            Ok(ok())
        }
        "swipe" => {
            let a: SwipeArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let from = point(name, a.from_x, a.from_y)?;
            let to = point(name, a.to_x, a.to_y)?;
            let duration_ms = timeout(
                name,
                "duration_ms",
                a.duration_ms.unwrap_or(300) as u64,
                1,
                60_000,
            )? as u32;
            if a.waypoints.len() > 100 {
                return Err(AemuError::InvalidInput(
                    "swipe: at most 100 waypoints are allowed".into(),
                ));
            }
            for (i, w) in a.waypoints.iter().enumerate() {
                finite(name, &format!("waypoints[{i}].x"), w.x)?;
                finite(name, &format!("waypoints[{i}].y"), w.y)?;
            }
            control
                .swipe(
                    &id,
                    SwipeRequest {
                        from_x: from.x,
                        from_y: from.y,
                        to_x: to.x,
                        to_y: to.y,
                        duration_ms,
                        waypoints: a.waypoints,
                    },
                )
                .await?;
            Ok(ok())
        }
        "long_press" => {
            let a: LongPressArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let x = coord(name, "x", a.x)?;
            let y = coord(name, "y", a.y)?;
            let duration_ms = timeout(
                name,
                "duration_ms",
                a.duration_ms
                    .unwrap_or(LongPressRequest::DEFAULT_DURATION_MS) as u64,
                100,
                60_000,
            )? as u32;
            control
                .long_press(&id, LongPressRequest { x, y, duration_ms })
                .await?;
            Ok(ok())
        }
        "drag" => {
            let a: DragArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            let from = point(name, a.from_x, a.from_y)?;
            let to = point(name, a.to_x, a.to_y)?;
            let hold_ms =
                timeout(name, "hold_ms", a.hold_ms.unwrap_or(200) as u64, 0, 10_000)? as u32;
            let duration_ms = timeout(
                name,
                "duration_ms",
                a.duration_ms.unwrap_or(600) as u64,
                1,
                60_000,
            )? as u32;
            let release_hold_ms = timeout(
                name,
                "release_hold_ms",
                a.release_hold_ms.unwrap_or(100) as u64,
                0,
                10_000,
            )? as u32;
            control
                .drag(
                    &id,
                    DragRequest {
                        from_x: from.x,
                        from_y: from.y,
                        to_x: to.x,
                        to_y: to.y,
                        hold_ms,
                        duration_ms,
                        release_hold_ms,
                    },
                )
                .await?;
            Ok(ok())
        }
        "type_text" => {
            let a: TypeTextArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if a.text.is_empty() {
                return Err(AemuError::InvalidInput(
                    "type_text: `text` must not be empty".into(),
                ));
            }
            if a.text.len() > 100_000 {
                return Err(AemuError::InvalidInput(
                    "type_text: `text` exceeds 100000 bytes".into(),
                ));
            }
            control
                .type_text(
                    &id,
                    TypeTextRequest {
                        text: a.text,
                        submit: a.submit,
                    },
                )
                .await?;
            Ok(ok())
        }
        "key_event" => {
            let a: KeyArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "key", &a.key)?;
            control.key_event(&id, KeyRequest { key: a.key }).await?;
            Ok(ok())
        }
        "multi_touch" => {
            let a: MultiTouchArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if a.strokes.is_empty() {
                return Err(AemuError::InvalidInput(
                    "multi_touch: `strokes` must contain at least one pointer stroke".into(),
                ));
            }
            if a.strokes.len() > 10 {
                return Err(AemuError::InvalidInput(
                    "multi_touch: at most 10 pointer strokes are supported".into(),
                ));
            }
            let mut strokes = Vec::with_capacity(a.strokes.len());
            for (i, st) in a.strokes.into_iter().enumerate() {
                if st.points.is_empty() {
                    return Err(AemuError::InvalidInput(format!(
                        "multi_touch: strokes[{i}].points must contain at least one point"
                    )));
                }
                if st.points.len() > 512 {
                    return Err(AemuError::InvalidInput(format!(
                        "multi_touch: strokes[{i}].points exceeds 512 points"
                    )));
                }
                for (j, p) in st.points.iter().enumerate() {
                    finite(name, &format!("strokes[{i}].points[{j}].x"), p.x)?;
                    finite(name, &format!("strokes[{i}].points[{j}].y"), p.y)?;
                }
                timeout(
                    name,
                    &format!("strokes[{i}].start_delay_ms"),
                    st.start_delay_ms as u64,
                    0,
                    60_000,
                )?;
                timeout(
                    name,
                    &format!("strokes[{i}].duration_ms"),
                    st.duration_ms as u64,
                    1,
                    60_000,
                )?;
                strokes.push(TouchStroke {
                    pointer_id: st.pointer_id,
                    points: st.points,
                    start_delay_ms: st.start_delay_ms,
                    duration_ms: st.duration_ms,
                });
            }
            control
                .multi_touch(&id, MultiTouchRequest { strokes })
                .await?;
            Ok(ok())
        }

        // ---- Shell & files ------------------------------------------------
        "shell" => {
            let a: ShellArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "command", &a.command)?;
            let timeout_ms = timeout(
                name,
                "timeout_ms",
                a.timeout_ms.unwrap_or(30_000),
                100,
                600_000,
            )?;
            to_json(
                name,
                &control
                    .shell(
                        &id,
                        ShellRequest {
                            command: a.command,
                            timeout_ms,
                        },
                    )
                    .await?,
            )
        }
        "push_file" => {
            let a: PushFileArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "remote_path", &a.remote_path)?;
            let data = b64(name, "content_base64", &a.content_base64)?;
            if data.len() > MAX_PUSH_BYTES {
                return Err(AemuError::InvalidInput(format!(
                    "push_file: {} bytes exceeds the {MAX_PUSH_BYTES}-byte limit",
                    data.len()
                )));
            }
            if let Some(m) = a.mode {
                if m > 0o7777 {
                    return Err(AemuError::InvalidInput(
                        "push_file: `mode` must be POSIX permission bits (0..=4095)".into(),
                    ));
                }
            }
            to_json(
                name,
                &control
                    .push_file(
                        &id,
                        PushFileRequest {
                            remote_path: a.remote_path,
                            data,
                            mode: a.mode,
                        },
                    )
                    .await?,
            )
        }
        "pull_file" => {
            let a: PullFileArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            non_empty(name, "remote_path", &a.remote_path)?;
            let max_bytes = timeout(
                name,
                "max_bytes",
                a.max_bytes.unwrap_or(1_048_576),
                1,
                16 * 1024 * 1024,
            )?;
            let file = control
                .pull_file(
                    &id,
                    PullFileRequest {
                        remote_path: a.remote_path,
                        max_bytes,
                    },
                )
                .await?;
            let value = json!({
                "path": file.path,
                "size": file.size,
                "truncated": file.truncated,
                "sha256": file.sha256,
                "encoding": "base64",
                "data_base64": STANDARD.encode(&file.data),
                "bytes_returned": file.data.len(),
            });
            Ok(ToolOutput::Json(value))
        }

        // ---- Sensors & environment ----------------------------------------
        "set_location" => {
            let a: SetLocationArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if !a.latitude.is_finite() || !(-90.0..=90.0).contains(&a.latitude) {
                return Err(AemuError::InvalidInput(
                    "set_location: `latitude` must be between -90 and 90".into(),
                ));
            }
            if !a.longitude.is_finite() || !(-180.0..=180.0).contains(&a.longitude) {
                return Err(AemuError::InvalidInput(
                    "set_location: `longitude` must be between -180 and 180".into(),
                ));
            }
            let altitude_m = opt_finite64(name, "altitude_m", a.altitude_m)?;
            let accuracy_m = opt_finite64(name, "accuracy_m", a.accuracy_m)?;
            let speed_mps = opt_finite64(name, "speed_mps", a.speed_mps)?;
            let bearing_deg = opt_finite64(name, "bearing_deg", a.bearing_deg)?;
            if let Some(b) = bearing_deg {
                if !(0.0..=360.0).contains(&b) {
                    return Err(AemuError::InvalidInput(
                        "set_location: `bearing_deg` must be between 0 and 360".into(),
                    ));
                }
            }
            control
                .set_location(
                    &id,
                    Location {
                        latitude: a.latitude,
                        longitude: a.longitude,
                        altitude_m,
                        accuracy_m,
                        speed_mps,
                        bearing_deg,
                    },
                )
                .await?;
            Ok(ok())
        }
        "set_sensor" => {
            let a: SetSensorArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if a.values.is_empty() || a.values.len() > 16 {
                return Err(AemuError::InvalidInput(
                    "set_sensor: `values` must contain between 1 and 16 numbers".into(),
                ));
            }
            for (i, v) in a.values.iter().enumerate() {
                finite(name, &format!("values[{i}]"), *v)?;
            }
            control
                .set_sensor(
                    &id,
                    SensorOverride {
                        sensor: a.sensor,
                        values: a.values,
                        enabled: a.enabled.unwrap_or(true),
                    },
                )
                .await?;
            Ok(ok())
        }
        "set_battery" => {
            let a: SetBatteryArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if a.level > 100 {
                return Err(AemuError::InvalidInput(
                    "set_battery: `level` must be between 0 and 100".into(),
                ));
            }
            let temperature_c = opt_finite32(name, "temperature_c", a.temperature_c)?;
            control
                .set_battery(
                    &id,
                    BatteryState {
                        level: a.level,
                        status: a.status.unwrap_or_default(),
                        temperature_c,
                        health: a.health,
                    },
                )
                .await?;
            Ok(ok())
        }
        "set_network" => {
            let a: SetNetworkArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            if let Some(loss) = a.packet_loss_pct {
                if loss > 100 {
                    return Err(AemuError::InvalidInput(
                        "set_network: `packet_loss_pct` must be between 0 and 100".into(),
                    ));
                }
            }
            if let Some(l) = a.latency_ms {
                timeout(name, "latency_ms", l as u64, 0, 60_000)?;
            }
            if let Some(t) = a.throughput_kbps {
                timeout(name, "throughput_kbps", t as u64, 0, 10_000_000)?;
            }
            control
                .set_network(
                    &id,
                    NetworkConditions {
                        profile: a.profile,
                        latency_ms: a.latency_ms,
                        throughput_kbps: a.throughput_kbps,
                        packet_loss_pct: a.packet_loss_pct,
                        wifi_enabled: a.wifi_enabled,
                        cellular_enabled: a.cellular_enabled,
                    },
                )
                .await?;
            Ok(ok())
        }
        "reset_network" => {
            let a: IdArgs = de(name, args)?;
            let id = check_id(name, a.id)?;
            control.reset_network(&id).await?;
            Ok(ok())
        }

        other => Err(AemuError::InvalidInput(format!("unknown tool: {other}"))),
    }
}

fn ok() -> ToolOutput {
    ToolOutput::Json(json!({"ok": true}))
}

fn create_instance_checks(tool: &str, spec: &InstanceSpec) -> AemuResult<()> {
    non_empty(tool, "name", &spec.name)?;
    if spec.name.len() > 64 {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `name` must be at most 64 characters"
        )));
    }
    if !(64..=65_536).contains(&spec.memory_mb) {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `memory_mb` must be between 64 and 65536 (got {})",
            spec.memory_mb
        )));
    }
    if !(1..=64).contains(&spec.cpus) {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `cpus` must be between 1 and 64 (got {})",
            spec.cpus
        )));
    }
    let d = &spec.display;
    if d.width == 0 || d.height == 0 || d.width > 8192 || d.height > 8192 {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: display width/height must be between 1 and 8192"
        )));
    }
    if !(60..=1000).contains(&d.density_dpi) {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `density_dpi` must be between 60 and 1000 (got {})",
            d.density_dpi
        )));
    }
    if !(1..=240).contains(&d.refresh_hz) {
        return Err(AemuError::InvalidInput(format!(
            "{tool}: `refresh_hz` must be between 1 and 240 (got {})",
            d.refresh_hz
        )));
    }
    Ok(())
}
