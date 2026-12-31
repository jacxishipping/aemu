use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Integer screen rectangle in physical pixels; origin is top-left.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn center(&self) -> (f32, f32) {
        (
            (self.left + self.right) as f32 / 2.0,
            (self.top + self.bottom) as f32 / 2.0,
        )
    }
}

/// One node of the Android accessibility/UI hierarchy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UiNode {
    pub text: Option<String>,
    pub resource_id: Option<String>,
    pub class: Option<String>,
    pub package: Option<String>,
    pub content_desc: Option<String>,
    pub hint: Option<String>,
    pub clickable: bool,
    pub long_clickable: bool,
    pub enabled: bool,
    pub focusable: bool,
    pub focused: bool,
    pub checkable: bool,
    pub checked: bool,
    pub selected: bool,
    pub scrollable: bool,
    pub visible: bool,
    pub bounds: Rect,
    pub children: Vec<UiNode>,
    /// Untyped attributes preserved for forward compatibility.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl UiNode {
    /// Depth-first iterator over this node and its descendants.
    pub fn walk(&self) -> Vec<&UiNode> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            out.push(node);
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }


}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UiHierarchy {
    pub package: Option<String>,
    pub activity: Option<String>,
    pub nodes: Vec<UiNode>,
    pub captured_at_ms: u64,
    pub compressed: bool,
}

