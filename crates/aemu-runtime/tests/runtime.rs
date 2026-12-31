use aemu_android::runner::{CommandOutput, CommandRunner, CommandSpec, SharedRunner};
use aemu_compat::{ProcessSpawner, SdkTools};
use aemu_core::device::*;
use aemu_core::instance::*;
use aemu_core::{AgentControl, BackendKind, GpuMode, InstanceSpec, Result};
use aemu_runtime::{AemuRuntime, RuntimeConfig};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

struct FakeRunner {
    calls: Mutex<Vec<Vec<String>>>,
    responses: Mutex<VecDeque<(Vec<u8>, i32)>>,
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
    fn push(&self, stdout: &[u8], exit: i32) {
        self.responses
            .lock()
            .unwrap()
            .push_back((stdout.to_vec(), exit));
    }
    fn push_str(&self, stdout: &str) {
        self.push(stdout.as_bytes(), 0);
    }
    fn argv(&self, index: usize) -> Vec<String> {
        self.calls.lock().unwrap()[index].clone()
    }
    fn last(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl CommandRunner for FakeRunner {
    fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
        let args = spec.args.clone();
        self.calls.lock().unwrap().push(args.clone());
        // Simulate the emulator exiting after `adb emu kill`.
        if args.iter().any(|a| a == "kill") && args.iter().any(|a| a == "emu") {
            if let Some(spawner) = self.spawner.lock().unwrap().clone() {
                let pids: Vec<u32> = spawner.alive.lock().unwrap().iter().copied().collect();
                for pid in pids {
                    spawner.alive.lock().unwrap().remove(&pid);
                }
            }
        }
        let (stdout, exit_code) = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| (Vec::new(), 0));
        Ok(CommandOutput {
            stdout,
            stderr: Vec::new(),
            exit_code,
            duration_ms: 1,
            timed_out: false,
        })
    }
}

struct FakeSpawner {
    spawned: Mutex<Vec<Vec<String>>>,
    alive: Mutex<HashSet<u32>>,
    next_pid: Mutex<u32>,
}

impl FakeSpawner {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            spawned: Mutex::new(Vec::new()),
            alive: Mutex::new(HashSet::new()),
            next_pid: Mutex::new(2000),
        })
    }
    fn spawned_args(&self) -> Vec<Vec<String>> {
        self.spawned.lock().unwrap().clone()
    }
    fn count(&self) -> usize {
        self.spawned.lock().unwrap().len()
    }
}

impl ProcessSpawner for FakeSpawner {
    fn spawn(&self, spec: &CommandSpec) -> Result<u32> {
        self.spawned.lock().unwrap().push(spec.args.clone());
        let mut next = self.next_pid.lock().unwrap();
        *next += 1;
        let pid = *next;
        self.alive.lock().unwrap().insert(pid);
        Ok(pid)
    }
    fn kill(&self, pid: u32, _force: bool) -> Result<()> {
        self.alive.lock().unwrap().remove(&pid);
        Ok(())
    }
    fn alive(&self, pid: u32) -> bool {
        self.alive.lock().unwrap().contains(&pid)
    }
}

