use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Which execution engine owns an instance.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    /// Pure-Rust KVM microVM (Linux/Android kernel direct boot).
    #[default]
    Native,
    /// Rust-controlled Android SDK emulator with a mandatory software GPU path.
    /// Used when a full Android userspace/UI is required today.
    AndroidAvd,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::AndroidAvd => "android_avd",
        }
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for BackendKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().replace('-', "_").as_str() {
            "native" | "rust" => Ok(Self::Native),
            "android" | "android_avd" | "avd" | "compat" => Ok(Self::AndroidAvd),
            other => Err(format!(
                "unknown backend '{other}' (expected native or android_avd)"
            )),
        }
    }
}

/// Rendering backend. `Software` is the default and guaranteed path.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum GpuMode {
    /// Pure CPU rasterization only; never probes for a host GPU.
    #[default]
    Software,
    /// Prefer hardware if present, transparently fall back to software.
    Auto,
    /// Require host acceleration (fails if unavailable).
    Host,
}

impl GpuMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Auto => "auto",
            Self::Host => "host",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
    pub density_dpi: u32,
    pub refresh_hz: u32,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            width: 1080,
            height: 2400,
            density_dpi: 420,
            refresh_hz: 60,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkConfig {
    pub wifi_enabled: bool,
    pub cellular_enabled: bool,
    /// Optional host port for ADB; the runtime allocates one when absent.
    pub adb_port: Option<u16>,
    /// Optional host port for the emulator console.
    pub console_port: Option<u16>,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            wifi_enabled: true,
            cellular_enabled: true,
            adb_port: None,
            console_port: None,
        }
    }
}

/// Complete description of an instance to create.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct InstanceSpec {
    /// Human-friendly unique name. Also used for the AVD name in the compat backend.
    pub name: String,
    pub backend: BackendKind,
    /// Android SDK package path or a local system image identifier.
    pub system_image: String,
    /// Device profile, e.g. `pixel_6`.
    pub device_profile: String,
    pub memory_mb: u32,
    pub cpus: u8,
    pub display: DisplayConfig,
    pub gpu: GpuMode,
    pub headless: bool,
    pub network: NetworkConfig,
    pub quick_boot: bool,
    pub data_dir: Option<PathBuf>,
    /// Native backend: uncompressed x86_64 bzImage.
    pub kernel: Option<PathBuf>,
    /// Native backend: initramfs/initrd image.
    pub initrd: Option<PathBuf>,
    pub kernel_cmdline: Option<String>,
    /// Native backend: raw disk image (virtio-blk).
    pub disk_image: Option<PathBuf>,
    /// Backend-specific extra arguments. Never interpreted as shell.
    pub extra_args: Vec<String>,
}

impl Default for InstanceSpec {
    fn default() -> Self {
        Self {
            name: String::new(),
            backend: BackendKind::Native,
            system_image: String::new(),
            device_profile: "pixel_6".to_string(),
            memory_mb: 2048,
            cpus: 4,
            display: DisplayConfig::default(),
            gpu: GpuMode::Software,
            headless: true,
            network: NetworkConfig::default(),
            quick_boot: true,
            data_dir: None,
            kernel: None,
            initrd: None,
            kernel_cmdline: None,
            disk_image: None,
            extra_args: Vec::new(),
        }
    }
}

/// AEMU/tool version and host capability probe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Health {
    pub ok: bool,
    pub version: String,
    pub kvm_available: bool,
    pub adb_available: bool,
    pub sdk_emulator_available: bool,
    pub software_rendering: bool,
    pub backends: Vec<BackendHealth>,
    pub data_dir: String,
    pub instances: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendHealth {
    pub backend: BackendKind,
    pub available: bool,
    pub detail: String,
}

/// Static description of what a backend can actually do on this host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub backend: BackendKind,
    pub available: bool,
    pub software_gpu: bool,
    pub snapshots: bool,
    pub adb_shell: bool,
    pub full_android_ui: bool,
    pub multi_instance: bool,
    pub hardware_acceleration_optional: bool,
    pub notes: String,
}
