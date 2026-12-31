//! In-memory `AgentControl` fake used by the MCP protocol tests.
//!
//! It models enough behaviour (lifecycle, snapshots, packages, UI, input,
//! files, sensors) for the protocol suite to exercise every tool end to end
//! without KVM, ADB, or an Android SDK.

#![allow(dead_code)]

use aemu_core::*;
use async_trait::async_trait;
use chrono::Utc;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Default)]
pub struct Recorded {
    pub taps: Vec<(String, TapRequest)>,
    pub swipes: Vec<(String, SwipeRequest)>,
    pub long_presses: Vec<(String, LongPressRequest)>,
    pub drags: Vec<(String, DragRequest)>,
    pub typed: Vec<(String, TypeTextRequest)>,
    pub keys: Vec<(String, KeyRequest)>,
    pub multi_touches: Vec<(String, MultiTouchRequest)>,
    pub shells: Vec<(String, ShellRequest)>,
    pub pushed: Vec<(String, PushFileRequest)>,
    pub locations: Vec<(String, Location)>,
    pub sensors: Vec<(String, SensorOverride)>,
    pub batteries: Vec<(String, BatteryState)>,
    pub networks: Vec<(String, NetworkConditions)>,
    pub network_resets: Vec<String>,
    pub installed: Vec<(String, ApkSource, InstallOptions)>,
    pub uninstalled: Vec<(String, String, bool)>,
    pub launched: Vec<(String, String, Option<String>, bool)>,
    pub stopped_apps: Vec<(String, String)>,
    pub quick_boot_flags: Vec<bool>,
}

#[derive(Default)]
pub struct State {
    pub instances: BTreeMap<String, InstanceStatus>,
    pub specs: BTreeMap<String, InstanceSpec>,
    pub snapshots: BTreeMap<(String, String), SnapshotInfo>,
    pub packages: BTreeMap<String, AppInfo>,
    pub logs: Vec<LogEntry>,
    pub failures: Vec<FailureEvent>,
    pub files: BTreeMap<String, Vec<u8>>,
    pub records: Recorded,
    pub cleared_logs: usize,
}

pub struct FakeControl {
    state: Mutex<State>,
}

impl FakeControl {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }

    /// Inspect recorded interactions (tests).
    pub fn with_state<T>(&self, f: impl FnOnce(&State) -> T) -> T {
        f(&self.state.lock().unwrap())
    }

    fn ensure(&self, id: &InstanceId) -> AemuResult<()> {
        if self
            .state
            .lock()
            .unwrap()
            .instances
            .contains_key(id.as_str())
        {
            Ok(())
        } else {
            Err(AemuError::NotFound(format!("instance {id}")))
        }
    }
}

impl Default for FakeControl {
    fn default() -> Self {
        Self::new()
    }
}

type AemuResult<T> = std::result::Result<T, AemuError>;

#[async_trait]
impl AgentControl for FakeControl {
    async fn health(&self) -> AemuResult<Health> {
        let instances = self.state.lock().unwrap().instances.len();
        Ok(Health {
            ok: true,
            version: VERSION.to_string(),
            kvm_available: false,
            adb_available: true,
            sdk_emulator_available: true,
            software_rendering: true,
            backends: vec![
                BackendHealth {
                    backend: BackendKind::Native,
                    available: false,
                    detail: "fake: no KVM".into(),
                },
                BackendHealth {
                    backend: BackendKind::AndroidAvd,
                    available: true,
                    detail: "fake: software GPU".into(),
                },
            ],
            data_dir: "/tmp/aemu-fake".into(),
            instances,
        })
    }

    async fn backend_capabilities(&self) -> AemuResult<Vec<BackendCapabilities>> {
        Ok(vec![
            BackendCapabilities {
                backend: BackendKind::Native,
                available: false,
                software_gpu: false,
                snapshots: true,
                adb_shell: false,
                full_android_ui: false,
                multi_instance: true,
                hardware_acceleration_optional: true,
                notes: "fake native backend unavailable".into(),
            },
            BackendCapabilities {
                backend: BackendKind::AndroidAvd,
                available: true,
                software_gpu: true,
                snapshots: true,
                adb_shell: true,
                full_android_ui: true,
                multi_instance: true,
                hardware_acceleration_optional: true,
                notes: "fake Android AVD backend".into(),
            },
        ])
    }

