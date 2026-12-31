use crate::config::{AvdConfig, validate_avd_name};
use crate::ports::PortAllocator;
use crate::process::{ProcessSpawner, SystemSpawner};
use crate::tools::{SdkTools, default_avd_home};
use aemu_android::adb::serial_for_port;
use aemu_android::runner::{CommandSpec, SharedRunner, SystemRunner};
use aemu_core::{AemuError, InstanceSpec, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Snapshot operation sent to the emulator console through `adb emu`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotOp {
    Save,
    Load,
    Delete,
    List,
}

/// One AVD managed by `AvdBackend`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvdRecord {
    pub name: String,
    pub avd_dir: PathBuf,
    pub ini_path: PathBuf,
    pub console_port: Option<u16>,
    pub adb_port: Option<u16>,
    pub pid: Option<u32>,
}

impl AvdRecord {
    pub fn adb_serial(&self) -> Option<String> {
        self.console_port.map(serial_for_port)
    }
}

/// Options for starting an AVD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvdStartOptions {
    /// Prefer loading an emulator quick-boot snapshot.
    pub quick_boot: bool,
    /// Named snapshot to restore on start.
    pub snapshot: Option<String>,
    /// How long to wait for `sys.boot_completed=1`.
    pub boot_timeout_ms: u64,
}

impl Default for AvdStartOptions {
    fn default() -> Self {
        Self {
            quick_boot: true,
            snapshot: None,
            boot_timeout_ms: 180_000,
        }
    }
}

/// Result of a successful start (emulator spawned and boot completed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvdRecordStart {
    pub record: AvdRecord,
    pub quick_boot_used: bool,
    pub boot_ms: u64,
}

/// Android SDK emulator compatibility backend.
///
/// The backend owns AVD configuration, port reservation and emulator process
/// lifecycle. All short-lived SDK invocations go through the injected
/// [`SharedRunner`] as argv vectors; the long-running emulator process is
/// created by the injected [`ProcessSpawner`].
pub struct AvdBackend {
    tools: SdkTools,
    avd_home: PathBuf,
    runner: SharedRunner,
    spawner: Arc<dyn ProcessSpawner>,
    ports: PortAllocator,
    records: Mutex<HashMap<String, AvdRecord>>,
}

impl AvdBackend {
    pub fn new(
        runner: SharedRunner,
        tools: SdkTools,
        avd_home: PathBuf,
        spawner: Arc<dyn ProcessSpawner>,
    ) -> Self {
        Self {
            tools,
            avd_home,
            runner,
            spawner,
            ports: PortAllocator::default_range(),
            records: Mutex::new(HashMap::new()),
        }
    }

    /// Build a backend from the host environment (SDK tools discovered from
    /// `ANDROID_SDK_ROOT`/`PATH`, AVD home from `ANDROID_AVD_HOME`/`$HOME`).
    pub fn from_env(runner: SharedRunner) -> Result<Self> {
        let tools = SdkTools::discover();
        tools.require()?;
        Ok(Self::new(
            runner,
            tools,
            default_avd_home(),
            Arc::new(SystemSpawner::new()),
        ))
    }

    /// Convenience constructor using the real system process runner.
    pub fn system() -> Result<Self> {
        Self::from_env(Arc::new(SystemRunner::new()))
    }

    pub fn tools(&self) -> &SdkTools {
        &self.tools
    }

    pub fn avd_home(&self) -> &Path {
        &self.avd_home
    }

    pub fn avd_dir(&self, name: &str) -> PathBuf {
        self.avd_home.join(format!("{name}.avd"))
    }

    pub fn ini_path(&self, name: &str) -> PathBuf {
        self.avd_home.join(format!("{name}.ini"))
    }

    /// Reserve an explicit console/ADB port pair requested by a spec.
    pub fn reserve_ports(&self, console: u16, adb: u16) -> Result<()> {
        self.ports.reserve_explicit(console, adb)
    }