impl UiHierarchy {
    /// Depth-first iterator over every node in the hierarchy.
    pub fn walk(&self) -> Vec<&UiNode> {
        let mut out = Vec::new();
        let mut stack: Vec<&UiNode> = self.nodes.iter().rev().collect();
        while let Some(node) = stack.pop() {
            out.push(node);
            for child in node.children.iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    pub fn find_by_resource_id(&self, resource_id: &str) -> Option<&UiNode> {
        self.walk()
            .into_iter()
            .find(|n| n.resource_id.as_deref() == Some(resource_id))
    }

    pub fn find_by_text_contains(&self, needle: &str) -> Option<&UiNode> {
        self.walk()
            .into_iter()
            .find(|n| n.text.as_deref().is_some_and(|t| t.contains(needle)))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Screenshot {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
    pub captured_at_ms: u64,
    /// Encoded image bytes. MCP wraps these as base64 image content.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScreenshotRequest {
    pub format: ImageFormat,
    /// Longest edge in pixels; `None` keeps native resolution.
    pub max_dim: Option<u32>,
}

impl Default for ScreenshotRequest {
    fn default() -> Self {
        Self {
            format: ImageFormat::Png,
            max_dim: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TapRequest {
    pub x: f32,
    pub y: f32,
    /// Press duration in milliseconds. `None` uses the backend's standard tap.
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SwipeRequest {
    pub from_x: f32,
    pub from_y: f32,
    pub to_x: f32,
    pub to_y: f32,
    pub duration_ms: u32,
    /// Optional intermediate points to approximate a curve.
    #[serde(default)]
    pub waypoints: Vec<Point>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LongPressRequest {
    pub x: f32,
    pub y: f32,
    pub duration_ms: u32,
}

impl LongPressRequest {
    pub const DEFAULT_DURATION_MS: u32 = 800;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DragRequest {
    pub from_x: f32,
    pub from_y: f32,
    pub to_x: f32,
    pub to_y: f32,
    /// Hold before moving, useful for drag-and-drop handles.
    pub hold_ms: u32,
    pub duration_ms: u32,
    /// Hold after reaching the target before lifting.
    pub release_hold_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TypeTextRequest {
    pub text: String,
    /// Press the IME action/Enter key after typing.
    pub submit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyRequest {
    /// Android key name or keycode, e.g. `home`, `back`, `KEYCODE_ENTER`.
    pub key: String,
}

/// One pointer path within a multi-touch gesture.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TouchStroke {
    pub pointer_id: u32,
    pub points: Vec<Point>,
    pub start_delay_ms: u32,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MultiTouchRequest {
    pub strokes: Vec<TouchStroke>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellRequest {
    pub command: String,
    pub timeout_ms: u64,
}

impl ShellRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout_ms: 30_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub truncated: bool,
}

impl ShellResult {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub mode: Option<u32>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileContent {
    pub path: String,
    pub size: u64,
    pub truncated: bool,
    pub sha256: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PushFileRequest {
    pub remote_path: String,
    pub data: Vec<u8>,
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullFileRequest {
    pub remote_path: String,
    /// Maximum bytes returned. Excess is reported as `truncated`.
    pub max_bytes: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SensorKind {
    Accelerometer,
    Gyroscope,
    Magnetometer,
    Light,
    Proximity,
    Pressure,
    Humidity,
    Temperature,
    StepCounter,
}

impl SensorKind {
    pub fn console_name(self) -> &'static str {
        match self {
            Self::Accelerometer => "acceleration",
            Self::Gyroscope => "gyroscope",
            Self::Magnetometer => "magnetic-field",
            Self::Light => "light",
            Self::Proximity => "proximity",
            Self::Pressure => "pressure",
            Self::Humidity => "humidity",
            Self::Temperature => "temperature",
            Self::StepCounter => "step",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SensorOverride {
    pub sensor: SensorKind,
    /// Values in the sensor's canonical units, e.g. acceleration in m/s^2.
    pub values: Vec<f32>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChargingState {
    #[default]
    Charging,
    Discharging,
    Full,
    NotCharging,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BatteryState {
    /// 0–100.
    pub level: u8,
    pub status: ChargingState,
    pub temperature_c: Option<f32>,
    /// Emulator console treats this as a percentage-derived setting.
    pub health: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Location {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude_m: Option<f64>,
    pub accuracy_m: Option<f64>,
    pub speed_mps: Option<f64>,
    pub bearing_deg: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProfile {
    #[default]
    Full,
    Gsm,
    Edge,
    Hspa,
    Lte,
    None,
}

impl NetworkProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Gsm => "gsm",
            Self::Edge => "edge",
            Self::Hspa => "hsdpa",
            Self::Lte => "lte",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct NetworkConditions {
    pub profile: Option<NetworkProfile>,
    /// Emulator console delay in milliseconds.
    pub latency_ms: Option<u32>,
    /// Downstream speed in kbps.
    pub throughput_kbps: Option<u32>,
    pub packet_loss_pct: Option<u8>,
    pub wifi_enabled: Option<bool>,
    pub cellular_enabled: Option<bool>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Verbose,
    #[default]
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl LogLevel {
    pub fn as_char(self) -> char {
        match self {
            Self::Verbose => 'V',
            Self::Debug => 'D',
            Self::Info => 'I',
            Self::Warn => 'W',
            Self::Error => 'E',
            Self::Fatal => 'F',
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct LogQuery {
    pub package: Option<String>,
    /// Minimum severity to include.
    pub min_level: Option<LogLevel>,
    pub tags: Vec<String>,
    pub lines: u32,
    /// Only entries at or after this RFC3339 timestamp.
    pub since: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogEntry {
    pub timestamp: Option<String>,
    pub pid: Option<u32>,
    pub tid: Option<u32>,
    pub level: LogLevel,
    pub tag: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct LogResult {
    pub entries: Vec<LogEntry>,
    pub truncated: bool,
}

impl LogResult {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Declarative wait condition. The runtime evaluates these against live device state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WaitCondition {
    BootCompleted,
    /// Foreground activity matches. `None` wildcards that field.
    ActivityResumed {
        package: Option<String>,
        activity: Option<String>,
    },
    UiTextContains {
        text: String,
    },
    UiTextMatches {
        regex: String,
    },
    UiNodeExists {
        text: Option<String>,
        resource_id: Option<String>,
        content_desc: Option<String>,
        class: Option<String>,
    },
    PackageInstalled {
        package: String,
    },
    LogContains {
        pattern: String,
        package: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitRequest {
    pub condition: WaitCondition,
    pub timeout_ms: u64,
    pub poll_ms: u64,
}

impl WaitRequest {
    pub fn new(condition: WaitCondition) -> Self {
        Self {
            condition,
            timeout_ms: 15_000,
            poll_ms: 250,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitResult {
    pub satisfied: bool,
    pub waited_ms: u64,
    pub detail: String,
    /// Matching UI node and its ancestor path, when the condition is UI-based.
    pub matched_node: Option<UiNode>,
    pub hierarchy: Option<UiHierarchy>,
}

/// Lightweight device metadata useful to agents before interacting.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct DeviceInfo {
    pub serial: String,
    pub model: Option<String>,
    pub manufacturer: Option<String>,
    pub android_version: Option<String>,
    pub sdk_level: Option<u32>,
    pub abi: Option<String>,
    pub width: u32,
    pub height: u32,
    pub density_dpi: Option<u32>,
    pub boot_completed: bool,
}
