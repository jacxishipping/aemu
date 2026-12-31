//! Runtime that composes the Android AVD compatibility backend and the native
//! KVM microVM behind the single [`aemu_core::AgentControl`] contract.
//!
//! State lives in an in-memory registry backed by per-instance directories in
//! the configured data directory (snapshot metadata manifests). Backend
//! routing is per-instance: `android_avd` instances talk to a real Android
//! emulator through `aemu-android` (ADB + emulator console); `native`
//! instances run the pure-Rust KVM microVM from `aemu-vmm`.

pub mod control;
pub mod wait;

use aemu_android::adb::serial_for_port;
use aemu_android::console::{EmulatorConsoleClient, TcpConsoleTransport};
use aemu_android::runner::{SharedRunner, SystemRunner};
use aemu_compat::{
    AvdBackend, AvdRecord, AvdStartOptions, ProcessSpawner, SdkTools, SystemSpawner,
    default_avd_home,
};
use aemu_core::{
    AemuError, BackendKind, InstanceId, InstanceSpec, InstanceState, InstanceStatus, Result,
    SnapshotInfo,
};
use aemu_vmm::uart::SerialOutput;
use aemu_vmm::{BootOutcome, NativeVm, VmControl};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Runtime configuration.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Directory holding instance workspaces and snapshot manifests.
    pub data_dir: PathBuf,
    /// AVD home passed to the compatibility backend.
    pub avd_home: PathBuf,
    /// SDK tool paths.
    pub tools: SdkTools,
    /// Maximum time to wait for an Android AVD to boot.
    pub boot_timeout_ms: u64,
    /// Total VM run budget for native instances (`0` waits until the guest
    /// resets/powers off).
    pub native_timeout_ms: u64,
    /// Maximum time `start_instance` waits for the native boot marker.
    pub native_boot_wait_ms: u64,
}

impl RuntimeConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            avd_home: default_avd_home(),
            tools: SdkTools::discover(),
            boot_timeout_ms: 180_000,
            native_timeout_ms: 30_000,
            native_boot_wait_ms: 15_000,
        }
    }

    pub fn with_avd_home(mut self, avd_home: impl Into<PathBuf>) -> Self {
        self.avd_home = avd_home.into();
        self
    }

    pub fn with_tools(mut self, tools: SdkTools) -> Self {
        self.tools = tools;
        self
    }
}

/// Serial-console marker printed by the native smoke init script once the
/// guest has finished booting.
pub const NATIVE_BOOT_MARKER: &str = "AEMU_BOOT_OK";

/// Live handle to a running native microVM.
pub struct NativeHandle {
    pub control: VmControl,
    pub serial: Arc<SerialOutput>,
    pub thread: Option<JoinHandle<Result<BootOutcome>>>,
}

/// Runtime record for one instance.
pub struct Entry {
    pub id: InstanceId,
    pub spec: InstanceSpec,
    pub avd_name: String,
    pub state: InstanceState,
    pub booted: bool,
    pub boot_ms: Option<u64>,
    pub console_port: Option<u16>,
    pub adb_port: Option<u16>,
    pub pid: Option<u32>,
    pub data_dir: PathBuf,
    pub snapshots: Vec<SnapshotInfo>,
    pub last_error: Option<String>,
    pub serial_tail: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<Instant>,
    pub native: Option<NativeHandle>,
}

impl Entry {
    pub fn status(&self) -> InstanceStatus {
        InstanceStatus {
            id: self.id.clone(),
            name: self.spec.name.clone(),
            backend: self.spec.backend,
            state: self.state,
            booted: self.booted,
            boot_ms: self.boot_ms,
            adb_port: self.adb_port,
            console_port: self.console_port,
            pid: self.pid,
            display_width: self.spec.display.width,
            display_height: self.spec.display.height,
            gpu_mode: self.spec.gpu.as_str().to_string(),
            system_image: if self.spec.backend == BackendKind::Native {
                self.spec
                    .kernel
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            } else {
                self.spec.system_image.clone()
            },
            data_dir: self.data_dir.display().to_string(),
            snapshot_count: self.snapshots.len(),
            last_error: self.last_error.clone(),
            updated_at: self.updated_at,
        }
    }
}

