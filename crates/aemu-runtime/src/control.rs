use crate::wait::{
    activity_matches, describe_path, find_node_by_fields, find_node_by_pattern,
    parse_resumed_activity,
};
use crate::{
    AemuRuntime, Entry, NATIVE_BOOT_MARKER, avd_start_options, directory_size, host_memory_bytes,
    kvm_available, launch_native, process_rss_bytes,
};
use aemu_android::adb::InstallSource;
use aemu_android::gestures;
use aemu_android::logs::parse_failures;
use aemu_compat::validate_snapshot_name;
use aemu_core::device::*;
use aemu_core::instance::*;
use aemu_core::{
    AemuError, AgentControl, BackendCapabilities, BackendKind, GpuMode, Health, InstanceSpec,
    Result,
};
use aemu_vmm::{BACKEND_NAME, DEFAULT_MEMORY_MB, NativeVm};
use async_trait::async_trait;
use chrono::{Datelike, Utc};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[async_trait]
impl AgentControl for AemuRuntime {
    async fn health(&self) -> Result<Health> {
        let backends = self
            .backend_capabilities()
            .await?
            .into_iter()
            .map(|c| aemu_core::BackendHealth {
                backend: c.backend,
                available: c.available,
                detail: c.notes,
            })
            .collect();
        let instances = self.entries.lock().unwrap_or_else(|e| e.into_inner()).len();
        Ok(Health {
            ok: true,
            version: VERSION.to_string(),
            kvm_available: kvm_available(),
            adb_available: self.config.tools.adb.exists(),
            sdk_emulator_available: self.config.tools.emulator.exists(),
            software_rendering: true,
            backends,
            data_dir: self.config.data_dir.display().to_string(),
            instances,
        })
    }

    async fn backend_capabilities(&self) -> Result<Vec<BackendCapabilities>> {
        let avd_ok = self.avd.availability().is_ok();
        let kvm_ok = kvm_available();
        Ok(vec![
            BackendCapabilities {
                backend: BackendKind::AndroidAvd,
                available: avd_ok,
                software_gpu: true,
                snapshots: true,
                adb_shell: true,
                full_android_ui: true,
                multi_instance: true,
                hardware_acceleration_optional: true,
                notes: match self.avd.availability() {
                    Ok(()) => format!(
                        "Android SDK emulator with mandatory software GPU (swiftshader_indirect); avd_home={}",
                        self.config.avd_home.display()
                    ),
                    Err(detail) => detail,
                },
            },
            BackendCapabilities {
                backend: BackendKind::Native,
                available: kvm_ok,
                software_gpu: true,
                snapshots: false,
                adb_shell: false,
                full_android_ui: false,
                multi_instance: true,
                hardware_acceleration_optional: false,
                notes: if kvm_ok {
                    format!(
                        "{BACKEND_NAME} backend: pure-Rust KVM x86_64 Linux direct boot, default {} MB RAM, serial console only (no Android userspace/GPU)",
                        DEFAULT_MEMORY_MB
                    )
                } else {
                    "/dev/kvm is not available; native backend needs hardware virtualization"
                        .to_string()
                },
            },
        ])
    }

