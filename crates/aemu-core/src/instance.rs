use crate::config::BackendKind;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Opaque instance identifier. Stable for the lifetime of an instance workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[serde(transparent)]
pub struct InstanceId(pub String);

impl InstanceId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for InstanceId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for InstanceId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Created,
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    Failed,
}

impl InstanceState {
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstanceStatus {
    pub id: InstanceId,
    pub name: String,
    pub backend: BackendKind,
    pub state: InstanceState,
    /// True once Android reports `sys.boot_completed=1` (or native boot marker).
    pub booted: bool,
    pub boot_ms: Option<u64>,
    pub adb_port: Option<u16>,
    pub console_port: Option<u16>,
    pub pid: Option<u32>,
    pub display_width: u32,
    pub display_height: u32,
    pub gpu_mode: String,
    pub system_image: String,
    pub data_dir: String,
    pub snapshot_count: usize,
    pub last_error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// Outcome of a start or restore request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartResult {
    pub status: InstanceStatus,
    pub quick_boot_used: bool,
    pub boot_ms: Option<u64>,
    pub console_tail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StopResult {
    pub status: InstanceStatus,
    pub forced: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotCreateRequest {
    /// Auto-generated when absent.
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SnapshotInfo {
    pub name: String,
    pub instance_id: InstanceId,
    pub created_at: DateTime<Utc>,
    pub size_bytes: u64,
    pub bootable: bool,
    pub description: Option<String>,
}

impl SnapshotInfo {
    pub fn display_name(&self) -> &str {
        &self.name
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallOptions {
    pub replace: bool,
    pub grant_permissions: bool,
    pub allow_downgrade: bool,
    pub timeout_ms: u64,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            replace: true,
            grant_permissions: false,
            allow_downgrade: false,
            timeout_ms: 120_000,
        }
    }
}

/// APK source accepted by the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApkSource {
    /// Path on the machine hosting the AEMU daemon.
    HostPath(std::path::PathBuf),
    /// Raw APK bytes (already decoded from base64 at the MCP boundary).
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstallResult {
    pub package: Option<String>,
    pub version_code: Option<String>,
    pub success: bool,
    pub message: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppLaunchResult {
    pub package: String,
    pub activity: Option<String>,
    pub waited_for_activity: bool,
    pub resumed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppInfo {
    pub package: String,
    pub activity: Option<String>,
    pub pid: Option<u32>,
    pub version_name: Option<String>,
    pub version_code: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    AppCrash,
    NativeCrash,
    Anr,
    SystemCrash,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FailureEvent {
    pub kind: FailureKind,
    pub package: Option<String>,
    pub message: String,
    pub timestamp: Option<String>,
    pub details: String,
}

/// Lightweight status metrics for benchmarks and dashboards.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceMetrics {
    pub instance_id: InstanceId,
    pub uptime_ms: u64,
    pub boot_ms: Option<u64>,
    pub rss_bytes: Option<u64>,
    pub cpu_percent: Option<f32>,
    pub snapshots: usize,
    pub host_cpus: usize,
    pub host_memory_bytes: u64,
}