/// On-disk runtime record kept at `instances/<id>/instance.json`. It persists
/// lifecycle state across CLI invocations. Snapshot metadata stays in separate
/// manifests and is reloaded from `snapshots/`.
#[derive(Debug, Serialize, Deserialize)]
struct PersistedInstance {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    id: InstanceId,
    spec: InstanceSpec,
    avd_name: String,
    state: InstanceState,
    booted: bool,
    boot_ms: Option<u64>,
    console_port: Option<u16>,
    adb_port: Option<u16>,
    pid: Option<u32>,
    last_error: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

fn default_schema_version() -> u32 {
    1
}

impl PersistedInstance {
    fn from_entry(entry: &Entry) -> Self {
        Self {
            schema_version: 1,
            id: entry.id.clone(),
            spec: entry.spec.clone(),
            avd_name: entry.avd_name.clone(),
            state: entry.state,
            booted: entry.booted,
            boot_ms: entry.boot_ms,
            console_port: entry.console_port,
            adb_port: entry.adb_port,
            pid: entry.pid,
            last_error: entry.last_error.clone(),
            created_at: entry.created_at,
            updated_at: entry.updated_at,
        }
    }
}

/// The composed runtime consumed by MCP, CLI and tests.
pub struct AemuRuntime {
    pub(crate) config: RuntimeConfig,
    pub(crate) runner: SharedRunner,
    #[allow(dead_code)]
    pub(crate) spawner: Arc<dyn ProcessSpawner>,
    pub(crate) avd: AvdBackend,
    pub(crate) entries: Mutex<HashMap<InstanceId, Entry>>,
    counter: AtomicU64,
}

impl AemuRuntime {
    /// Build a runtime with explicit process abstractions (test injectable).
    pub fn new(
        config: RuntimeConfig,
        runner: SharedRunner,
        spawner: Arc<dyn ProcessSpawner>,
    ) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)?;
        std::fs::create_dir_all(&config.avd_home)?;
        let avd = AvdBackend::new(
            runner.clone(),
            config.tools.clone(),
            config.avd_home.clone(),
            spawner.clone(),
        );
        let entries = load_persisted_instances(&config, &spawner, &avd);
        Ok(Self {
            config,
            runner,
            spawner,
            avd,
            entries: Mutex::new(entries),
            counter: AtomicU64::new(0),
        })
    }

    /// Build a runtime using the real system process runner and spawner.
    pub fn system(data_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::new(
            RuntimeConfig::new(data_dir),
            Arc::new(SystemRunner::new()),
            Arc::new(SystemSpawner::new()),
        )
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.config.data_dir.join("instances")
    }

    /// Atomically persist one instance record so later CLI processes and the
    /// MCP server see the same lifecycle state.
    pub(crate) fn persist_entry(&self, id: &InstanceId) -> Result<()> {
        let persisted = {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            match entries.get(id) {
                Some(entry) => PersistedInstance::from_entry(entry),
                None => return Ok(()),
            }
        };
        let dir = self.instances_dir().join(&id.0);
        std::fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec_pretty(&persisted).map_err(AemuError::from)?;
        let tmp = dir.join(".instance.json.tmp");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, dir.join("instance.json"))?;
        Ok(())
    }

    /// Run a closure with a shared reference to an entry.
    pub(crate) fn with_entry<R>(&self, id: &InstanceId, f: impl FnOnce(&Entry) -> R) -> Result<R> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries
            .get(id)
            .ok_or_else(|| AemuError::NotFound(format!("instance '{id}' does not exist")))?;
        Ok(f(entry))
    }

    /// Run a closure with a mutable reference to an entry, refreshing
    /// `updated_at` afterwards.
    pub(crate) fn with_entry_mut<R>(
        &self,
        id: &InstanceId,
        f: impl FnOnce(&mut Entry) -> R,
    ) -> Result<R> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = entries
            .get_mut(id)
            .ok_or_else(|| AemuError::NotFound(format!("instance '{id}' does not exist")))?;
        let out = f(entry);
        entry.updated_at = Utc::now();
        Ok(out)
    }

    pub(crate) fn set_state(&self, id: &InstanceId, state: InstanceState, error: Option<String>) {
        let _ = self.with_entry_mut(id, |entry| {
            entry.state = state;
            entry.last_error = error;
            if !state.is_running() {
                entry.started_at = None;
            }
        });
    }

    /// Generate an instance id (validated name, or `inst-<n>` when absent).
    pub(crate) fn allocate_id(&self, requested: &str) -> Result<InstanceId> {
        let name = requested.trim();
        if name.is_empty() {
            let n = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            return Ok(InstanceId(format!("inst-{stamp}-{n}")));
        }
        validate_instance_name(name)?;
        Ok(InstanceId(name.to_string()))
    }

    /// Build an ADB client bound to a running Android instance.
    pub(crate) fn adb(&self, id: &InstanceId) -> Result<aemu_android::AdbClient> {
        let serial = self.with_entry(id, |entry| -> Result<String> {
            if entry.spec.backend != BackendKind::AndroidAvd {
                return Err(AemuError::Unsupported(
                    "ADB control is available only for android_avd instances; the native \
                     microVM has no Android userspace in Phase 1"
                        .to_string(),
                ));
            }
            if !entry.state.is_running() {
                return Err(AemuError::Conflict(format!(
                    "instance '{id}' is not running (state {:?})",
                    entry.state
                )));
            }
            let port = entry.console_port.ok_or_else(|| {
                AemuError::Backend(format!("instance '{id}' has no emulator console port"))
            })?;
            Ok(serial_for_port(port))
        })??;
        Ok(aemu_android::AdbClient::new(
            self.runner.clone(),
            self.config.tools.adb.to_string_lossy().into_owned(),
            serial,
        ))
    }

    /// Build an emulator console client for a running Android instance.
    pub(crate) fn console(
        &self,
        id: &InstanceId,
    ) -> Result<EmulatorConsoleClient<TcpConsoleTransport>> {
        let port = self.with_entry(id, |entry| -> Result<u16> {
            if entry.spec.backend != BackendKind::AndroidAvd {
                return Err(AemuError::Unsupported(
                    "emulator console is available only for android_avd instances".to_string(),
                ));
            }
            if !entry.state.is_running() {
                return Err(AemuError::Conflict(format!(
                    "instance '{id}' is not running (state {:?})",
                    entry.state
                )));
            }
            entry.console_port.ok_or_else(|| {
                AemuError::Backend(format!("instance '{id}' has no emulator console port"))
            })
        })??;
        let token = std::env::var("AEMU_CONSOLE_TOKEN")
            .ok()
            .filter(|v| !v.is_empty());
        EmulatorConsoleClient::connect(port, token.as_deref())
    }

    pub(crate) fn snapshots_dir(&self, entry: &Entry) -> PathBuf {
        entry.data_dir.join("snapshots")
    }

    /// Persist one snapshot manifest atomically under the instance workspace.
    pub(crate) fn write_snapshot_manifest(&self, entry: &Entry, info: &SnapshotInfo) -> Result<()> {
        let dir = self.snapshots_dir(entry);
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".{}.tmp", info.name));
        let final_path = dir.join(format!("{}.json", info.name));
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(info).map_err(AemuError::from)?,
        )?;
        std::fs::rename(&tmp, &final_path)?;
        Ok(())
    }

    /// Load snapshot manifests from an instance workspace.
    pub(crate) fn load_snapshots(&self, data_dir: &Path, id: &InstanceId) -> Vec<SnapshotInfo> {
        load_snapshot_manifests(data_dir, id)
    }
}