    /// Report whether the backend can currently run emulators.
    pub fn availability(&self) -> std::result::Result<(), String> {
        let missing = self.tools.missing();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "missing Android SDK tools: {} (searched ANDROID_SDK_ROOT/ANDROID_HOME and PATH)",
                missing.join(", ")
            ))
        }
    }

    pub fn record(&self, name: &str) -> Option<AvdRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    pub fn running_records(&self) -> Vec<AvdRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|r| r.pid.is_some())
            .cloned()
            .collect()
    }

    fn update_record(&self, name: &str, update: impl FnOnce(&mut AvdRecord)) {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(record) = records.get_mut(name) {
            update(record);
        }
    }

    /// Register a lifecycle record loaded from persistent runtime state (for
    /// example after a new CLI process starts). This lets `stop`, `snapshot`
    /// and `delete` operate on an emulator launched by an earlier process.
    pub fn adopt_record(&self, record: AvdRecord) -> Result<()> {
        validate_avd_name(&record.name)?;
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(record.name.clone(), record);
        Ok(())
    }

    /// Create an AVD through `avdmanager`, then enforce the backend's
    /// hardware/software-GPU configuration in `config.ini` and `<name>.ini`.
    pub fn create(&self, spec: &InstanceSpec) -> Result<AvdRecord> {
        let config = AvdConfig::from_spec(spec)?;
        self.tools.require()?;
        let name = &config.name;
        let argv = vec![
            "create".to_string(),
            "avd".to_string(),
            "-n".to_string(),
            name.clone(),
            "-k".to_string(),
            spec.system_image.clone(),
            "-d".to_string(),
            config.device_profile.clone(),
            "--force".to_string(),
        ];
        let output = self.runner.run(&CommandSpec::new(
            self.tools.avdmanager.clone().into_os_string(),
            argv.clone(),
            Duration::from_secs(120),
        ))?;
        let combined = format!("{}{}", output.stdout_string(), output.stderr_string());
        if !output.success() {
            return Err(AemuError::Backend(format!(
                "avdmanager create avd failed (exit {}): {}",
                output.exit_code,
                combined.trim()
            )));
        }
        let avd_dir = self.avd_dir(name);
        let ini_path = self.ini_path(name);
        std::fs::create_dir_all(&avd_dir).map_err(|err| {
            AemuError::Io(std::io::Error::new(
                err.kind(),
                format!("cannot create AVD directory {}: {err}", avd_dir.display()),
            ))
        })?;
        let config_ini = avd_dir.join("config.ini");
        let existing = std::fs::read_to_string(&config_ini).ok();
        write_atomic(
            &config_ini,
            config.render_config_ini(existing.as_deref()).as_bytes(),
        )?;
        let ini_text = config.render_avd_ini(&avd_dir.to_string_lossy());
        write_atomic(&ini_path, ini_text.as_bytes())?;

        let record = AvdRecord {
            name: name.clone(),
            avd_dir,
            ini_path,
            console_port: None,
            adb_port: None,
            pid: None,
        };
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.clone(), record.clone());
        Ok(record)
    }

    /// Build the emulator argv vector for a start.
    pub fn emulator_argv(
        &self,
        config: &AvdConfig,
        headless: bool,
        console_port: u16,
        adb_port: u16,
        options: &AvdStartOptions,
    ) -> Result<Vec<String>> {
        let mut argv = vec![
            "-avd".to_string(),
            config.name.clone(),
            "-ports".to_string(),
            format!("{console_port},{adb_port}"),
            "-gpu".to_string(),
            config.gpu_arg.clone(),
            "-no-audio".to_string(),
            "-no-boot-anim".to_string(),
            "-no-metrics".to_string(),
            "-memory".to_string(),
            config.memory_mb.to_string(),
            "-cores".to_string(),
            config.cpus.to_string(),
        ];
        if headless {
            argv.push("-no-window".to_string());
        }
        if let Some(snapshot) = &options.snapshot {
            validate_snapshot_name(snapshot)?;
            argv.push("-snapshot".to_string());
            argv.push(snapshot.clone());
            // A restored snapshot must not overwrite the saved state.
            argv.push("-no-snapshot-save".to_string());
        } else if !options.quick_boot {
            argv.push("-no-snapshot-load".to_string());
            argv.push("-no-snapshot-save".to_string());
        }
        Ok(argv)
    }

    /// Start an existing AVD, wait for Android boot completion and return the
    /// recorded lifecycle details. On any failure the process is killed and
    /// ports are released before returning the error.
    pub fn start(&self, spec: &InstanceSpec, options: &AvdStartOptions) -> Result<AvdRecordStart> {
        let config = AvdConfig::from_spec(spec)?;
        self.tools.require()?;
        let name = &config.name;
        let avd_dir = self.avd_dir(name);
        if !avd_dir.join("config.ini").is_file() {
            return Err(AemuError::NotFound(format!(
                "AVD '{name}' is not created (missing {})",
                avd_dir.join("config.ini").display()
            )));
        }
        let existing = self.record(name);
        if existing
            .as_ref()
            .is_some_and(|r| r.pid.map(|pid| self.spawner.alive(pid)).unwrap_or(false))
        {
            return Err(AemuError::Conflict(format!(
                "AVD '{name}' is already running"
            )));
        }
        let (console_port, adb_port) = match existing {
            Some(record) if record.console_port.is_some() && record.adb_port.is_some() => {
                (record.console_port.unwrap(), record.adb_port.unwrap())
            }
            _ => {
                let (console, adb) = self.ports.reserve_pair()?;
                (console, adb)
            }
        };
        let argv = self.emulator_argv(&config, spec.headless, console_port, adb_port, options)?;
        let mut full = argv;
        full.extend(spec.extra_args.iter().cloned());
        let started = Instant::now();
        let spawned = self.spawner.spawn(&CommandSpec::new(
            self.tools.emulator.clone().into_os_string(),
            full,
            Duration::from_secs(10),
        ));
        let pid = match spawned {
            Ok(pid) => pid,
            Err(err) => {
                self.ports.release(console_port, adb_port);
                return Err(err);
            }
        };
        let record = AvdRecord {
            name: name.clone(),
            avd_dir,
            ini_path: self.ini_path(name),
            console_port: Some(console_port),
            adb_port: Some(adb_port),
            pid: Some(pid),
        };
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.clone(), record.clone());

        let boot = self.wait_for_boot(console_port, pid, options.boot_timeout_ms);
        match boot {
            Ok(()) => Ok(AvdRecordStart {
                record,
                quick_boot_used: options.snapshot.is_some() || options.quick_boot,
                boot_ms: started.elapsed().as_millis() as u64,
            }),
            Err(err) => {
                let _ = self.spawner.kill(pid, true);
                self.ports.release(console_port, adb_port);
                self.update_record(name, |r| {
                    r.pid = None;
                    r.console_port = None;
                    r.adb_port = None;
                });
                Err(err)
            }
        }
    }

    fn wait_for_boot(&self, console_port: u16, pid: u32, timeout_ms: u64) -> Result<()> {
        let adb = aemu_android::AdbClient::new(
            self.runner.clone(),
            self.tools.adb.to_string_lossy().into_owned(),
            serial_for_port(console_port),
        );
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            if !self.spawner.alive(pid) {
                return Err(AemuError::Backend(format!(
                    "emulator process {pid} exited before Android finished booting"
                )));
            }
            if let Ok(value) = adb.getprop("sys.boot_completed") {
                if value.trim() == "1" {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(AemuError::Timeout(format!(
                    "Android did not report sys.boot_completed=1 within {timeout_ms} ms on emulator-{console_port}"
                )));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stop a running AVD: ask the console to kill it, then fall back to
    /// SIGTERM/SIGKILL. Returns the PID that was stopped, if any.
    pub fn stop(&self, name: &str, force: bool) -> Result<Option<u32>> {
        validate_avd_name(name)?;
        self.tools.require_adb()?;
        let record = self.record(name);
        let Some(record) = record else {
            return Ok(None);
        };
        let Some(pid) = record.pid else {
            return Ok(None);
        };
        let alive = self.spawner.alive(pid);
        if alive {
            if let Some(port) = record.console_port {
                let spec = CommandSpec::new(
                    self.tools.adb.clone().into_os_string(),
                    vec![
                        "-s".to_string(),
                        serial_for_port(port),
                        "emu".to_string(),
                        "kill".to_string(),
                    ],
                    Duration::from_secs(5),
                );
                let _ = self.runner.run(&spec);
            }
            if !self.wait_dead(pid, Duration::from_secs(10)) {
                let _ = self.spawner.kill(pid, false);
                if !self.wait_dead(pid, Duration::from_secs(3)) || force {
                    let _ = self.spawner.kill(pid, true);
                    self.wait_dead(pid, Duration::from_secs(3));
                }
            }
        }
        if self.spawner.alive(pid) {
            return Err(AemuError::Backend(format!(
                "emulator process {pid} did not exit"
            )));
        }
        if let (Some(c), Some(a)) = (record.console_port, record.adb_port) {
            self.ports.release(c, a);
        }
        self.update_record(name, |r| {
            r.pid = None;
            r.console_port = None;
            r.adb_port = None;
        });
        Ok(Some(pid))
    }

    fn wait_dead(&self, pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.spawner.alive(pid) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// Delete an AVD: stop it if running, remove its directory and `.ini`.
    pub fn delete(&self, name: &str) -> Result<()> {
        validate_avd_name(name)?;
        let _ = self.stop(name, false)?;
        let avd_dir = self.avd_dir(name);
        let ini = self.ini_path(name);
        if avd_dir.exists() {
            std::fs::remove_dir_all(&avd_dir)?;
        }
        if ini.exists() {
            std::fs::remove_file(&ini)?;
        }
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        Ok(())
    }

    /// Save/load/delete/list AVD snapshots through `adb emu avd snapshot ...`.
    pub fn snapshot(&self, name: &str, op: SnapshotOp, snapshot: Option<&str>) -> Result<String> {
        validate_avd_name(name)?;
        let record = self
            .record(name)
            .filter(|r| r.pid.is_some())
            .ok_or_else(|| {
                AemuError::Conflict(format!(
                    "AVD '{name}' is not running; snapshots require a running emulator"
                ))
            })?;
        let port = record
            .console_port
            .ok_or_else(|| AemuError::Backend("running AVD has no console port".to_string()))?;
        let mut argv = vec![
            "-s".to_string(),
            serial_for_port(port),
            "emu".to_string(),
            "avd".to_string(),
            "snapshot".to_string(),
        ];
        match op {
            SnapshotOp::Save => {
                argv.push("save".to_string());
                argv.push(snapshot_name(snapshot)?);
            }
            SnapshotOp::Load => {
                argv.push("load".to_string());
                argv.push(snapshot_name(snapshot)?);
            }
            SnapshotOp::Delete => {
                argv.push("del".to_string());
                argv.push(snapshot_name(snapshot)?);
            }
            SnapshotOp::List => {}
        }
        self.tools.require_adb()?;
        let output = self.runner.run(&CommandSpec::new(
            self.tools.adb.clone().into_os_string(),
            argv,
            Duration::from_secs(30),
        ))?;
        let combined = format!("{}{}", output.stdout_string(), output.stderr_string());
        if output.success() && !combined.contains("KO:") && !combined.contains("error") {
            Ok(combined)
        } else {
            Err(AemuError::Backend(format!(
                "emulator snapshot {op:?} failed: {}",
                combined.trim()
            )))
        }
    }
}

fn snapshot_name(snapshot: Option<&str>) -> Result<String> {
    let Some(name) = snapshot else {
        return Err(AemuError::InvalidInput(
            "snapshot name is required for this operation".to_string(),
        ));
    };
    validate_snapshot_name(name)?;
    Ok(name.to_string())
}

/// Validate a snapshot name for use in console commands.
pub fn validate_snapshot_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(AemuError::InvalidInput(format!(
            "invalid snapshot name '{name}': use 1-64 characters from [A-Za-z0-9._-]"
        )))
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        AemuError::InvalidInput(format!("path {} has no parent directory", path.display()))
    })?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string()),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aemu_android::runner::{CommandOutput, CommandRunner};
    use aemu_core::{BackendKind, GpuMode};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    struct FakeRunner {
        calls: Mutex<Vec<CommandSpec>>,
        responses: Mutex<VecDeque<(String, i32)>>,
        spawner: Mutex<Option<Arc<FakeSpawner>>>,
    }

    impl FakeRunner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(VecDeque::new()),
                spawner: Mutex::new(None),
            })
        }
        fn push(&self, stdout: &str, exit_code: i32) {
            self.responses
                .lock()
                .unwrap()
                .push_back((stdout.to_string(), exit_code));
        }
        fn argv(&self, i: usize) -> Vec<String> {
            self.calls.lock().unwrap()[i].args.clone()
        }
        fn count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
            self.calls.lock().unwrap().push(spec.clone());
            // `adb emu kill` makes the fake emulator process exit.
            if spec.args.iter().any(|a| a == "kill") && spec.args.iter().any(|a| a == "emu") {
                if let Some(spawner) = self.spawner.lock().unwrap().clone() {
                    spawner.alive.lock().unwrap().clear();
                }
            }
            let (stdout, exit_code) = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| (String::new(), 0));
            Ok(CommandOutput {
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
                exit_code,
                duration_ms: 1,
                timed_out: false,
            })
        }
    }

    struct FakeSpawner {
        spawned: Mutex<Vec<CommandSpec>>,
        alive: Mutex<std::collections::HashSet<u32>>,
        next_pid: Mutex<u32>,
        killed: Mutex<Vec<(u32, bool)>>,
    }

    impl FakeSpawner {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                spawned: Mutex::new(Vec::new()),
                alive: Mutex::new(std::collections::HashSet::new()),
                next_pid: Mutex::new(1000),
                killed: Mutex::new(Vec::new()),
            })
        }
        fn spawned_specs(&self) -> Vec<CommandSpec> {
            self.spawned.lock().unwrap().clone()
        }
    }

    impl ProcessSpawner for FakeSpawner {
        fn spawn(&self, spec: &CommandSpec) -> Result<u32> {
            self.spawned.lock().unwrap().push(spec.clone());
            let mut next = self.next_pid.lock().unwrap();
            *next += 1;
            let pid = *next;
            self.alive.lock().unwrap().insert(pid);
            Ok(pid)
        }
        fn kill(&self, pid: u32, force: bool) -> Result<()> {
            self.killed.lock().unwrap().push((pid, force));
            self.alive.lock().unwrap().remove(&pid);
            Ok(())
        }
        fn alive(&self, pid: u32) -> bool {
            self.alive.lock().unwrap().contains(&pid)
        }
    }

    struct Harness {
        #[allow(dead_code)]
        dir: tempfile::TempDir,
        runner: Arc<FakeRunner>,
        spawner: Arc<FakeSpawner>,
        backend: AvdBackend,
    }

    fn write_exe(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Create a temp dir containing fake executable SDK tools plus an AVD home.
    fn harness() -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let sdk = dir.path().join("sdk");
        std::fs::create_dir_all(&sdk).unwrap();
        for name in ["adb", "emulator", "avdmanager"] {
            write_exe(&sdk.join(name));
        }
        let tools = SdkTools::new(
            sdk.join("adb"),
            sdk.join("emulator"),
            sdk.join("avdmanager"),
        );
        let avd_home = dir.path().join("avd");
        std::fs::create_dir_all(&avd_home).unwrap();
        let runner = FakeRunner::new();
        let spawner = FakeSpawner::new();
        *runner.spawner.lock().unwrap() = Some(spawner.clone());
        let backend = AvdBackend::new(runner.clone(), tools, avd_home, spawner.clone());
        Harness {
            dir,
            runner,
            spawner,
            backend,
        }
    }

    fn spec(name: &str) -> InstanceSpec {
        InstanceSpec {
            name: name.to_string(),
            backend: BackendKind::AndroidAvd,
            system_image: "system-images;android-34;google_apis;x86_64".to_string(),
            device_profile: "pixel_6".to_string(),
            memory_mb: 2048,
            cpus: 4,
            ..InstanceSpec::default()
        }
    }

    fn created_harness(name: &str) -> Harness {
        let h = harness();
        h.runner.push("", 0);
        h.backend.create(&spec(name)).unwrap();
        h
    }

    #[test]
    fn create_invokes_avdmanager_and_writes_software_gpu_config() {
        let h = created_harness("aemu_test");
        assert_eq!(
            h.runner.argv(0),
            vec![
                "create",
                "avd",
                "-n",
                "aemu_test",
                "-k",
                "system-images;android-34;google_apis;x86_64",
                "-d",
                "pixel_6",
                "--force"
            ]
        );
        let cfg_path = h.backend.avd_dir("aemu_test").join("config.ini");
        let cfg = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(cfg.contains("hw.gpu.mode=swiftshader_indirect"));
        assert!(cfg.contains("hw.ramSize=2048"));
        assert!(cfg.contains("hw.cpu.ncore=4"));
        let ini = std::fs::read_to_string(h.backend.ini_path("aemu_test")).unwrap();
        assert!(ini.contains(&format!(
            "path={}",
            h.backend.avd_dir("aemu_test").display()
        )));
        assert_eq!(h.runner.count(), 1);
    }

    #[test]
    fn create_rejects_host_gpu_before_invoking_avdmanager() {
        let h = harness();
        let mut s = spec("host_gpu");
        s.gpu = GpuMode::Host;
        let err = h.backend.create(&s).unwrap_err();
        assert_eq!(err.code(), "unsupported");
        assert_eq!(h.runner.count(), 0);
    }

    #[test]
    fn create_surfaces_avdmanager_failure() {
        let h = harness();
        h.runner.push("Error: package not installed", 1);
        let err = h.backend.create(&spec("missing_image")).unwrap_err();
        assert_eq!(err.code(), "backend_error");
        assert!(err.to_string().contains("package not installed"));
        assert!(!h.backend.avd_dir("missing_image").exists());
    }

    #[test]
    fn start_spawns_headless_emulator_with_ports_and_software_gpu() {
        let h = created_harness("aemu_test");
        h.runner.push("1\n", 0); // sys.boot_completed
        let started = h
            .backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap();
        let argv = h.spawner.spawned_specs()[0].args.clone();
        assert_eq!(argv[0], "-avd");
        assert_eq!(argv[1], "aemu_test");
        let ports_idx = argv.iter().position(|a| a == "-ports").unwrap();
        let ports = &argv[ports_idx + 1];
        let parts: Vec<u16> = ports.split(',').map(|p| p.parse().unwrap()).collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1], parts[0] + 1);
        assert!(argv.contains(&"-gpu".to_string()));
        assert_eq!(
            argv[argv.iter().position(|a| a == "-gpu").unwrap() + 1],
            "swiftshader_indirect"
        );
        assert!(argv.contains(&"-no-window".to_string()));
        assert!(argv.contains(&"-no-audio".to_string()));
        assert!(argv.contains(&"-no-boot-anim".to_string()));
        assert!(argv.contains(&"-memory".to_string()));
        assert!(argv.contains(&"-cores".to_string()));
        assert!(!argv.contains(&"-no-snapshot-load".to_string()));
        let record = &started.record;
        assert_eq!(record.console_port, Some(parts[0]));
        assert_eq!(record.adb_port, Some(parts[1]));
        assert_eq!(
            record.adb_serial().unwrap(),
            format!("emulator-{}", parts[0])
        );
        assert!(record.pid.is_some());
        assert!(started.quick_boot_used);
        // Boot poll went through adb targeting the allocated serial.
        let boot_argv = h.runner.argv(1);
        assert_eq!(boot_argv[0], "-s");
        assert_eq!(boot_argv[1], format!("emulator-{}", parts[0]));
        assert_eq!(boot_argv[2], "shell");
        assert_eq!(boot_argv[3], "getprop sys.boot_completed");
    }

    #[test]
    fn cold_boot_and_named_snapshot_flags_and_extra_args() {
        let h = created_harness("aemu_test");
        h.runner.push("1\n", 0);
        h.backend
            .start(
                &spec("aemu_test"),
                &AvdStartOptions {
                    quick_boot: false,
                    snapshot: None,
                    boot_timeout_ms: 1000,
                },
            )
            .unwrap();
        let argv = h.spawner.spawned_specs()[0].args.clone();
        assert!(argv.contains(&"-no-snapshot-load".to_string()));
        assert!(argv.contains(&"-no-snapshot-save".to_string()));

        // Stop, then start from a named snapshot with extra args.
        h.backend.stop("aemu_test", false).unwrap();
        let mut s = spec("aemu_test");
        s.extra_args = vec!["-verbose".to_string(), "-wipe-data".to_string()];
        h.runner.push("1\n", 0);
        h.backend
            .start(
                &s,
                &AvdStartOptions {
                    quick_boot: true,
                    snapshot: Some("quick1".to_string()),
                    boot_timeout_ms: 1000,
                },
            )
            .unwrap();
        let argv = h.spawner.spawned_specs()[1].args.clone();
        let snap_idx = argv.iter().position(|a| a == "-snapshot").unwrap();
        assert_eq!(argv[snap_idx + 1], "quick1");
        assert!(argv.contains(&"-no-snapshot-save".to_string()));
        assert_eq!(argv[argv.len() - 2..], ["-verbose", "-wipe-data"]);
    }

    #[test]
    fn starting_unknown_avd_or_twice_is_rejected() {
        let h = harness();
        let err = h
            .backend
            .start(&spec("ghost"), &AvdStartOptions::default())
            .unwrap_err();
        assert_eq!(err.code(), "not_found");
        assert!(h.spawner.spawned_specs().is_empty());

        let h = created_harness("aemu_test");
        h.runner.push("1\n", 0);
        h.backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap();
        let err = h
            .backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert_eq!(h.spawner.spawned_specs().len(), 1);
    }

    #[test]
    fn boot_timeout_kills_emulator_and_releases_ports() {
        let h = created_harness("aemu_test");
        let err = h
            .backend
            .start(
                &spec("aemu_test"),
                &AvdStartOptions {
                    quick_boot: true,
                    snapshot: None,
                    boot_timeout_ms: 30,
                },
            )
            .unwrap_err();
        assert_eq!(err.code(), "timeout");
        let pid = 1001;
        assert!(!h.spawner.alive(pid));
        assert_eq!(
            h.spawner.killed.lock().unwrap().first().unwrap(),
            &(pid, true)
        );
        let record = h.backend.record("aemu_test").unwrap();
        assert!(record.pid.is_none());
        // Ports are free again: a second start allocates cleanly.
        h.runner.push("1\n", 0);
        h.backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap();
        assert_eq!(h.spawner.spawned_specs().len(), 2);
    }

    #[test]
    fn stop_asks_console_to_kill_then_releases_and_delete_removes_files() {
        let h = created_harness("aemu_test");
        h.runner.push("1\n", 0);
        let started = h
            .backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap();
        let console_port = started.record.console_port.unwrap();
        let pid = started.record.pid.unwrap();
        let stopped = h.backend.stop("aemu_test", false).unwrap();
        assert_eq!(stopped, Some(pid));
        let kill_call_idx = h.runner.count() - 1;
        let kill_argv = h.runner.argv(kill_call_idx);
        assert_eq!(
            kill_argv,
            vec!["-s", &format!("emulator-{console_port}"), "emu", "kill"]
        );
        assert!(h.backend.record("aemu_test").unwrap().pid.is_none());
        // Stopping again is a no-op.
        assert_eq!(h.backend.stop("aemu_test", false).unwrap(), None);
        // Delete removes the AVD directory and the .ini pointer.
        h.backend.delete("aemu_test").unwrap();
        assert!(!h.backend.avd_dir("aemu_test").exists());
        assert!(!h.backend.ini_path("aemu_test").exists());
    }

    #[test]
    fn snapshots_use_adb_emu_and_require_running_avd() {
        let h = created_harness("aemu_test");
        let err = h
            .backend
            .snapshot("aemu_test", SnapshotOp::Save, Some("s1"))
            .unwrap_err();
        assert_eq!(err.code(), "conflict");
        h.runner.push("1\n", 0);
        let started = h
            .backend
            .start(&spec("aemu_test"), &AvdStartOptions::default())
            .unwrap();
        let serial = format!("emulator-{}", started.record.console_port.unwrap());
        h.runner.push("OK\r\n", 0);
        h.backend
            .snapshot("aemu_test", SnapshotOp::Save, Some("s1"))
            .unwrap();
        let idx = h.runner.count() - 1;
        assert_eq!(
            h.runner.argv(idx),
            vec!["-s", &serial, "emu", "avd", "snapshot", "save", "s1"]
        );
        h.runner.push("OK\r\n", 0);
        h.backend
            .snapshot("aemu_test", SnapshotOp::Load, Some("s1"))
            .unwrap();
        let idx = h.runner.count() - 1;
        assert_eq!(
            h.runner.argv(idx),
            vec!["-s", &serial, "emu", "avd", "snapshot", "load", "s1"]
        );
        let err = h
            .backend
            .snapshot("aemu_test", SnapshotOp::Delete, Some("bad name"))
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        h.runner.push("KO: snapshot not found\r\n", 0);
        let err = h
            .backend
            .snapshot("aemu_test", SnapshotOp::Delete, Some("missing"))
            .unwrap_err();
        assert_eq!(err.code(), "backend_error");
    }

    #[test]
    fn missing_sdk_tools_report_in_precise_terms() {
        let dir = tempfile::tempdir().unwrap();
        let _ = &dir;
        let backend = AvdBackend::new(
            FakeRunner::new(),
            SdkTools::new("/no/adb", "/no/emulator", "/no/avdmanager"),
            dir.path().to_path_buf(),
            FakeSpawner::new(),
        );
        let detail = backend.availability().unwrap_err();
        assert!(
            detail.contains("adb") && detail.contains("emulator") && detail.contains("avdmanager")
        );
        let err = backend.create(&spec("x")).unwrap_err();
        assert_eq!(err.code(), "unavailable");
    }
}