    async fn list_instances(&self) -> Result<Vec<InstanceStatus>> {
        let mut list: Vec<InstanceStatus> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(Entry::status)
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    async fn get_instance(&self, id: &InstanceId) -> Result<InstanceStatus> {
        self.with_entry(id, Entry::status)
    }

    async fn create_instance(&self, spec: InstanceSpec) -> Result<InstanceStatus> {
        let id = self.allocate_id(&spec.name)?;
        {
            let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            if entries.contains_key(&id) {
                return Err(AemuError::Conflict(format!(
                    "instance '{id}' already exists"
                )));
            }
        }
        let mut spec = spec;
        spec.name = id.0.clone();
        let data_dir = self.instances_dir().join(sanitize_path_component(&id.0));
        std::fs::create_dir_all(&data_dir)?;
        let snapshots = self.load_snapshots(&data_dir, &id);
        let now = Utc::now();
        let entry = Entry {
            id: id.clone(),
            spec: spec.clone(),
            avd_name: id.0.clone(),
            state: InstanceState::Created,
            booted: false,
            boot_ms: None,
            console_port: None,
            adb_port: None,
            pid: None,
            data_dir,
            snapshots,
            last_error: None,
            serial_tail: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            native: None,
        };
        if spec.backend == BackendKind::AndroidAvd {
            // Provision the AVD now so configuration errors surface at create.
            match self.avd.create(&spec) {
                Ok(_) => {}
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&entry.data_dir);
                    return Err(err);
                }
            }
        } else {
            // Validate the native boot configuration without booting.
            if let Err(err) = NativeVm::from_instance_spec(&spec) {
                let _ = std::fs::remove_dir_all(&entry.data_dir);
                return Err(err);
            }
        }
        let status = entry.status();
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), entry);
        self.persist_entry(&id)?;
        Ok(status)
    }

    async fn start_instance(&self, id: &InstanceId, quick_boot: bool) -> Result<StartResult> {
        let (backend, state, snapshot_names) = self.with_entry(id, |entry| {
            (
                entry.spec.backend,
                entry.state,
                entry
                    .snapshots
                    .iter()
                    .map(|s| s.name.clone())
                    .collect::<Vec<_>>(),
            )
        })?;
        if state.is_running() {
            return Err(AemuError::Conflict(format!(
                "instance '{id}' is already running"
            )));
        }
        match backend {
            BackendKind::AndroidAvd => {
                self.start_android(id, None, quick_boot, snapshot_names)
                    .await
            }
            BackendKind::Native => self.start_native(id, quick_boot).await,
        }
    }

    async fn stop_instance(&self, id: &InstanceId, force: bool) -> Result<StopResult> {
        let backend = self.with_entry(id, |entry| entry.spec.backend)?;
        match backend {
            BackendKind::AndroidAvd => {
                self.set_state(id, InstanceState::Stopping, None);
                let name = self.with_entry(id, |e| e.avd_name.clone())?;
                match self.avd.stop(&name, force) {
                    Ok(_) => {
                        self.with_entry_mut(id, |entry| {
                            entry.pid = None;
                            entry.console_port = None;
                            entry.adb_port = None;
                            entry.booted = false;
                            entry.started_at = None;
                        })?;
                        self.set_state(id, InstanceState::Stopped, None);
                        self.persist_entry(id)?;
                        let status = self.with_entry(id, Entry::status)?;
                        Ok(StopResult {
                            status,
                            forced: force,
                        })
                    }
                    Err(err) => {
                        self.set_state(id, InstanceState::Failed, Some(err.to_string()));
                        let _ = self.persist_entry(id);
                        Err(err)
                    }
                }
            }
            BackendKind::Native => {
                self.set_state(id, InstanceState::Stopping, None);
                let handle = self
                    .entries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_mut(id)
                    .and_then(|entry| entry.native.take());
                if let Some(mut handle) = handle {
                    handle.control.request_stop();
                    let joined = handle
                        .thread
                        .take()
                        .map(|thread| thread.join().is_ok())
                        .unwrap_or(true);
                    self.with_entry_mut(id, |entry| {
                        entry.booted = false;
                        entry.started_at = None;
                        entry.pid = None;
                        entry.serial_tail = Some(truncate_tail(&handle.serial.snapshot(), 4000));
                    })?;
                    if !joined && force {
                        self.set_state(
                            id,
                            InstanceState::Failed,
                            Some("native vCPU thread did not exit cleanly".to_string()),
                        );
                        let _ = self.persist_entry(id);
                        return Err(AemuError::Backend(
                            "native vCPU thread did not exit cleanly".to_string(),
                        ));
                    }
                }
                self.set_state(id, InstanceState::Stopped, None);
                self.persist_entry(id)?;
                let status = self.with_entry(id, Entry::status)?;
                Ok(StopResult {
                    status,
                    forced: force,
                })
            }
        }
    }

    async fn delete_instance(&self, id: &InstanceId) -> Result<()> {
        let backend = self.with_entry(id, |entry| entry.spec.backend)?;
        let avd_name = self.with_entry(id, |entry| entry.avd_name.clone())?;
        let data_dir = self.with_entry(id, |entry| entry.data_dir.clone())?;
        if backend == BackendKind::AndroidAvd {
            if self.with_entry(id, |e| e.state.is_running())? {
                let _ = self.stop_instance(id, false).await;
            }
            // Remove the AVD directory and ini through the backend, tolerating
            // an AVD that was never provisioned.
            if let Err(err) = self.avd.delete(&avd_name) {
                if !matches!(err, AemuError::NotFound(_)) && !self.avd.avd_dir(&avd_name).exists() {
                    return Err(err);
                }
            }
        } else if self.with_entry(id, |e| e.state.is_running())? {
            let _ = self.stop_instance(id, true).await;
        }
        if data_dir.exists() {
            std::fs::remove_dir_all(&data_dir)?;
        }
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(())
    }

    async fn snapshot_create(
        &self,
        id: &InstanceId,
        request: SnapshotCreateRequest,
    ) -> Result<SnapshotInfo> {
        let backend = self.with_entry(id, |entry| entry.spec.backend)?;
        let state = self.with_entry(id, |entry| entry.state)?;
        if !state.is_running() {
            return Err(AemuError::Conflict(format!(
                "instance '{id}' must be running to create a snapshot"
            )));
        }
        let name = match request.name {
            Some(n) => {
                validate_snapshot_name(&n)?;
                n
            }
            None => format!("snap-{}", Utc::now().format("%Y%m%d-%H%M%S")),
        };
        let saved_bytes;
        match backend {
            BackendKind::AndroidAvd => {
                let avd_name = self.with_entry(id, |e| e.avd_name.clone())?;
                self.avd
                    .snapshot(&avd_name, aemu_compat::SnapshotOp::Save, Some(&name))?;
                let entry = self.entry_clone(id)?;
                saved_bytes = directory_size(&entry.data_dir);
            }
            BackendKind::Native => {
                // Native Phase 1 snapshots record instance metadata + serial
                // tail only; full vCPU/RAM state is not yet captured.
                let entry = self.entry_clone(id)?;
                let _ = &entry;
                let serial_tail = entry
                    .native
                    .as_ref()
                    .map(|h| truncate_tail(&h.serial.snapshot(), 8000))
                    .unwrap_or_default();
                let blob_dir = entry.data_dir.join("snapshots");
                std::fs::create_dir_all(&blob_dir)?;
                std::fs::write(blob_dir.join(format!("{name}.serial.txt")), serial_tail)?;
                saved_bytes = directory_size(&blob_dir);
                let _ = entry;
            }
        }
        let info = SnapshotInfo {
            name: name.clone(),
            instance_id: id.clone(),
            created_at: Utc::now(),
            size_bytes: saved_bytes,
            bootable: backend == BackendKind::AndroidAvd,
            description: request.description,
        };
        let entry = self.entry_clone(id)?;
        self.write_snapshot_manifest(&entry, &info)?;
        // If a manifest for the same name already exists, the new snapshot
        // replaces the old entry.
        self.with_entry_mut(id, |entry| {
            entry.snapshots.retain(|s| s.name != name);
            entry.snapshots.push(info.clone());
            entry.snapshots.sort_by(|a, b| a.name.cmp(&b.name));
        })?;
        Ok(info)
    }

    async fn snapshot_list(&self, id: &InstanceId) -> Result<Vec<SnapshotInfo>> {
        self.with_entry(id, |entry| entry.snapshots.clone())
    }

    async fn snapshot_restore(&self, id: &InstanceId, name: &str) -> Result<StartResult> {
        validate_snapshot_name(name)?;
        let (backend, state, exists) = self.with_entry(id, |entry| {
            (
                entry.spec.backend,
                entry.state,
                entry.snapshots.iter().any(|s| s.name == name),
            )
        })?;
        if !exists {
            return Err(AemuError::NotFound(format!(
                "snapshot '{name}' does not exist for instance '{id}'"
            )));
        }
        match backend {
            BackendKind::AndroidAvd => {
                if state.is_running() {
                    // Load through the running emulator console.
                    let avd_name = self.with_entry(id, |e| e.avd_name.clone())?;
                    self.avd
                        .snapshot(&avd_name, aemu_compat::SnapshotOp::Load, Some(name))?;
                    self.with_entry_mut(id, |entry| {
                        entry.booted = true;
                        entry.last_error = None;
                    })?;
                    let status = self.with_entry(id, Entry::status)?;
                    Ok(StartResult {
                        status,
                        quick_boot_used: true,
                        boot_ms: Some(0),
                        console_tail: None,
                    })
                } else {
                    self.start_android(id, Some(name.to_string()), true, Vec::new())
                        .await
                }
            }
            BackendKind::Native => Err(AemuError::Unsupported(
                "native snapshots are metadata-only in Phase 1 and cannot be restored".to_string(),
            )),
        }
    }

    async fn snapshot_delete(&self, id: &InstanceId, name: &str) -> Result<()> {
        validate_snapshot_name(name)?;
        let (backend, exists, state) = self.with_entry(id, |entry| {
            (
                entry.spec.backend,
                entry.snapshots.iter().any(|s| s.name == name),
                entry.state,
            )
        })?;
        if !exists {
            return Err(AemuError::NotFound(format!(
                "snapshot '{name}' does not exist for instance '{id}'"
            )));
        }
        let entry = self.entry_clone(id)?;
        match backend {
            BackendKind::AndroidAvd if state.is_running() => {
                let avd_name = self.with_entry(id, |e| e.avd_name.clone())?;
                self.avd
                    .snapshot(&avd_name, aemu_compat::SnapshotOp::Delete, Some(name))?;
            }
            _ => {}
        }
        let manifest = self.snapshots_dir(&entry).join(format!("{name}.json"));
        if manifest.exists() {
            std::fs::remove_file(manifest)?;
        }
        let serial_blob = self
            .snapshots_dir(&entry)
            .join(format!("{name}.serial.txt"));
        if serial_blob.exists() {
            std::fs::remove_file(serial_blob)?;
        }
        self.with_entry_mut(id, |entry| {
            entry.snapshots.retain(|s| s.name != name);
        })?;
        Ok(())
    }

    async fn device_info(&self, id: &InstanceId) -> Result<DeviceInfo> {
        let backend = self.with_entry(id, |entry| entry.spec.backend)?;
        if backend != BackendKind::AndroidAvd {
            return Err(native_unsupported("device_info"));
        }
        let (w, h) = self.with_entry(id, |e| (e.spec.display.width, e.spec.display.height))?;
        let adb = self.adb(id)?;
        adb.device_info(w, h)
    }

    async fn install_apk(
        &self,
        id: &InstanceId,
        apk: ApkSource,
        options: InstallOptions,
    ) -> Result<InstallResult> {
        let adb = self.adb(id)?;
        let (source, owned_path);
        match &apk {
            ApkSource::HostPath(path) => {
                if !path.is_file() {
                    return Err(AemuError::InvalidInput(format!(
                        "APK path {} does not exist or is not a file",
                        path.display()
                    )));
                }
                source = InstallSource::HostPath(path.as_path());
                owned_path = None;
            }
            ApkSource::Bytes(bytes) => {
                if bytes.is_empty() {
                    return Err(AemuError::InvalidInput("APK bytes are empty".to_string()));
                }
                // Persist under the instance workspace so the temp file is
                // cleaned up even if the process dies.
                let entry = self.entry_clone(id)?;
                let dir = entry.data_dir.join("tmp");
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("upload-{}.apk", Utc::now().timestamp_millis()));
                std::fs::write(&path, bytes)?;
                owned_path = Some(path.clone());
                source = InstallSource::HostPath(owned_path.as_ref().unwrap().as_path());
            }
        }
        let result = adb.install_apk(&source, &options);
        if let Some(path) = owned_path {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    async fn uninstall_package(
        &self,
        id: &InstanceId,
        package: &str,
        keep_data: bool,
    ) -> Result<()> {
        let adb = self.adb(id)?;
        adb.uninstall_package(package, keep_data)
    }

    async fn list_packages(&self, id: &InstanceId, third_party_only: bool) -> Result<Vec<AppInfo>> {
        let adb = self.adb(id)?;
        adb.list_packages(third_party_only)
    }

    async fn launch_app(
        &self,
        id: &InstanceId,
        package: &str,
        activity: Option<&str>,
        wait: bool,
    ) -> Result<AppLaunchResult> {
        let adb = self.adb(id)?;
        adb.launch_app(package, activity, wait)
    }

    async fn stop_app(&self, id: &InstanceId, package: &str) -> Result<()> {
        let adb = self.adb(id)?;
        adb.stop_app(package)
    }

    async fn ui_hierarchy(&self, id: &InstanceId, compressed: bool) -> Result<UiHierarchy> {
        let adb = self.adb(id)?;
        adb.dump_ui(now_ms(), compressed)
    }

    async fn screenshot(&self, id: &InstanceId, request: ScreenshotRequest) -> Result<Screenshot> {
        let backend = self.with_entry(id, |entry| entry.spec.backend)?;
        if backend != BackendKind::AndroidAvd {
            return Err(native_unsupported("screenshot"));
        }
        let adb = self.adb(id)?;
        let png = adb.screenshot_png()?;
        let framebuffer = aemu_graphics::decode_png(&png)
            .map_err(|err| AemuError::Backend(format!("cannot decode device screenshot: {err}")))?;
        framebuffer
            .to_screenshot(request.format, request.max_dim, now_ms())
            .map_err(|err| AemuError::Backend(format!("cannot encode screenshot: {err}")))
    }

    async fn read_logs(&self, id: &InstanceId, query: LogQuery) -> Result<LogResult> {
        let adb = self.adb(id)?;
        adb.read_logs(&query)
    }

    async fn clear_logs(&self, id: &InstanceId) -> Result<()> {
        let adb = self.adb(id)?;
        adb.clear_logs()
    }

    async fn observe_failures(
        &self,
        id: &InstanceId,
        since: Option<String>,
        clear: bool,
    ) -> Result<Vec<FailureEvent>> {
        let adb = self.adb(id)?;
        let raw = adb.shell_argv(
            &[
                "logcat".to_string(),
                "-d".to_string(),
                "-v".to_string(),
                "threadtime".to_string(),
                "-t".to_string(),
                "5000".to_string(),
            ],
            20_000,
        )?;
        let since_time = match &since {
            Some(raw) => Some(parse_since(raw)?),
            None => None,
        };
        let now = Utc::now().naive_utc();
        let mut events = parse_failures(&raw.stdout);
        if let Some(since_time) = since_time {
            events.retain(|e| {
                e.timestamp
                    .as_deref()
                    .and_then(|ts| parse_event_time(ts, now))
                    .is_some_and(|t| t >= since_time)
            });
        }
        if clear {
            adb.clear_logs()?;
        }
        Ok(events)
    }

    async fn wait_for(&self, id: &InstanceId, request: WaitRequest) -> Result<WaitResult> {
        // Validate the instance up front so waits on missing/stopped
        // instances fail fast rather than timing out.
        let (state, backend) = self.with_entry(id, |e| (e.state, e.spec.backend))?;
        if !state.is_running() {
            return Err(AemuError::Conflict(format!(
                "instance '{id}' is not running"
            )));
        }
        let started = Instant::now();
        let deadline = started + Duration::from_millis(request.timeout_ms.max(1));
        let poll = Duration::from_millis(request.poll_ms.clamp(25, 5_000));
        let mut detail = String::from("condition not met before timeout");
        loop {
            match self
                .check_wait_condition(id, backend, &request.condition)
                .await
            {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => {}
                Err(err) => return Err(err),
            }
            if Instant::now() >= deadline {
                detail = format!("{detail} after {} ms", started.elapsed().as_millis());
                return Ok(WaitResult {
                    satisfied: false,
                    waited_ms: started.elapsed().as_millis() as u64,
                    detail,
                    matched_node: None,
                    hierarchy: None,
                });
            }
            tokio::time::sleep(poll).await;
        }
    }

    async fn metrics(&self, id: &InstanceId) -> Result<InstanceMetrics> {
        let entry = self.entry_clone(id)?;
        let uptime_ms = entry
            .started_at
            .map(|s| s.elapsed().as_millis() as u64)
            .unwrap_or(0);
        let rss_bytes = if entry.spec.backend == BackendKind::AndroidAvd {
            entry.pid.and_then(process_rss_bytes)
        } else {
            None
        };
        Ok(InstanceMetrics {
            instance_id: id.clone(),
            uptime_ms,
            boot_ms: entry.boot_ms,
            rss_bytes,
            cpu_percent: None,
            snapshots: entry.snapshots.len(),
            host_cpus: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            host_memory_bytes: host_memory_bytes(),
        })
    }

    async fn tap(&self, id: &InstanceId, request: TapRequest) -> Result<()> {
        let adb = self.adb(id)?;
        let argv = gestures::tap_argv(&request)?;
        adb.shell_ok(&argv, 10_000)?;
        Ok(())
    }

    async fn swipe(&self, id: &InstanceId, request: SwipeRequest) -> Result<()> {
        let adb = self.adb(id)?;
        for argv in gestures::swipe_argv(&request)? {
            adb.shell_ok(&argv, request.duration_ms as u64 + 10_000)?;
        }
        Ok(())
    }

    async fn long_press(&self, id: &InstanceId, request: LongPressRequest) -> Result<()> {
        let adb = self.adb(id)?;
        let argv = gestures::long_press_argv(&request)?;
        adb.shell_ok(&argv, request.duration_ms as u64 + 10_000)?;
        Ok(())
    }

    async fn drag(&self, id: &InstanceId, request: DragRequest) -> Result<()> {
        let adb = self.adb(id)?;
        for argv in gestures::drag_argv(&request)? {
            adb.shell_ok(&argv, request.duration_ms as u64 + 10_000)?;
            if let Some(hold) = Some(request.hold_ms).filter(|ms| *ms > 0) {
                tokio::time::sleep(Duration::from_millis(hold as u64)).await;
            }
        }
        Ok(())
    }

    async fn type_text(&self, id: &InstanceId, request: TypeTextRequest) -> Result<()> {
        let adb = self.adb(id)?;
        for argv in gestures::type_text_argv(&request)? {
            adb.shell_ok(&argv, 15_000)?;
        }
        Ok(())
    }

    async fn key_event(&self, id: &InstanceId, request: KeyRequest) -> Result<()> {
        let adb = self.adb(id)?;
        let argv = gestures::key_event_argv(&request)?;
        adb.shell_ok(&argv, 10_000)?;
        Ok(())
    }

    async fn multi_touch(&self, id: &InstanceId, request: MultiTouchRequest) -> Result<()> {
        let adb = self.adb(id)?;
        let (commands, _best_effort) = gestures::multi_touch_argv(&request)?;
        for argv in commands {
            adb.shell_ok(&argv, 15_000)?;
        }
        Ok(())
    }

    async fn shell(&self, id: &InstanceId, request: ShellRequest) -> Result<ShellResult> {
        if request.command.trim().is_empty() {
            return Err(AemuError::InvalidInput(
                "shell command must not be empty".to_string(),
            ));
        }
        if request.command.contains('\0') {
            return Err(AemuError::InvalidInput(
                "shell command must not contain NUL bytes".to_string(),
            ));
        }
        let adb = self.adb(id)?;
        adb.shell(&request.command, request.timeout_ms.max(1))
    }

    async fn push_file(&self, id: &InstanceId, request: PushFileRequest) -> Result<FileInfo> {
        let adb = self.adb(id)?;
        adb.push_file(&request)
    }

    async fn pull_file(&self, id: &InstanceId, request: PullFileRequest) -> Result<FileContent> {
        let adb = self.adb(id)?;
        adb.pull_file(&request.remote_path, request.max_bytes)
    }

    async fn set_location(&self, id: &InstanceId, location: Location) -> Result<()> {
        let mut console = self.console(id)?;
        console.geo_fix(&location)
    }

    async fn set_sensor(&self, id: &InstanceId, sensor: SensorOverride) -> Result<()> {
        let mut console = self.console(id)?;
        console.sensor(&sensor)
    }

    async fn set_battery(&self, id: &InstanceId, state: BatteryState) -> Result<()> {
        let mut console = self.console(id)?;
        console.power(&state)
    }

    async fn set_network(&self, id: &InstanceId, conditions: NetworkConditions) -> Result<()> {
        let mut console = self.console(id)?;
        console.network(&conditions)
    }

    async fn reset_network(&self, id: &InstanceId) -> Result<()> {
        let mut console = self.console(id)?;
        console.reset_network()
    }
}