/// Load persisted instance records from `instances/*/instance.json`.
///
/// A `Running` Android record is kept only when its emulator PID is still
/// alive, and its AVD record is adopted by the compatibility backend so stop,
/// snapshot and delete work from a fresh process. Dead or un-restorable
/// records are downgraded to `Stopped` (or kept `Created`) in memory; the
/// corrected state is written on the next lifecycle mutation.
fn load_persisted_instances(
    config: &RuntimeConfig,
    spawner: &Arc<dyn ProcessSpawner>,
    avd: &AvdBackend,
) -> HashMap<InstanceId, Entry> {
    let mut entries = HashMap::new();
    let instances_dir = config.data_dir.join("instances");
    let Ok(read) = std::fs::read_dir(&instances_dir) else {
        return entries;
    };
    for item in read.flatten() {
        let data_dir = item.path();
        if !data_dir.is_dir() {
            continue;
        }
        let manifest = data_dir.join("instance.json");
        let Ok(bytes) = std::fs::read(&manifest) else {
            continue;
        };
        let mut persisted: PersistedInstance = match serde_json::from_slice(&bytes) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(path = %manifest.display(), error = %err, "skipping invalid instance manifest");
                continue;
            }
        };
        if validate_instance_name(&persisted.id.0).is_err() || persisted.schema_version != 1 {
            tracing::warn!(path = %manifest.display(), "skipping unsupported instance manifest");
            continue;
        }
        let id = persisted.id.clone();
        let alive = persisted.pid.map(|pid| spawner.alive(pid)).unwrap_or(false);
        let keep_running = persisted.spec.backend == BackendKind::AndroidAvd
            && alive
            && persisted.state.is_running();
        if keep_running {
            if let (Some(console_port), Some(adb_port), Some(pid)) =
                (persisted.console_port, persisted.adb_port, persisted.pid)
            {
                let record = AvdRecord {
                    name: persisted.avd_name.clone(),
                    avd_dir: avd.avd_dir(&persisted.avd_name),
                    ini_path: avd.ini_path(&persisted.avd_name),
                    console_port: Some(console_port),
                    adb_port: Some(adb_port),
                    pid: Some(pid),
                };
                if let Err(err) = avd.adopt_record(record) {
                    tracing::warn!(instance = %id, error = %err, "could not adopt persisted AVD record");
                    persisted.state = InstanceState::Stopped;
                    persisted.booted = false;
                    persisted.pid = None;
                    persisted.console_port = None;
                    persisted.adb_port = None;
                }
            } else {
                persisted.state = InstanceState::Stopped;
                persisted.booted = false;
                persisted.pid = None;
            }
        } else if persisted.state != InstanceState::Created
            && persisted.state != InstanceState::Failed
        {
            persisted.state = InstanceState::Stopped;
            persisted.booted = false;
            persisted.pid = None;
            persisted.console_port = None;
            persisted.adb_port = None;
        } else if !alive {
            persisted.pid = None;
            persisted.console_port = None;
            persisted.adb_port = None;
            if persisted.state == InstanceState::Failed
                && persisted.spec.backend == BackendKind::AndroidAvd
            {
                // Keep the recorded failure for diagnosis; the process is gone.
            }
        }
        let snapshots = load_snapshot_manifests(&data_dir, &id);
        entries.insert(
            id.clone(),
            Entry {
                id,
                spec: persisted.spec,
                avd_name: persisted.avd_name,
                state: persisted.state,
                booted: persisted.booted,
                boot_ms: persisted.boot_ms,
                console_port: persisted.console_port,
                adb_port: persisted.adb_port,
                pid: persisted.pid,
                data_dir,
                snapshots,
                last_error: persisted.last_error,
                serial_tail: None,
                created_at: persisted.created_at,
                updated_at: persisted.updated_at,
                started_at: if keep_running {
                    Some(Instant::now())
                } else {
                    None
                },
                native: None,
            },
        );
    }
    entries
}