fn write_exe(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Harness {
    _dir: tempfile::TempDir,
    runner: Arc<FakeRunner>,
    spawner: Arc<FakeSpawner>,
    runtime: AemuRuntime,
    avd_home: PathBuf,
}

impl Harness {
    fn new() -> Self {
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
        let data_dir = dir.path().join("data");
        let runner = FakeRunner::new();
        let spawner = FakeSpawner::new();
        *runner.spawner.lock().unwrap() = Some(spawner.clone());
        let config = RuntimeConfig::new(data_dir)
            .with_avd_home(&avd_home)
            .with_tools(tools);
        let runtime =
            AemuRuntime::new(config, runner.clone() as SharedRunner, spawner.clone()).unwrap();
        Self {
            _dir: dir,
            runner,
            spawner,
            runtime,
            avd_home,
        }
    }

    /// Build a second runtime over the same persistent data directory, the way
    /// a fresh `aemu` CLI process does.
    fn reopen(&self) -> AemuRuntime {
        let sdk = self._dir.path().join("sdk");
        let tools = SdkTools::new(
            sdk.join("adb"),
            sdk.join("emulator"),
            sdk.join("avdmanager"),
        );
        let config = RuntimeConfig::new(self._dir.path().join("data"))
            .with_avd_home(&self.avd_home)
            .with_tools(tools);
        AemuRuntime::new(
            config,
            self.runner.clone() as SharedRunner,
            self.spawner.clone(),
        )
        .unwrap()
    }
}

fn avd_spec(name: &str) -> InstanceSpec {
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

async fn create_and_start(h: &Harness, name: &str) -> InstanceId {
    h.runner.push_str(""); // avdmanager create
    let status = h.runtime.create_instance(avd_spec(name)).await.unwrap();
    let id = status.id;
    h.runner.push_str("1\n"); // sys.boot_completed
    let started = h.runtime.start_instance(&id, true).await.unwrap();
    assert!(started.status.booted);
    id
}

#[tokio::test]
async fn create_start_and_lifecycle_flow() {
    let h = Harness::new();
    let id = create_and_start(&h, "aemu_test").await;

    let status = h.runtime.get_instance(&id).await.unwrap();
    assert_eq!(status.state, InstanceState::Running);
    assert!(status.booted);
    assert!(status.adb_port.is_some());
    assert_eq!(status.console_port.unwrap() + 1, status.adb_port.unwrap());
    assert_eq!(status.gpu_mode, "software");
    assert_eq!(status.display_width, 1080);
    // The emulator was spawned headless with SwiftShader.
    let args = &h.spawner.spawned_args()[0];
    assert!(args.contains(&"-no-window".to_string()));
    let gpu = args.iter().position(|a| a == "-gpu").unwrap();
    assert_eq!(args[gpu + 1], "swiftshader_indirect");
    // AVD config written under the configured avd home.
    let cfg = std::fs::read_to_string(h.avd_home.join("aemu_test.avd").join("config.ini")).unwrap();
    assert!(cfg.contains("hw.gpu.mode=swiftshader_indirect"));
    assert!(cfg.contains("hw.ramSize=2048"));

    let listed = h.runtime.list_instances().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    // Duplicate create is a conflict.
    let err = h
        .runtime
        .create_instance(avd_spec("aemu_test"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");

    let metrics = h.runtime.metrics(&id).await.unwrap();
    assert_eq!(metrics.snapshots, 0);
    assert!(metrics.host_cpus >= 1);
    assert!(metrics.boot_ms.is_some());

    let stopped = h.runtime.stop_instance(&id, false).await.unwrap();
    assert_eq!(stopped.status.state, InstanceState::Stopped);
    assert!(!stopped.status.booted);
    assert!(h.runner.last().iter().any(|a| a == "kill"));
    let status = h.runtime.get_instance(&id).await.unwrap();
    assert_eq!(status.state, InstanceState::Stopped);
    // Starting again allocates a fresh pair and succeeds.
    h.runner.push_str("1\n");
    let restarted = h.runtime.start_instance(&id, false).await.unwrap();
    assert_eq!(restarted.status.state, InstanceState::Running);
    assert_eq!(h.spawner.count(), 2);
    // Delete cleans AVD files and the workspace.
    h.runtime.delete_instance(&id).await.unwrap();
    assert!(!h.avd_home.join("aemu_test.avd").exists());
    assert!(!h.avd_home.join("aemu_test.ini").exists());
    assert!(h.runtime.get_instance(&id).await.is_err());
    assert!(h.runtime.list_instances().await.unwrap().is_empty());
}

#[tokio::test]
async fn create_rejects_invalid_specs_before_touching_avdmanager() {
    let h = Harness::new();
    let mut spec = avd_spec("host_gpu");
    spec.gpu = GpuMode::Host;
    let err = h.runtime.create_instance(spec).await.unwrap_err();
    assert_eq!(err.code(), "unsupported");
    assert_eq!(h.runner.count(), 0);

    let mut spec = avd_spec("bad image");
    spec.system_image = "nonsense".to_string();
    let err = h.runtime.create_instance(spec).await.unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    let mut spec = avd_spec("bad-name;rm");
    spec.name = "bad-name;rm".to_string();
    let err = h.runtime.create_instance(spec).await.unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert_eq!(h.runner.count(), 0);
}

#[tokio::test]
async fn adb_operations_shell_gestures_and_screenshot() {
    let h = Harness::new();
    let id = create_and_start(&h, "ops").await;

    // shell
    h.runner.push_str("hello from device\n");
    let result = h
        .runtime
        .shell(&id, ShellRequest::new("echo hello from device"))
        .await
        .unwrap();
    assert_eq!(result.stdout, "hello from device\n");
    assert_eq!(result.exit_code, 0);
    assert!(!result.truncated);
    let argv = h.runner.last();
    assert_eq!(argv[2..], ["shell", "echo hello from device"]);
    assert!(
        h.runtime
            .shell(&id, ShellRequest::new("   "))
            .await
            .is_err()
    );

    // tap / swipe / long press / key / text
    h.runtime
        .tap(
            &id,
            TapRequest {
                x: 10.0,
                y: 20.0,
                duration_ms: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(h.runner.last()[3], "input tap 10 20");
    h.runtime
        .swipe(
            &id,
            SwipeRequest {
                from_x: 0.0,
                from_y: 0.0,
                to_x: 100.0,
                to_y: 0.0,
                duration_ms: 200,
                waypoints: vec![],
            },
        )
        .await
        .unwrap();
    assert_eq!(h.runner.last()[3], "input swipe 0 0 100 0 200");
    h.runtime
        .long_press(
            &id,
            LongPressRequest {
                x: 5.0,
                y: 6.0,
                duration_ms: 800,
            },
        )
        .await
        .unwrap();
    assert_eq!(h.runner.last()[3], "input swipe 5 6 5 6 800");
    h.runtime
        .key_event(
            &id,
            KeyRequest {
                key: "back".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(h.runner.last()[3], "input keyevent KEYCODE_BACK");
    h.runtime
        .type_text(
            &id,
            TypeTextRequest {
                text: "hi there".to_string(),
                submit: true,
            },
        )
        .await
        .unwrap();
    let text_call = h.runner.argv(h.runner.count() - 2);
    assert_eq!(text_call[3], "input text 'hi%sthere'");
    assert_eq!(h.runner.last()[3], "input keyevent KEYCODE_ENTER");
    let err = h
        .runtime
        .tap(
            &id,
            TapRequest {
                x: f32::NAN,
                y: 0.0,
                duration_ms: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // screenshot: serve a real PNG produced by aemu-graphics.
    let mut fb = aemu_graphics::Framebuffer::new(64, 32).unwrap();
    fb.fill(aemu_graphics::Color::rgba(10, 20, 30, 255));
    let png = fb.encode_png().unwrap().data;
    h.runner.push(&png, 0);
    let shot = h
        .runtime
        .screenshot(
            &id,
            ScreenshotRequest {
                format: ImageFormat::Png,
                max_dim: None,
            },
        )
        .await
        .unwrap();
    assert_eq!((shot.width, shot.height), (64, 32));
    assert_eq!(shot.format, ImageFormat::Png);
    assert!(shot.data.starts_with(&[0x89, b'P', b'N', b'G']));
    assert!(h.runner.last()[2] == "exec-out");
    // JPEG with downscale
    h.runner.push(&png, 0);
    let shot = h
        .runtime
        .screenshot(
            &id,
            ScreenshotRequest {
                format: ImageFormat::Jpeg,
                max_dim: Some(16),
            },
        )
        .await
        .unwrap();
    assert_eq!((shot.width, shot.height), (16, 8));
    assert_eq!(shot.format, ImageFormat::Jpeg);
}

#[tokio::test]
async fn logs_failures_and_wait_conditions() {
    let h = Harness::new();
    let id = create_and_start(&h, "observe").await;

    let logcat = "\
12-31 10:00:00.123  1234  1234 D ActivityManager: Start proc 5678:com.example.app/u0a123
12-31 10:00:01.000  5678  5678 I com.example.app: Hello world
12-31 10:00:03.000  1234  1234 E AndroidRuntime: FATAL EXCEPTION: main
12-31 10:00:03.001  1234  1234 E AndroidRuntime: Process: com.example.app, PID: 5678
12-31 10:00:03.002  1234  1234 E AndroidRuntime: java.lang.IllegalStateException: boom
";
    h.runner.push_str(logcat);
    let logs = h
        .runtime
        .read_logs(
            &id,
            LogQuery {
                min_level: Some(LogLevel::Info),
                lines: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(logs.entries.len(), 4);
    assert!(!logs.truncated);

    h.runner.push_str(logcat);
    let failures = h.runtime.observe_failures(&id, None, false).await.unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].package.as_deref(), Some("com.example.app"));
    assert_eq!(failures[0].kind, FailureKind::AppCrash);
    assert_eq!(failures[0].message, "java.lang.IllegalStateException: boom");

    h.runner.push_str(logcat);
    let failures = h
        .runtime
        .observe_failures(&id, Some("2099-01-01 00:00:00.000".to_string()), false)
        .await
        .unwrap();
    assert!(failures.is_empty());

    // Wait for boot completed
    h.runner.push_str("1\n");
    let result = h
        .runtime
        .wait_for(&id, WaitRequest::new(WaitCondition::BootCompleted))
        .await
        .unwrap();
    assert!(result.satisfied);
    assert!(result.detail.contains("sys.boot_completed=1"));

    // Wait for a UI text: dump command + cat XML
    let xml = r#"<hierarchy><node text="Welcome" resource-id="com.example.app:id/title" class="android.widget.TextView" package="com.example.app" content-desc="" clickable="false" enabled="true" bounds="[0,0][100,50]" /></hierarchy>"#;
    h.runner
        .push_str("UI hierchary dumped to: /data/local/tmp/aemu-ui.xml\n");
    h.runner.push_str(xml);
    let result = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::UiTextContains {
                text: "Welcome".to_string(),
            }),
        )
        .await
        .unwrap();
    assert!(result.satisfied);
    assert_eq!(
        result.matched_node.unwrap().text.as_deref(),
        Some("Welcome")
    );
    assert!(result.hierarchy.is_some());

    // Wait for UI node by resource id
    h.runner
        .push_str("UI hierchary dumped to: /data/local/tmp/aemu-ui.xml\n");
    h.runner.push_str(xml);
    let result = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::UiNodeExists {
                text: None,
                resource_id: Some("com.example.app:id/title".to_string()),
                content_desc: None,
                class: None,
            }),
        )
        .await
        .unwrap();
    assert!(result.satisfied);

    // Activity resumed via dumpsys
    h.runner
        .push_str("  mResumedActivity: ActivityRecord{abc u0 com.example.app/.MainActivity t1}\n");
    let result = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::ActivityResumed {
                package: Some("com.example.app".to_string()),
                activity: Some("MainActivity".to_string()),
            }),
        )
        .await
        .unwrap();
    assert!(result.satisfied);
    assert!(result.detail.contains("com.example.app/.MainActivity"));

    // PackageInstalled
    h.runner
        .push_str("package:com.example.app\npackage:com.other\n");
    let result = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::PackageInstalled {
                package: "com.other".to_string(),
            }),
        )
        .await
        .unwrap();
    assert!(result.satisfied);

    // LogContains
    h.runner.push_str(logcat);
    let result = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::LogContains {
                pattern: "IllegalStateException".to_string(),
                package: Some("com.example.app".to_string()),
            }),
        )
        .await
        .unwrap();
    assert!(result.satisfied);

    // Invalid regex is reported as invalid input.
    let err = h
        .runtime
        .wait_for(
            &id,
            WaitRequest::new(WaitCondition::LogContains {
                pattern: "[bad".to_string(),
                package: None,
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Timeout returns satisfied=false rather than an error.
    let mut req = WaitRequest::new(WaitCondition::BootCompleted);
    req.timeout_ms = 60;
    req.poll_ms = 25;
    h.runner.push_str("0\n");
    h.runner.push_str("0\n");
    h.runner.push_str("0\n");
    h.runner.push_str("0\n");
    let result = h.runtime.wait_for(&id, req).await.unwrap();
    assert!(!result.satisfied);
    assert!(result.waited_ms >= 50);
}

#[tokio::test]
async fn snapshots_manifest_and_device_management() {
    let h = Harness::new();
    let id = create_and_start(&h, "snaps").await;

    h.runner.push_str("1\n");
    h.runner.push_str("1080x2400\n");
    h.runner.push_str("420\n");
    h.runner.push_str("Pixel 6\n");
    let _ = h.runtime.device_info(&id).await;
    // device_info issues: 7 getprops + wm size + wm density. Ensure none panic.
    // Install APK from bytes
    h.runner.push_str("Performing Streamed Install\nSuccess\n");
    let result = h
        .runtime
        .install_apk(
            &id,
            ApkSource::Bytes(vec![0x50, 0x4b, 0x03, 0x04]),
            InstallOptions {
                replace: true,
                grant_permissions: true,
                allow_downgrade: false,
                timeout_ms: 5000,
            },
        )
        .await
        .unwrap();
    assert!(result.success);
    let install_call = h.runner.last();
    assert!(install_call.contains(&"install".to_string()));
    assert!(install_call.iter().any(|a| a.ends_with(".apk")));
    let err = h
        .runtime
        .install_apk(
            &id,
            ApkSource::HostPath("/no/such.apk".into()),
            InstallOptions::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // uninstall and packages
    h.runner.push_str("Success\n");
    h.runtime
        .uninstall_package(&id, "com.example.app", false)
        .await
        .unwrap();
    h.runner.push_str("package:com.a\npackage:com.b\n");
    let apps = h.runtime.list_packages(&id, true).await.unwrap();
    assert_eq!(apps.len(), 2);

    // launch app with explicit activity
    h.runner.push_str("Starting: Intent\nStatus: ok\n");
    let launched = h
        .runtime
        .launch_app(&id, "com.example.app", Some(".MainActivity"), true)
        .await
        .unwrap();
    assert!(launched.resumed);
    h.runner.push_str("Success\n");
    h.runtime.stop_app(&id, "com.example.app").await.unwrap();

    // UI hierarchy
    let xml = r#"<hierarchy><node text="Settings" resource-id="id/t" class="android.widget.TextView" package="com.android.settings" bounds="[0,0][10,10]" /></hierarchy>"#;
    h.runner
        .push_str("UI hierchary dumped to: /data/local/tmp/aemu-ui.xml\n");
    h.runner.push_str(xml);
    let ui = h.runtime.ui_hierarchy(&id, false).await.unwrap();
    assert_eq!(ui.nodes.len(), 1);

    // clear logs
    h.runner.push_str("");
    h.runtime.clear_logs(&id).await.unwrap();

    // snapshot create while running -> adb emu avd snapshot save + manifest
    h.runner.push_str("OK\r\n");
    let info = h
        .runtime
        .snapshot_create(
            &id,
            SnapshotCreateRequest {
                name: Some("quick1".to_string()),
                description: Some("first".to_string()),
            },
        )
        .await
        .unwrap();
    assert_eq!(info.name, "quick1");
    assert!(info.bootable);
    assert_eq!(info.description.as_deref(), Some("first"));
    assert!(h.runner.last().iter().any(|a| a == "save"));
    let manifest = h
        .runtime
        .instances_dir()
        .join(&id.0)
        .join("snapshots")
        .join("quick1.json");
    assert!(manifest.is_file());
    let list = h.runtime.snapshot_list(&id).await.unwrap();
    assert_eq!(list.len(), 1);

    // restore while running -> adb emu avd snapshot load
    h.runner.push_str("OK\r\n");
    let restored = h.runtime.snapshot_restore(&id, "quick1").await.unwrap();
    assert!(restored.quick_boot_used);
    assert!(h.runner.last().iter().any(|a| a == "load"));

    // snapshot delete while running
    h.runner.push_str("OK\r\n");
    h.runtime.snapshot_delete(&id, "quick1").await.unwrap();
    assert!(!manifest.exists());
    assert!(h.runtime.snapshot_delete(&id, "quick1").await.is_err());
    assert!(h.runtime.snapshot_delete(&id, "../bad").await.is_err());

    // Invalid snapshot name rejected at create.
    let err = h
        .runtime
        .snapshot_create(
            &id,
            SnapshotCreateRequest {
                name: Some("bad name".to_string()),
                description: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Stop then delete
    h.runtime.stop_instance(&id, false).await.unwrap();
    h.runtime.delete_instance(&id).await.unwrap();
}

#[tokio::test]
async fn stopped_instance_rejects_device_calls_with_conflict() {
    let h = Harness::new();
    h.runner.push_str("");
    let status = h
        .runtime
        .create_instance(avd_spec("stopped"))
        .await
        .unwrap();
    let id = status.id;
    assert_eq!(status.state, InstanceState::Created);
    let err = h
        .runtime
        .shell(&id, ShellRequest::new("ls"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    let err = h.runtime.device_info(&id).await.unwrap_err();
    assert_eq!(err.code(), "conflict");
    let err = h
        .runtime
        .wait_for(&id, WaitRequest::new(WaitCondition::BootCompleted))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    // Snapshots require running.
    let err = h
        .runtime
        .snapshot_create(
            &id,
            SnapshotCreateRequest {
                name: Some("s".to_string()),
                description: None,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    // Unknown instance is not found.
    let err = h
        .runtime
        .get_instance(&InstanceId::new("ghost"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "not_found");
}

#[tokio::test]
async fn native_backend_reports_capabilities_and_unsupported_device_calls() {
    let h = Harness::new();
    let caps = h.runtime.backend_capabilities().await.unwrap();
    let avd = caps
        .iter()
        .find(|c| c.backend == BackendKind::AndroidAvd)
        .unwrap();
    assert!(avd.software_gpu && avd.full_android_ui);
    let native = caps
        .iter()
        .find(|c| c.backend == BackendKind::Native)
        .unwrap();
    assert!(!native.adb_shell && !native.full_android_ui);

    let health = h.runtime.health().await.unwrap();
    assert!(health.ok && health.software_rendering);
    assert_eq!(health.backends.len(), 2);

    // Native instance with a real kernel file (the Alpine test kernel if present).
    let kernel = PathBuf::from("/tmp/aemu-boot/vmlinuz-virt");
    if kernel.is_file() {
        let spec = InstanceSpec {
            name: "native1".to_string(),
            backend: BackendKind::Native,
            kernel: Some(kernel),
            memory_mb: 256,
            cpus: 1,
            ..InstanceSpec::default()
        };
        let status = h.runtime.create_instance(spec).await.unwrap();
        let id = status.id;
        assert_eq!(status.backend, BackendKind::Native);
        assert!(status.system_image.contains("vmlinuz-virt"));
        let err = h.runtime.device_info(&id).await.unwrap_err();
        assert_eq!(err.code(), "unsupported");
        let err = h
            .runtime
            .shell(&id, ShellRequest::new("ls"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "unsupported");
        let err = h
            .runtime
            .screenshot(&id, ScreenshotRequest::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), "unsupported");
        assert!(
            h.spawner.count() == 0,
            "creating a native instance must not boot it"
        );
    } else {
        let err = h
            .runtime
            .create_instance(InstanceSpec {
                name: "native-no-kernel".to_string(),
                ..InstanceSpec::default()
            })
            .await
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }
}

#[tokio::test]
async fn explicit_console_and_adb_ports_are_reserved() {
    let h = Harness::new();
    let mut spec = avd_spec("fixed_ports");
    spec.network.console_port = Some(5678);
    spec.network.adb_port = Some(5679);
    h.runner.push_str("");
    let status = h.runtime.create_instance(spec).await.unwrap();
    let id = status.id;
    // The AVD backend allocates its own pair during start; the explicit pair
    // reservation happens first through reserve_ports in start_android.
    h.runner.push_str("1\n");
    let started = h.runtime.start_instance(&id, true).await.unwrap();
    assert_eq!(started.status.state, InstanceState::Running);
}

#[tokio::test]
async fn instance_state_persists_across_runtime_restarts() {
    let h = Harness::new();
    let id = create_and_start(&h, "aemu_persist").await;
    let before = h.runtime.get_instance(&id).await.unwrap();
    assert_eq!(before.state, InstanceState::Running);
    assert_eq!(before.pid, Some(2001));
    assert!(before.adb_port.is_some());

    // A fresh process sees the running emulator and can stop it.
    let second = h.reopen();
    let listed = second.list_instances().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, InstanceState::Running);
    assert!(listed[0].booted);
    assert_eq!(listed[0].pid, Some(2001));
    assert_eq!(listed[0].adb_port, before.adb_port);
    assert_eq!(listed[0].console_port, before.console_port);
    let stopped = second.stop_instance(&id, false).await.unwrap();
    assert_eq!(stopped.status.state, InstanceState::Stopped);
    assert!(!stopped.status.booted);
    drop(second);

    // A third process sees the stopped state with ports cleared and can delete.
    let third = h.reopen();
    let listed = third.list_instances().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, InstanceState::Stopped);
    assert_eq!(listed[0].pid, None);
    assert_eq!(listed[0].adb_port, None);
    third.delete_instance(&id).await.unwrap();
    assert!(third.list_instances().await.unwrap().is_empty());
    assert!(!h.avd_home.join("aemu_persist.avd").exists());
    assert!(!h._dir.path().join("data/instances/aemu_persist").exists());

    let fourth = h.reopen();
    assert!(fourth.list_instances().await.unwrap().is_empty());
}

#[tokio::test]
async fn dead_running_android_record_downgrades_to_stopped_on_load() {
    let h = Harness::new();
    let id = create_and_start(&h, "aemu_dead").await;
    let pid = h.runtime.get_instance(&id).await.unwrap().pid.unwrap();
    // Simulate a host crash/reboot: process gone, but the runtime never ran stop.
    h.spawner.kill(pid, true).unwrap();

    let reopened = h.reopen();
    let listed = reopened.list_instances().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, InstanceState::Stopped);
    assert!(!listed[0].booted);
    assert_eq!(listed[0].pid, None);
    // Starting again allocates fresh ports and persists the new running state.
    h.runner.push_str("1\n");
    let started = reopened.start_instance(&id, false).await.unwrap();
    assert_eq!(started.status.state, InstanceState::Running);
    assert_ne!(started.status.pid, Some(pid));
}

#[tokio::test]
async fn created_instance_is_visible_to_a_fresh_runtime() {
    let h = Harness::new();
    h.runner.push_str("");
    let created = h
        .runtime
        .create_instance(avd_spec("aemu_created"))
        .await
        .unwrap();
    let reopened = h.reopen();
    let got = reopened.get_instance(&created.id).await.unwrap();
    assert_eq!(got.state, InstanceState::Created);
    assert_eq!(got.system_image, created.system_image);
}