impl AemuRuntime {
    fn entry_clone(&self, id: &InstanceId) -> Result<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(id)
            .map(|entry| Entry {
                id: entry.id.clone(),
                spec: entry.spec.clone(),
                avd_name: entry.avd_name.clone(),
                state: entry.state,
                booted: entry.booted,
                boot_ms: entry.boot_ms,
                console_port: entry.console_port,
                adb_port: entry.adb_port,
                pid: entry.pid,
                data_dir: entry.data_dir.clone(),
                snapshots: entry.snapshots.clone(),
                last_error: entry.last_error.clone(),
                serial_tail: entry.serial_tail.clone(),
                created_at: entry.created_at,
                updated_at: entry.updated_at,
                started_at: entry.started_at,
                native: None,
            })
            .ok_or_else(|| AemuError::NotFound(format!("instance '{id}' does not exist")))
    }

    async fn start_android(
        &self,
        id: &InstanceId,
        snapshot: Option<String>,
        quick_boot: bool,
        _existing_snapshots: Vec<String>,
    ) -> Result<StartResult> {
        let spec = self.with_entry(id, |e| e.spec.clone())?;
        if snapshot.is_none() && spec.network.console_port.is_some() {
            // Explicit port requests are honored only when both are given.
            if let (Some(c), Some(a)) = (spec.network.console_port, spec.network.adb_port) {
                self.avd.reserve_ports(c, a)?;
            }
        }
        self.set_state(id, InstanceState::Starting, None);
        let timeout = self.config.boot_timeout_ms;
        let options = avd_start_options(quick_boot, snapshot, timeout);
        let result = self.avd.start(&spec, &options);
        match result {
            Ok(started) => {
                self.with_entry_mut(id, |entry| {
                    entry.state = InstanceState::Running;
                    entry.booted = true;
                    entry.boot_ms = Some(started.boot_ms);
                    entry.console_port = started.record.console_port;
                    entry.adb_port = started.record.adb_port;
                    entry.pid = started.record.pid;
                    entry.last_error = None;
                    entry.started_at = Some(Instant::now());
                })?;
                self.persist_entry(id)?;
                let status = self.with_entry(id, Entry::status)?;
                Ok(StartResult {
                    status,
                    quick_boot_used: started.quick_boot_used,
                    boot_ms: Some(started.boot_ms),
                    console_tail: None,
                })
            }
            Err(err) => {
                self.set_state(id, InstanceState::Failed, Some(err.to_string()));
                let _ = self.persist_entry(id);
                Err(err)
            }
        }
    }

    async fn start_native(&self, id: &InstanceId, _quick_boot: bool) -> Result<StartResult> {
        let spec = self.with_entry(id, |e| e.spec.clone())?;
        if !kvm_available() {
            let err = AemuError::Unavailable(
                "native backend requires /dev/kvm (hardware virtualization is not available)"
                    .to_string(),
            );
            self.set_state(id, InstanceState::Failed, Some(err.to_string()));
            let _ = self.persist_entry(id);
            return Err(err);
        }
        self.set_state(id, InstanceState::Starting, None);
        let vm = match NativeVm::from_instance_spec(&spec) {
            Ok(vm) => vm,
            Err(err) => {
                self.set_state(id, InstanceState::Failed, Some(err.to_string()));
                let _ = self.persist_entry(id);
                return Err(err);
            }
        };
        let started = Instant::now();
        let (handle, booted) = launch_native(
            vm,
            self.config.native_timeout_ms,
            self.config.native_boot_wait_ms,
        );
        let serial_tail = Some(truncate_tail(&handle.serial.snapshot(), 4000));
        let finished = handle.control.is_finished();
        self.with_entry_mut(id, |entry| {
            entry.state = if finished {
                InstanceState::Stopped
            } else {
                InstanceState::Running
            };
            entry.booted = booted;
            entry.boot_ms = Some(started.elapsed().as_millis() as u64);
            entry.last_error = None;
            entry.started_at = Some(started);
            entry.serial_tail = serial_tail;
            entry.native = Some(handle);
        })?;
        self.persist_entry(id)?;
        let status = self.with_entry(id, Entry::status)?;
        Ok(StartResult {
            status,
            quick_boot_used: false,
            boot_ms: Some(started.elapsed().as_millis() as u64),
            console_tail: self.with_entry(id, |e| e.serial_tail.clone())?,
        })
    }

    async fn check_wait_condition(
        &self,
        id: &InstanceId,
        backend: BackendKind,
        condition: &WaitCondition,
    ) -> Result<Option<WaitResult>> {
        let elapsed = |started: Instant| started.elapsed().as_millis() as u64;
        let started = Instant::now();
        let satisfied =
            |detail: String, matched_node: Option<UiNode>, hierarchy: Option<UiHierarchy>| {
                Ok(Some(WaitResult {
                    satisfied: true,
                    waited_ms: elapsed(started),
                    detail,
                    matched_node,
                    hierarchy,
                }))
            };
        let adb = match self.adb(id) {
            Ok(adb) => adb,
            Err(_) if backend == BackendKind::Native => {
                return self.check_native_wait(id, condition).await;
            }
            Err(err) => return Err(err),
        };
        match condition {
            WaitCondition::BootCompleted => {
                let value = adb.getprop("sys.boot_completed")?;
                if value.trim() == "1" {
                    return satisfied("sys.boot_completed=1".to_string(), None, None);
                }
            }
            WaitCondition::ActivityResumed { package, activity } => {
                let out = adb.shell_argv(
                    &[
                        "dumpsys".to_string(),
                        "activity".to_string(),
                        "activities".to_string(),
                    ],
                    10_000,
                )?;
                if let Some(resumed) = parse_resumed_activity(&out.stdout) {
                    if activity_matches(&resumed, package.as_deref(), activity.as_deref()) {
                        return satisfied(
                            format!("resumed activity {}/{}", resumed.0, resumed.1),
                            None,
                            None,
                        );
                    }
                }
            }
            WaitCondition::UiTextContains { text } => {
                let hierarchy = adb.dump_ui(now_ms(), false)?;
                if let Some(node) = find_node_by_pattern(&hierarchy, text, false) {
                    let path = describe_path(&hierarchy, node);
                    return satisfied(
                        format!(
                            "found UI text containing '{text}' ({} node(s) in path)",
                            path.len()
                        ),
                        Some(node.clone()),
                        Some(hierarchy),
                    );
                }
            }
            WaitCondition::UiTextMatches { regex } => {
                if regex::Regex::new(regex).is_err() {
                    return Err(AemuError::InvalidInput(format!(
                        "invalid regular expression '{regex}'"
                    )));
                }
                let hierarchy = adb.dump_ui(now_ms(), false)?;
                if let Some(node) = find_node_by_pattern(&hierarchy, regex, true) {
                    return satisfied(
                        format!("found UI text matching /{regex}/"),
                        Some(node.clone()),
                        Some(hierarchy),
                    );
                }
            }
            WaitCondition::UiNodeExists {
                text,
                resource_id,
                content_desc,
                class,
            } => {
                let hierarchy = adb.dump_ui(now_ms(), false)?;
                if let Some(node) = find_node_by_fields(
                    &hierarchy,
                    text.as_deref(),
                    resource_id.as_deref(),
                    content_desc.as_deref(),
                    class.as_deref(),
                ) {
                    return satisfied(
                        "matching UI node exists".to_string(),
                        Some(node),
                        Some(hierarchy),
                    );
                }
            }
            WaitCondition::PackageInstalled { package } => {
                let apps = adb.list_packages(false)?;
                if apps.iter().any(|app| &app.package == package) {
                    return satisfied(format!("package {package} is installed"), None, None);
                }
            }
            WaitCondition::LogContains { pattern, package } => {
                if regex::Regex::new(pattern).is_err() {
                    return Err(AemuError::InvalidInput(format!(
                        "invalid regular expression '{pattern}'"
                    )));
                }
                let out = adb.shell_argv(
                    &[
                        "logcat".to_string(),
                        "-d".to_string(),
                        "-v".to_string(),
                        "threadtime".to_string(),
                        "-t".to_string(),
                        "2000".to_string(),
                    ],
                    15_000,
                )?;
                let re = regex::Regex::new(pattern).expect("validated above");
                let lines: Vec<&str> = out.stdout.lines().collect();
                for (index, line) in lines.iter().enumerate() {
                    if !re.is_match(line) {
                        continue;
                    }
                    // The package filter accepts the matching line itself or
                    // a nearby line (a Java crash header names the package a
                    // few lines above the exception message).
                    let package_ok = package.as_deref().is_none_or(|pkg| {
                        let start = index.saturating_sub(6);
                        let end = (index + 3).min(lines.len());
                        lines[start..end]
                            .iter()
                            .any(|l| l.contains(pkg) || l.contains(&format!("{pkg}:")))
                    });
                    if package_ok {
                        return satisfied(format!("log line matched /{pattern}/"), None, None);
                    }
                }
            }
        }
        Ok(None)
    }

    async fn check_native_wait(
        &self,
        id: &InstanceId,
        condition: &WaitCondition,
    ) -> Result<Option<WaitResult>> {
        // The native microVM exposes only its serial console in Phase 1.
        match condition {
            WaitCondition::BootCompleted => {
                let (state, booted, tail) = self.with_entry(id, |e| {
                    (
                        e.state,
                        e.booted,
                        e.native
                            .as_ref()
                            .map(|h| h.serial.snapshot())
                            .unwrap_or_default(),
                    )
                })?;
                if booted || tail.contains(NATIVE_BOOT_MARKER) {
                    return Ok(Some(WaitResult {
                        satisfied: true,
                        waited_ms: 0,
                        detail: format!("native guest printed {NATIVE_BOOT_MARKER}"),
                        matched_node: None,
                        hierarchy: None,
                    }));
                }
                if !state.is_running() {
                    return Err(AemuError::Conflict(format!(
                        "native instance '{id}' is not running"
                    )));
                }
            }
            WaitCondition::LogContains { pattern, .. } => {
                if regex::Regex::new(pattern).is_err() {
                    return Err(AemuError::InvalidInput(format!(
                        "invalid regular expression '{pattern}'"
                    )));
                }
                let tail = self.with_entry(id, |e| {
                    e.native
                        .as_ref()
                        .map(|h| h.serial.snapshot())
                        .unwrap_or_default()
                })?;
                let re = regex::Regex::new(pattern).expect("validated above");
                if re.is_match(&tail) {
                    return Ok(Some(WaitResult {
                        satisfied: true,
                        waited_ms: 0,
                        detail: format!("native serial output matched /{pattern}/"),
                        matched_node: None,
                        hierarchy: None,
                    }));
                }
            }
            _ => {
                return Err(native_unsupported("this wait condition"));
            }
        }
        Ok(None)
    }
}