/// Read snapshot manifests for an instance directory.
pub(crate) fn load_snapshot_manifests(data_dir: &Path, id: &InstanceId) -> Vec<SnapshotInfo> {
    let dir = data_dir.join("snapshots");
    let Ok(read) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in read.flatten() {
        let path = item.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(info) = serde_json::from_slice::<SnapshotInfo>(&bytes) {
                if &info.instance_id == id {
                    out.push(info);
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Instance names double as AVD names and file names; keep them conservative.
pub fn validate_instance_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(AemuError::InvalidInput(format!(
            "invalid instance name '{name}': use 1-64 characters from [A-Za-z0-9._-], not starting with '-' or '.'"
        )))
    }
}

/// Recursively sum file sizes (used for snapshot and workspace metrics).
pub(crate) fn directory_size(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(read) = std::fs::read_dir(path) {
        for item in read.flatten() {
            total = total.saturating_add(directory_size(&item.path()));
        }
    }
    total
}

/// Read resident set size (bytes) for a host PID from `/proc`.
pub(crate) fn process_rss_bytes(pid: u32) -> Option<u64> {
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4096)
}

/// Total host memory in bytes from `/proc/meminfo`.
pub(crate) fn host_memory_bytes() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            return kb * 1024;
        }
    }
    0
}

/// Whether `/dev/kvm` exists and can be opened read/write.
pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok()
}

/// Construct the start options for an Android AVD from runtime settings.
pub(crate) fn avd_start_options(
    quick_boot: bool,
    snapshot: Option<String>,
    boot_timeout_ms: u64,
) -> AvdStartOptions {
    AvdStartOptions {
        quick_boot,
        snapshot,
        boot_timeout_ms,
    }
}

/// Spawn the native boot loop for a prepared VM and wait briefly for the boot
/// marker or a clean exit.
pub(crate) fn launch_native(
    vm: NativeVm,
    timeout_ms: u64,
    boot_wait_ms: u64,
) -> (NativeHandle, bool) {
    let serial = vm.serial_output();
    let control = vm.control();
    let timeout = Duration::from_millis(timeout_ms);
    let thread = std::thread::Builder::new()
        .name("aemu-native-vcpu".to_string())
        .spawn(move || vm.boot(timeout))
        .ok();
    // Wait for the guest to print its boot marker (smoke init scripts) or to
    // stop on its own. A guest without the marker is still considered running.
    let _ = serial.wait_for(Duration::from_millis(boot_wait_ms.max(1)), |text| {
        text.contains(NATIVE_BOOT_MARKER) || text.contains("login:")
    });
    let booted =
        serial.snapshot().contains(NATIVE_BOOT_MARKER) || serial.snapshot().contains("login:");
    let handle = NativeHandle {
        control,
        serial,
        thread,
    };
    (handle, booted)
}