    async fn list_instances(&self) -> AemuResult<Vec<InstanceStatus>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .instances
            .values()
            .cloned()
            .collect())
    }

    async fn get_instance(&self, id: &InstanceId) -> AemuResult<InstanceStatus> {
        self.state
            .lock()
            .unwrap()
            .instances
            .get(id.as_str())
            .cloned()
            .ok_or_else(|| AemuError::NotFound(format!("instance {id}")))
    }

    async fn create_instance(&self, spec: InstanceSpec) -> AemuResult<InstanceStatus> {
        if spec.name.trim().is_empty() {
            return Err(AemuError::InvalidInput("name must not be empty".into()));
        }
        let mut st = self.state.lock().unwrap();
        if st.instances.contains_key(&spec.name) {
            return Err(AemuError::Conflict(format!(
                "instance '{}' already exists",
                spec.name
            )));
        }
        let id = InstanceId(spec.name.clone());
        let status = InstanceStatus {
            id: id.clone(),
            name: spec.name.clone(),
            backend: spec.backend,
            state: InstanceState::Created,
            booted: false,
            boot_ms: None,
            adb_port: None,
            console_port: None,
            pid: None,
            display_width: spec.display.width,
            display_height: spec.display.height,
            gpu_mode: spec.gpu.as_str().to_string(),
            system_image: spec.system_image.clone(),
            data_dir: format!("/tmp/aemu-fake/{}", spec.name),
            snapshot_count: 0,
            last_error: None,
            updated_at: Utc::now(),
        };
        let key = spec.name.clone();
        st.specs.insert(key.clone(), spec);
        st.instances.insert(key, status.clone());
        Ok(status)
    }

    async fn start_instance(&self, id: &InstanceId, quick_boot: bool) -> AemuResult<StartResult> {
        let mut st = self.state.lock().unwrap();
        st.records.quick_boot_flags.push(quick_boot);
        let has_snapshot = st.snapshots.keys().any(|(iid, _)| iid == id.as_str());
        let Some(inst) = st.instances.get_mut(id.as_str()) else {
            return Err(AemuError::NotFound(format!("instance {id}")));
        };
        inst.state = InstanceState::Running;
        inst.booted = true;
        let boot_ms = if quick_boot && has_snapshot { 25 } else { 1200 };
        inst.boot_ms = Some(boot_ms);
        inst.adb_port = Some(5554);
        inst.console_port = Some(5556);
        inst.pid = Some(4242);
        inst.last_error = None;
        inst.updated_at = Utc::now();
        Ok(StartResult {
            status: inst.clone(),
            quick_boot_used: quick_boot && has_snapshot,
            boot_ms: Some(boot_ms),
            console_tail: Some("fake boot ok".into()),
        })
    }

    async fn stop_instance(&self, id: &InstanceId, force: bool) -> AemuResult<StopResult> {
        let mut st = self.state.lock().unwrap();
        let Some(inst) = st.instances.get_mut(id.as_str()) else {
            return Err(AemuError::NotFound(format!("instance {id}")));
        };
        inst.state = InstanceState::Stopped;
        inst.booted = false;
        inst.pid = None;
        inst.updated_at = Utc::now();
        Ok(StopResult {
            status: inst.clone(),
            forced: force,
        })
    }

    async fn delete_instance(&self, id: &InstanceId) -> AemuResult<()> {
        let mut st = self.state.lock().unwrap();
        if st.instances.remove(id.as_str()).is_none() {
            return Err(AemuError::NotFound(format!("instance {id}")));
        }
        st.specs.remove(id.as_str());
        st.snapshots.retain(|(iid, _), _| iid != id.as_str());
        Ok(())
    }

    async fn snapshot_create(
        &self,
        id: &InstanceId,
        request: SnapshotCreateRequest,
    ) -> AemuResult<SnapshotInfo> {
        let mut st = self.state.lock().unwrap();
        if !st.instances.contains_key(id.as_str()) {
            return Err(AemuError::NotFound(format!("instance {id}")));
        }
        let name = request
            .name
            .unwrap_or_else(|| format!("snap-{}", st.snapshots.len() + 1));
        if st
            .snapshots
            .contains_key(&(id.as_str().to_string(), name.clone()))
        {
            return Err(AemuError::Conflict(format!(
                "snapshot '{name}' already exists"
            )));
        }
        let info = SnapshotInfo {
            name: name.clone(),
            instance_id: id.clone(),
            created_at: Utc::now(),
            size_bytes: 4096,
            bootable: true,
            description: request.description,
        };
        st.snapshots
            .insert((id.as_str().to_string(), name), info.clone());
        if let Some(inst) = st.instances.get_mut(id.as_str()) {
            inst.snapshot_count += 1;
        }
        Ok(info)
    }

    async fn snapshot_list(&self, id: &InstanceId) -> AemuResult<Vec<SnapshotInfo>> {
        let st = self.state.lock().unwrap();
        if !st.instances.contains_key(id.as_str()) {
            return Err(AemuError::NotFound(format!("instance {id}")));
        }
        Ok(st
            .snapshots
            .iter()
            .filter(|((iid, _), _)| iid == id.as_str())
            .map(|(_, v)| v.clone())
            .collect())
    }

    async fn snapshot_restore(&self, id: &InstanceId, name: &str) -> AemuResult<StartResult> {
        let mut st = self.state.lock().unwrap();
        let key = (id.as_str().to_string(), name.to_string());
        if !st.snapshots.contains_key(&key) {
            return Err(AemuError::NotFound(format!("snapshot {name}")));
        }
        let Some(inst) = st.instances.get_mut(id.as_str()) else {
            return Err(AemuError::NotFound(format!("instance {id}")));
        };
        inst.state = InstanceState::Running;
        inst.booted = true;
        inst.boot_ms = Some(25);
        inst.updated_at = Utc::now();
        Ok(StartResult {
            status: inst.clone(),
            quick_boot_used: true,
            boot_ms: Some(25),
            console_tail: None,
        })
    }

    async fn snapshot_delete(&self, id: &InstanceId, name: &str) -> AemuResult<()> {
        let mut st = self.state.lock().unwrap();
        let key = (id.as_str().to_string(), name.to_string());
        if st.snapshots.remove(&key).is_none() {
            return Err(AemuError::NotFound(format!("snapshot {name}")));
        }
        if let Some(inst) = st.instances.get_mut(id.as_str()) {
            inst.snapshot_count = inst.snapshot_count.saturating_sub(1);
        }
        Ok(())
    }

    async fn device_info(&self, id: &InstanceId) -> AemuResult<DeviceInfo> {
        let st = self.state.lock().unwrap();
        let Some(inst) = st.instances.get(id.as_str()) else {
            return Err(AemuError::NotFound(format!("instance {id}")));
        };
        Ok(DeviceInfo {
            serial: "emulator-5554".into(),
            model: Some("Pixel 6".into()),
            manufacturer: Some("Google".into()),
            android_version: Some("14".into()),
            sdk_level: Some(34),
            abi: Some("x86_64".into()),
            width: inst.display_width,
            height: inst.display_height,
            density_dpi: Some(420),
            boot_completed: inst.booted,
        })
    }

    async fn install_apk(
        &self,
        id: &InstanceId,
        apk: ApkSource,
        options: InstallOptions,
    ) -> AemuResult<InstallResult> {
        self.ensure(id)?;
        if let ApkSource::HostPath(p) = &apk {
            if !p.exists() {
                return Err(AemuError::NotFound(format!(
                    "APK not found: {}",
                    p.display()
                )));
            }
        }
        if let ApkSource::Bytes(b) = &apk {
            if b.is_empty() {
                return Err(AemuError::InvalidInput("empty APK".into()));
            }
        }
        let mut st = self.state.lock().unwrap();
        st.records.installed.push((id.to_string(), apk, options));
        st.packages.insert(
            "com.example.app".into(),
            AppInfo {
                package: "com.example.app".into(),
                activity: Some(".MainActivity".into()),
                pid: None,
                version_name: Some("1.0".into()),
                version_code: Some("1".into()),
            },
        );
        Ok(InstallResult {
            package: Some("com.example.app".into()),
            version_code: Some("1".into()),
            success: true,
            message: "Success".into(),
            duration_ms: 12,
        })
    }

    async fn uninstall_package(
        &self,
        id: &InstanceId,
        package: &str,
        keep_data: bool,
    ) -> AemuResult<()> {
        self.ensure(id)?;
        let mut st = self.state.lock().unwrap();
        if st.packages.remove(package).is_none() {
            return Err(AemuError::NotFound(format!("package {package}")));
        }
        st.records
            .uninstalled
            .push((id.to_string(), package.to_string(), keep_data));
        Ok(())
    }

    async fn list_packages(
        &self,
        id: &InstanceId,
        third_party_only: bool,
    ) -> AemuResult<Vec<AppInfo>> {
        self.ensure(id)?;
        let _ = third_party_only;
        Ok(self
            .state
            .lock()
            .unwrap()
            .packages
            .values()
            .cloned()
            .collect())
    }

    async fn launch_app(
        &self,
        id: &InstanceId,
        package: &str,
        activity: Option<&str>,
        wait: bool,
    ) -> AemuResult<AppLaunchResult> {
        self.ensure(id)?;
        let mut st = self.state.lock().unwrap();
        if !st.packages.contains_key(package) {
            return Err(AemuError::NotFound(format!("package {package}")));
        }
        st.records.launched.push((
            id.to_string(),
            package.to_string(),
            activity.map(str::to_string),
            wait,
        ));
        Ok(AppLaunchResult {
            package: package.to_string(),
            activity: activity
                .map(str::to_string)
                .or_else(|| Some(".MainActivity".into())),
            waited_for_activity: wait,
            resumed: true,
        })
    }

    async fn stop_app(&self, id: &InstanceId, package: &str) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .stopped_apps
            .push((id.to_string(), package.to_string()));
        Ok(())
    }

    async fn ui_hierarchy(&self, id: &InstanceId, compressed: bool) -> AemuResult<UiHierarchy> {
        self.ensure(id)?;
        let button = UiNode {
            text: Some("Sign in".into()),
            resource_id: Some("com.example:id/sign_in".into()),
            class: Some("android.widget.Button".into()),
            package: Some("com.example.app".into()),
            content_desc: Some("Sign in button".into()),
            clickable: true,
            enabled: true,
            focusable: true,
            visible: true,
            bounds: Rect {
                left: 100,
                top: 800,
                right: 980,
                bottom: 920,
            },
            ..Default::default()
        };
        let root = UiNode {
            class: Some("android.widget.FrameLayout".into()),
            package: Some("com.example.app".into()),
            enabled: true,
            visible: true,
            bounds: Rect {
                left: 0,
                top: 0,
                right: 1080,
                bottom: 2400,
            },
            children: vec![button],
            ..Default::default()
        };
        Ok(UiHierarchy {
            package: Some("com.example.app".into()),
            activity: Some("com.example.app/.MainActivity".into()),
            nodes: vec![root],
            captured_at_ms: 1234,
            compressed,
        })
    }

    async fn screenshot(
        &self,
        id: &InstanceId,
        request: ScreenshotRequest,
    ) -> AemuResult<Screenshot> {
        self.ensure(id)?;
        let (w, h) = {
            let st = self.state.lock().unwrap();
            let inst = &st.instances[id.as_str()];
            let scale = match request.max_dim {
                Some(m) if m < inst.display_width.max(inst.display_height) => {
                    m as f32 / inst.display_width.max(inst.display_height) as f32
                }
                _ => 1.0,
            };
            (
                (inst.display_width as f32 * scale).round() as u32,
                (inst.display_height as f32 * scale).round() as u32,
            )
        };
        let data: &[u8] = match request.format {
            ImageFormat::Png => b"\x89PNG\r\n\x1a\nfake-png-payload",
            ImageFormat::Jpeg => b"\xff\xd8fake-jpeg-payload\xff\xd9",
        };
        Ok(Screenshot {
            width: w,
            height: h,
            format: request.format,
            captured_at_ms: 1_700_000_000_000,
            data: data.to_vec(),
        })
    }

    async fn read_logs(&self, id: &InstanceId, query: LogQuery) -> AemuResult<LogResult> {
        self.ensure(id)?;
        let st = self.state.lock().unwrap();
        let mut entries: Vec<LogEntry> = st
            .logs
            .iter()
            .filter(|e| query.tags.is_empty() || query.tags.iter().any(|t| t == &e.tag))
            .cloned()
            .collect();
        let take = query.lines.max(1) as usize;
        let truncated = entries.len() > take;
        entries.truncate(take);
        Ok(LogResult { entries, truncated })
    }

    async fn clear_logs(&self, id: &InstanceId) -> AemuResult<()> {
        self.ensure(id)?;
        let mut st = self.state.lock().unwrap();
        st.logs.clear();
        st.cleared_logs += 1;
        Ok(())
    }

    async fn observe_failures(
        &self,
        id: &InstanceId,
        since: Option<String>,
        clear: bool,
    ) -> AemuResult<Vec<FailureEvent>> {
        self.ensure(id)?;
        let _ = since;
        let mut st = self.state.lock().unwrap();
        let out = st.failures.clone();
        if clear {
            st.failures.clear();
        }
        Ok(out)
    }

    async fn wait_for(&self, id: &InstanceId, request: WaitRequest) -> AemuResult<WaitResult> {
        self.ensure(id)?;
        let (satisfied, detail) = match &request.condition {
            WaitCondition::UiTextContains { text } if text == "never" => {
                (false, "text not found".to_string())
            }
            WaitCondition::BootCompleted => {
                let booted = self.state.lock().unwrap().instances[id.as_str()].booted;
                (
                    booted,
                    if booted {
                        "boot completed".into()
                    } else {
                        "still booting".into()
                    },
                )
            }
            other => (
                true,
                format!(
                    "satisfied: {}",
                    serde_json::to_string(other).unwrap_or_default()
                ),
            ),
        };
        Ok(WaitResult {
            satisfied,
            waited_ms: 5,
            detail,
            matched_node: None,
            hierarchy: None,
        })
    }

    async fn metrics(&self, id: &InstanceId) -> AemuResult<InstanceMetrics> {
        self.ensure(id)?;
        let snapshots = {
            let st = self.state.lock().unwrap();
            st.snapshots
                .keys()
                .filter(|(iid, _)| iid == id.as_str())
                .count()
        };
        Ok(InstanceMetrics {
            instance_id: id.clone(),
            uptime_ms: 1234,
            boot_ms: Some(1200),
            rss_bytes: Some(64 * 1024 * 1024),
            cpu_percent: Some(3.5),
            snapshots,
            host_cpus: 8,
            host_memory_bytes: 16 * 1024 * 1024 * 1024,
        })
    }

    async fn tap(&self, id: &InstanceId, request: TapRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .taps
            .push((id.to_string(), request));
        Ok(())
    }

    async fn swipe(&self, id: &InstanceId, request: SwipeRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .swipes
            .push((id.to_string(), request));
        Ok(())
    }

    async fn long_press(&self, id: &InstanceId, request: LongPressRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .long_presses
            .push((id.to_string(), request));
        Ok(())
    }

    async fn drag(&self, id: &InstanceId, request: DragRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .drags
            .push((id.to_string(), request));
        Ok(())
    }

    async fn type_text(&self, id: &InstanceId, request: TypeTextRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .typed
            .push((id.to_string(), request));
        Ok(())
    }

    async fn key_event(&self, id: &InstanceId, request: KeyRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .keys
            .push((id.to_string(), request));
        Ok(())
    }

    async fn multi_touch(&self, id: &InstanceId, request: MultiTouchRequest) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .multi_touches
            .push((id.to_string(), request));
        Ok(())
    }

    async fn shell(&self, id: &InstanceId, request: ShellRequest) -> AemuResult<ShellResult> {
        self.ensure(id)?;
        let failed = request.command.contains("fail");
        self.state
            .lock()
            .unwrap()
            .records
            .shells
            .push((id.to_string(), request.clone()));
        Ok(ShellResult {
            stdout: if failed {
                String::new()
            } else {
                format!("ok:{}\n", request.command)
            },
            stderr: if failed {
                "boom\n".into()
            } else {
                String::new()
            },
            exit_code: if failed { 1 } else { 0 },
            duration_ms: 7,
            truncated: false,
        })
    }

    async fn push_file(&self, id: &InstanceId, request: PushFileRequest) -> AemuResult<FileInfo> {
        self.ensure(id)?;
        let info = FileInfo {
            path: request.remote_path.clone(),
            size: request.data.len() as u64,
            mode: request.mode,
            sha256: Some(format!("fake-sha-{}", request.data.len())),
        };
        let mut st = self.state.lock().unwrap();
        st.files
            .insert(request.remote_path.clone(), request.data.clone());
        st.records.pushed.push((id.to_string(), request));
        Ok(info)
    }

    async fn pull_file(
        &self,
        id: &InstanceId,
        request: PullFileRequest,
    ) -> AemuResult<FileContent> {
        self.ensure(id)?;
        let st = self.state.lock().unwrap();
        let Some(data) = st.files.get(&request.remote_path) else {
            return Err(AemuError::NotFound(format!("file {}", request.remote_path)));
        };
        let full = data.len() as u64;
        let take = (request.max_bytes as usize).min(data.len());
        Ok(FileContent {
            path: request.remote_path.clone(),
            size: full,
            truncated: take < data.len(),
            sha256: format!("fake-sha-{full}"),
            data: data[..take].to_vec(),
        })
    }

    async fn set_location(&self, id: &InstanceId, location: Location) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .locations
            .push((id.to_string(), location));
        Ok(())
    }

    async fn set_sensor(&self, id: &InstanceId, sensor: SensorOverride) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .sensors
            .push((id.to_string(), sensor));
        Ok(())
    }

    async fn set_battery(&self, id: &InstanceId, state: BatteryState) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .batteries
            .push((id.to_string(), state));
        Ok(())
    }

    async fn set_network(&self, id: &InstanceId, conditions: NetworkConditions) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .networks
            .push((id.to_string(), conditions));
        Ok(())
    }

    async fn reset_network(&self, id: &InstanceId) -> AemuResult<()> {
        self.ensure(id)?;
        self.state
            .lock()
            .unwrap()
            .records
            .network_resets
            .push(id.to_string());
        Ok(())
    }
}