/// Parse an `observe_failures` `since` filter: RFC3339 or naive
/// `%Y-%m-%dT%H:%M:%S%.f` (the format `read_logs` timestamps use).
fn parse_since(raw: &str) -> Result<chrono::NaiveDateTime> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc).naive_utc());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(raw, format) {
            return Ok(dt);
        }
    }
    Err(AemuError::InvalidInput(format!(
        "invalid 'since' timestamp '{raw}': use RFC3339 (e.g. 2026-12-31T10:00:00Z) or 2026-12-31T10:00:00.000"
    )))
}

/// Interpret a failure event timestamp. `parse_failures` keeps logcat's
/// year-less `MM-DD HH:MM:SS.mmm`; `LogEntry` timestamps are
/// `YYYY-MM-DDTHH:MM:SS.mmm`. The year for year-less stamps is inferred from
/// `now`, rolling back a year around New Year so December logs stay in the past.
fn parse_event_time(ts: &str, now: chrono::NaiveDateTime) -> Option<chrono::NaiveDateTime> {
    let ts = ts.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
        return Some(dt.with_timezone(&Utc).naive_utc());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(ts, format) {
            return Some(dt);
        }
    }
    let mut parsed = chrono::NaiveDateTime::parse_from_str(ts, "%m-%d %H:%M:%S%.f").ok()?;
    let candidate = parsed.with_year(now.year())?;
    // If the stamp lands in the future (e.g. New Year boundary), it belongs to
    // the previous year.
    let candidate = if candidate > now + chrono::Duration::hours(24) {
        candidate.with_year(now.year() - 1)?
    } else {
        candidate
    };
    parsed = candidate;
    Some(parsed)
}

fn native_unsupported(what: &str) -> AemuError {
    AemuError::Unsupported(format!(
        "{what} is not available on the native backend: Phase 1 native microVMs boot a Linux \
         kernel to a serial console without Android userspace, ADB, or a GPU"
    ))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

fn sanitize_path_component(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Convenience constructor for tests: a runtime using injected fakes.
pub fn runtime_with(
    data_dir: impl Into<std::path::PathBuf>,
    runner: aemu_android::runner::SharedRunner,
    spawner: Arc<dyn aemu_compat::ProcessSpawner>,
) -> Result<AemuRuntime> {
    AemuRuntime::new(crate::RuntimeConfig::new(data_dir), runner, spawner)
}

#[allow(dead_code)]
pub(crate) fn display_summary(spec: &InstanceSpec) -> String {
    format!(
        "{}x{}@{} gpu={}",
        spec.display.width,
        spec.display.height,
        spec.display.density_dpi,
        match spec.gpu {
            GpuMode::Software => "software",
            GpuMode::Auto => "auto",
            GpuMode::Host => "host",
        }
    )
}

/// Path helper shared with tests.
pub fn instance_workspace(data_dir: &Path, id: &InstanceId) -> std::path::PathBuf {
    data_dir
        .join("instances")
        .join(sanitize_path_component(&id.0))
}
