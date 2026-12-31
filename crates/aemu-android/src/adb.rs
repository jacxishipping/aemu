use crate::gestures::shell_join;
use crate::logs::{filter_logs, parse_logcat_threadtime};
use crate::runner::{CommandOutput, CommandSpec, SharedRunner};
use crate::ui::parse_ui_hierarchy;
use aemu_core::{
    AemuError, AppInfo, AppLaunchResult, DeviceInfo, FileContent, FileInfo, InstallOptions,
    InstallResult, LogQuery, LogResult, PushFileRequest, Result, ShellResult, UiHierarchy,
};
use std::time::{Duration, Instant};

/// Serial name Android's emulator assigns to console port `port` (`5554` ->
/// `emulator-5554`). ADB ports are console port + 1.
pub fn serial_for_port(port: u16) -> String {
    format!("emulator-{port}")
}

/// Resolve the ADB serial for an emulator console port.
pub fn serial_for_console_port(console_port: u16) -> String {
    serial_for_port(console_port)
}

/// ADB port paired with an emulator console port (console + 1).
pub fn adb_port_for_console_port(console_port: u16) -> u16 {
    console_port.saturating_add(1)
}

/// Thin, argument-safe ADB client bound to one device serial.
///
/// Every command is an argv vector passed to a [`SharedRunner`]; user values
/// never pass through a host shell. Timeouts are enforced by the runner, which
/// kills the child process.
#[derive(Clone)]
pub struct AdbClient {
    runner: SharedRunner,
    adb_path: String,
    serial: String,
}

impl AdbClient {
    pub fn new(
        runner: SharedRunner,
        adb_path: impl Into<String>,
        serial: impl Into<String>,
    ) -> Self {
        Self {
            runner,
            adb_path: adb_path.into(),
            serial: serial.into(),
        }
    }

    pub fn for_port(runner: SharedRunner, adb_path: impl Into<String>, console_port: u16) -> Self {
        Self::new(runner, adb_path, serial_for_port(console_port))
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    pub fn adb_path(&self) -> &str {
        &self.adb_path
    }

    /// Base argv prefix: `-s <serial>`. Host target flags (`-H`/`-P`) can be
    /// prepended via [`AdbClient::with_host`] when needed.
    fn base_args(&self) -> Vec<String> {
        vec!["-s".to_string(), self.serial.clone()]
    }

    /// Run adb with the given argv tail, prefixed by the bound serial.
    pub fn run_adb(&self, tail: &[String], timeout: Duration) -> Result<CommandOutput> {
        let mut args = self.base_args();
        args.extend_from_slice(tail);
        let spec = CommandSpec::new(self.adb_path.clone(), args, timeout);
        self.runner.run(&spec)
    }

    fn check(&self, output: CommandOutput) -> Result<CommandOutput> {
        if output.success() {
            Ok(output)
        } else {
            Err(AemuError::Backend(format!(
                "adb exited with code {}: {}",
                output.exit_code,
                output.stderr_string().trim()
            )))
        }
    }

    /// Run `adb shell <command string>` and return a structured result.
    pub fn shell(&self, command: &str, timeout_ms: u64) -> Result<ShellResult> {
        let tail = vec!["shell".to_string(), command.to_string()];
        let output = self.run_adb(&tail, Duration::from_millis(timeout_ms.max(1)))?;
        Ok(ShellResult {
            stdout: output.stdout_string(),
            stderr: output.stderr_string(),
            exit_code: output.exit_code,
            duration_ms: output.duration_ms,
            truncated: false,
        })
    }

    /// Run `adb shell` with separately quoted argv tokens (the device shell
    /// receives each token intact).
    pub fn shell_argv(&self, argv: &[String], timeout_ms: u64) -> Result<ShellResult> {
        let command = shell_join(argv);
        self.shell(&command, timeout_ms)
    }

    /// Run an argv command on the device and require exit code 0.
    pub fn shell_ok(&self, argv: &[String], timeout_ms: u64) -> Result<ShellResult> {
        let result = self.shell_argv(argv, timeout_ms)?;
        if result.exit_code == 0 {
            Ok(result)
        } else {
            Err(AemuError::Backend(format!(
                "device command `{}` exited {}: {}",
                argv.first().cloned().unwrap_or_default(),
                result.exit_code,
                result.stderr.trim()
            )))
        }
    }

    /// Run `adb exec-out` with argv tokens and return raw stdout bytes.
    pub fn exec_out_argv(&self, argv: &[String], timeout_ms: u64) -> Result<Vec<u8>> {
        let mut tail = vec!["exec-out".to_string()];
        tail.extend_from_slice(argv);
        let output = self.run_adb(&tail, Duration::from_millis(timeout_ms.max(1)))?;
        let output = self.check(output)?;
        Ok(output.stdout)
    }

    /// Read a system property without a shell wrapper (`adb shell getprop x`).
    pub fn getprop(&self, property: &str) -> Result<String> {
        let output = self.shell_ok(&["getprop".to_string(), property.to_string()], 5_000)?;
        Ok(output.stdout.trim().to_string())
    }

    /// Capture a PNG screenshot through `exec-out screencap -p`.
    pub fn screenshot_png(&self) -> Result<Vec<u8>> {
        let data = self.exec_out_argv(&["screencap".to_string(), "-p".to_string()], 15_000)?;
        if !data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
            return Err(AemuError::Backend(format!(
                "screencap returned {} bytes that are not a PNG",
                data.len()
            )));
        }
        Ok(data)
    }

    /// Dump the UI hierarchy via `uiautomator dump` and parse its XML.
    pub fn dump_ui(&self, captured_at_ms: u64, compressed: bool) -> Result<UiHierarchy> {
        let remote = "/data/local/tmp/aemu-ui.xml";
        let dump = self.shell_argv(
            &[
                "uiautomator".to_string(),
                "dump".to_string(),
                remote.to_string(),
            ],
            20_000,
        )?;
        if dump.exit_code != 0 || !dump.stdout.contains("dumped to") {
            return Err(AemuError::Backend(format!(
                "uiautomator dump failed (exit {}): {}",
                dump.exit_code,
                if dump.stderr.trim().is_empty() {
                    dump.stdout.trim()
                } else {
                    dump.stderr.trim()
                }
            )));
        }
        let xml = self.exec_out_argv(&["cat".to_string(), remote.to_string()], 10_000)?;
        let text = String::from_utf8_lossy(&xml);
        parse_ui_hierarchy(&text, captured_at_ms, compressed)
    }

    /// Install an APK from a host path or raw bytes.
    pub fn install_apk(
        &self,
        source: &InstallSource<'_>,
        options: &InstallOptions,
    ) -> Result<InstallResult> {
        let started = Instant::now();
        let created_temp = match source {
            InstallSource::HostPath(_) => None,
            InstallSource::Bytes(bytes) => {
                if bytes.is_empty() {
                    return Err(AemuError::InvalidInput("APK bytes are empty".to_string()));
                }
                let file = std::env::temp_dir().join(format!("aemu-install-{}.apk", uuid_like()));
                std::fs::write(&file, bytes)?;
                Some(file)
            }
        };
        let path: &std::path::Path = match source {
            InstallSource::HostPath(path) => path,
            InstallSource::Bytes(_) => created_temp.as_ref().unwrap().as_path(),
        };
        let mut tail = vec!["install".to_string()];
        if options.replace {
            tail.push("-r".to_string());
        }
        if options.grant_permissions {
            tail.push("-g".to_string());
        }
        if options.allow_downgrade {
            tail.push("-d".to_string());
        }
        tail.push(path.to_string_lossy().into_owned());
        let output = self.run_adb(&tail, Duration::from_millis(options.timeout_ms.max(1)));
        if let Some(temp) = &created_temp {
            let _ = std::fs::remove_file(temp);
        }
        let output = output?;
        let combined = format!("{}{}", output.stdout_string(), output.stderr_string());
        let success = combined.contains("Success") && output.exit_code == 0;
        let message = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
        Ok(InstallResult {
            package: None,
            version_code: None,
            success,
            message,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Uninstall a package (`-k` keeps data).
    pub fn uninstall_package(&self, package: &str, keep_data: bool) -> Result<()> {
        validate_package(package)?;
        let mut tail = vec!["uninstall".to_string()];
        if keep_data {
            tail.push("-k".to_string());
        }
        tail.push(package.to_string());
        let output = self.run_adb(&tail, Duration::from_secs(60))?;
        let combined = format!("{}{}", output.stdout_string(), output.stderr_string());
        if output.success() && combined.contains("Success") {
            Ok(())
        } else {
            Err(AemuError::Backend(format!(
                "uninstall of {package} failed: {}",
                combined.trim()
            )))
        }
    }

    /// List installed packages, optionally third-party only.
    pub fn list_packages(&self, third_party_only: bool) -> Result<Vec<AppInfo>> {
        let mut argv = vec!["pm".to_string(), "list".to_string(), "packages".to_string()];
        if third_party_only {
            argv.push("-3".to_string());
        }
        let out = self.shell_ok(&argv, 15_000)?;
        let mut seen = std::collections::BTreeSet::new();
        let mut apps = Vec::new();
        for line in out.stdout.lines() {
            let line = line.trim();
            if let Some(pkg) = line.strip_prefix("package:") {
                let pkg = pkg.trim();
                if !pkg.is_empty() && seen.insert(pkg.to_string()) {
                    apps.push(AppInfo {
                        package: pkg.to_string(),
                        activity: None,
                        pid: None,
                        version_name: None,
                        version_code: None,
                    });
                }
            }
        }
        Ok(apps)
    }

    /// Launch a package's main activity, resolving the launcher component when
    /// `activity` is omitted.
    pub fn launch_app(
        &self,
        package: &str,
        activity: Option<&str>,
        wait: bool,
    ) -> Result<AppLaunchResult> {
        validate_package(package)?;
        let component = match activity {
            Some(act) => {
                if act.contains('/') {
                    act.to_string()
                } else {
                    format!("{package}/{act}")
                }
            }
            None => self.resolve_launcher_component(package)?,
        };
        let mut argv = vec![
            "am".to_string(),
            "start".to_string(),
            "-a".to_string(),
            "android.intent.action.MAIN".to_string(),
            "-c".to_string(),
            "android.intent.category.LAUNCHER".to_string(),
        ];
        if wait {
            argv.push("-W".to_string());
        }
        argv.push("-n".to_string());
        argv.push(component.clone());
        let out = self.shell_argv(&argv, 20_000)?;
        let combined = format!("{}{}", out.stdout, out.stderr);
        let resumed = out.exit_code == 0
            && (combined.contains("Status: ok") || combined.contains("Complete"))
            && !combined.contains("Error");
        if !resumed {
            return Err(AemuError::Backend(format!(
                "am start failed for {component}: {}",
                combined.trim()
            )));
        }
        Ok(AppLaunchResult {
            package: package.to_string(),
            activity: component
                .split_once('/')
                .map(|(_, a)| a.to_string())
                .or(Some(component)),
            waited_for_activity: wait,
            resumed,
        })
    }

    fn resolve_launcher_component(&self, package: &str) -> Result<String> {
        let out = self.shell_argv(
            &[
                "cmd".to_string(),
                "package".to_string(),
                "resolve-activity".to_string(),
                "--brief".to_string(),
                package.to_string(),
            ],
            10_000,
        )?;
        if out.exit_code == 0 {
            if let Some(component) = out.stdout.lines().rev().find(|l| l.contains('/')) {
                let component = component.trim();
                if component.starts_with(package) {
                    return Ok(component.to_string());
                }
            }
        }
        // Fall back to the package's launcher category via monkey; am start
        // needs a component, so resolve with a broad intent listing.
        let listing = self.shell_argv(
            &[
                "cmd".to_string(),
                "package".to_string(),
                "query-activities".to_string(),
                "--brief".to_string(),
                "-a".to_string(),
                "android.intent.action.MAIN".to_string(),
                "-c".to_string(),
                "android.intent.category.LAUNCHER".to_string(),
                package.to_string(),
            ],
            10_000,
        )?;
        if let Some(component) = listing.stdout.lines().find(|l| l.contains('/')) {
            return Ok(component.trim().to_string());
        }
        Err(AemuError::NotFound(format!(
            "no launcher activity found for package '{package}'"
        )))
    }

    /// Force-stop a package.
    pub fn stop_app(&self, package: &str) -> Result<()> {
        validate_package(package)?;
        self.shell_ok(
            &[
                "am".to_string(),
                "force-stop".to_string(),
                package.to_string(),
            ],
            10_000,
        )?;
        Ok(())
    }

    /// Read and filter logcat.
    pub fn read_logs(&self, query: &LogQuery) -> Result<LogResult> {
        let lines = query.lines.clamp(1, 50_000);
        let out = self.shell_argv(
            &[
                "logcat".to_string(),
                "-d".to_string(),
                "-v".to_string(),
                "threadtime".to_string(),
                "-t".to_string(),
                lines.to_string(),
            ],
            20_000,
        )?;
        let entries = parse_logcat_threadtime(&out.stdout);
        Ok(filter_logs(entries, query))
    }

    /// Clear the device log buffer.
    pub fn clear_logs(&self) -> Result<()> {
        self.shell_ok(&["logcat".to_string(), "-c".to_string()], 10_000)?;
        Ok(())
    }

    /// Upload bytes to a device path via a host temp file + `adb push`.
    pub fn push_file(&self, request: &PushFileRequest) -> Result<FileInfo> {
        if request.remote_path.is_empty() || request.remote_path.starts_with('-') {
            return Err(AemuError::InvalidInput(
                "remote_path must be a non-empty path not starting with '-'".to_string(),
            ));
        }
        let temp = std::env::temp_dir().join(format!("aemu-push-{}.bin", uuid_like()));
        std::fs::write(&temp, &request.data)?;
        let result = (|| -> Result<FileInfo> {
            let output = self.run_adb(
                &[
                    "push".to_string(),
                    temp.to_string_lossy().into_owned(),
                    request.remote_path.clone(),
                ],
                Duration::from_secs(60),
            );
            let output = output?;
            let combined = format!("{}{}", output.stdout_string(), output.stderr_string());
            if !output.success() || combined.contains("error:") || !combined.contains("pushed") {
                return Err(AemuError::Backend(format!(
                    "adb push failed for {}: {}",
                    request.remote_path,
                    combined.trim()
                )));
            }
            if let Some(mode) = request.mode {
                self.shell_ok(
                    &[
                        "chmod".to_string(),
                        format!("{:o}", mode & 0o7777),
                        request.remote_path.clone(),
                    ],
                    5_000,
                )?;
            }
            Ok(FileInfo {
                path: request.remote_path.clone(),
                size: request.data.len() as u64,
                mode: request.mode,
                sha256: Some(sha256_hex(&request.data)),
            })
        })();
        let _ = std::fs::remove_file(&temp);
        result
    }

    /// Download a device file via `exec-out cat`, honoring `max_bytes`.
    pub fn pull_file(&self, remote_path: &str, max_bytes: u64) -> Result<FileContent> {
        if remote_path.is_empty() || remote_path.starts_with('-') {
            return Err(AemuError::InvalidInput(
                "remote_path must be a non-empty path not starting with '-'".to_string(),
            ));
        }
        let size_out = self.shell_argv(
            &[
                "stat".to_string(),
                "-c".to_string(),
                "%s".to_string(),
                remote_path.to_string(),
            ],
            5_000,
        );
        let full_size = match &size_out {
            Ok(out) if out.exit_code == 0 => out.stdout.trim().parse::<u64>().ok(),
            _ => None,
        };
        let data = self.exec_out_argv(&["cat".to_string(), remote_path.to_string()], 60_000)?;
        let truncated = max_bytes < data.len() as u64;
        let data: Vec<u8> = if truncated {
            data[..max_bytes as usize].to_vec()
        } else {
            data
        };
        let sha256 = if truncated {
            // Hash the full content remotely when the truncated prefix no
            // longer represents the file.
            self.shell_argv(&["sha256sum".to_string(), remote_path.to_string()], 15_000)
                .ok()
                .filter(|o| o.exit_code == 0)
                .and_then(|o| o.stdout.split_whitespace().next().map(str::to_string))
                .unwrap_or_else(|| sha256_hex(&data))
        } else {
            sha256_hex(&data)
        };
        Ok(FileContent {
            path: remote_path.to_string(),
            size: full_size.unwrap_or(data.len() as u64),
            truncated,
            sha256,
            data,
        })
    }

    /// Gather device properties, display size and boot state.
    pub fn device_info(&self, fallback_width: u32, fallback_height: u32) -> Result<DeviceInfo> {
        let opt = |prop: &str| self.getprop(prop).ok().filter(|v| !v.is_empty());
        let model = opt("ro.product.model");
        let manufacturer = opt("ro.product.manufacturer");
        let android_version = opt("ro.build.version.release");
        let sdk = opt("ro.build.version.sdk").and_then(|v| v.parse::<u32>().ok());
        let abi = opt("ro.product.cpu.abi");
        let boot_completed = self
            .getprop("sys.boot_completed")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        let density_prop = opt("ro.sf.lcd_density").and_then(|v| v.parse().ok());
        let (mut width, mut height) = (fallback_width, fallback_height);
        if let Ok(out) = self.shell_argv(
            &["wm".to_string(), "size".to_string(), "physical".to_string()],
            5_000,
        ) {
            if let Some((w, h)) = parse_wm_size(&out.stdout) {
                width = w;
                height = h;
            }
        }
        let density = self
            .shell_argv(&["wm".to_string(), "density".to_string()], 5_000)
            .ok()
            .and_then(|o| parse_last_integer(&o.stdout))
            .or(density_prop);
        Ok(DeviceInfo {
            serial: self.serial.clone(),
            model,
            manufacturer,
            android_version,
            sdk_level: sdk,
            abi,
            width,
            height,
            density_dpi: density,
            boot_completed,
        })
    }
}

/// Source for [`AdbClient::install_apk`].
#[derive(Debug, Clone)]
pub enum InstallSource<'a> {
    HostPath(&'a std::path::Path),
    Bytes(&'a [u8]),
}

fn validate_package(package: &str) -> Result<()> {
    let valid = !package.is_empty()
        && package.len() <= 200
        && package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
        && !package.starts_with('.');
    if valid {
        Ok(())
    } else {
        Err(AemuError::InvalidInput(format!(
            "invalid Android package name '{package}'"
        )))
    }
}

fn parse_wm_size(text: &str) -> Option<(u32, u32)> {
    for line in text.lines() {
        if let Some(rest) = line.split(':').nth(1) {
            let nums: Vec<&str> = rest.split('x').collect();
            if nums.len() == 2 {
                if let (Ok(w), Ok(h)) =
                    (nums[0].trim().parse::<u32>(), nums[1].trim().parse::<u32>())
                {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

fn parse_last_integer(text: &str) -> Option<u32> {
    text.split_whitespace()
        .filter_map(|tok| tok.parse::<u32>().ok())
        .next_back()
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", nanos, n)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeRunner {
        pub calls: Mutex<Vec<CommandSpec>>,
        pub responses: Mutex<VecDeque<CommandOutput>>,
    }

    impl FakeRunner {
        pub fn push(&self, stdout: &[u8], stderr: &[u8], exit_code: i32) {
            self.responses.lock().unwrap().push_back(CommandOutput {
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
                exit_code,
                duration_ms: 1,
                timed_out: false,
            });
        }

        #[allow(dead_code)]
        pub fn calls(&self) -> Vec<CommandSpec> {
            self.calls.lock().unwrap().clone()
        }

        pub fn argv(&self, index: usize) -> Vec<String> {
            let calls = self.calls.lock().unwrap();
            calls[index].args.clone()
        }

        #[allow(dead_code)]
        pub fn count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl crate::runner::CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput> {
            self.calls.lock().unwrap().push(spec.clone());
            if let Some(response) = self.responses.lock().unwrap().pop_front() {
                Ok(response)
            } else {
                Ok(CommandOutput {
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    exit_code: 0,
                    duration_ms: 1,
                    timed_out: false,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeRunner;
    use super::*;
    use std::sync::Arc;

    fn client(fake: &Arc<FakeRunner>) -> AdbClient {
        AdbClient::new(fake.clone(), "/usr/bin/adb", "emulator-5554")
    }

    #[test]
    fn serial_resolution() {
        assert_eq!(serial_for_port(5554), "emulator-5554");
        assert_eq!(serial_for_console_port(5556), "emulator-5556");
        assert_eq!(adb_port_for_console_port(5554), 5555);
    }

    #[test]
    fn argv_always_targets_bound_serial() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        adb.shell("echo hello", 1000).unwrap();
        assert_eq!(
            fake.argv(0),
            vec!["-s", "emulator-5554", "shell", "echo hello"]
        );
    }

    #[test]
    fn install_apk_builds_safe_args_and_parses_success() {
        let fake = Arc::new(FakeRunner::default());
        fake.push(b"Performing Streamed Install\nSuccess\n", b"", 0);
        let adb = client(&fake);
        let opts = InstallOptions {
            replace: true,
            grant_permissions: true,
            allow_downgrade: false,
            timeout_ms: 5000,
        };
        let result = adb
            .install_apk(
                &InstallSource::HostPath(std::path::Path::new("/tmp/a b.apk")),
                &opts,
            )
            .unwrap();
        assert!(result.success);
        assert_eq!(result.message, "Performing Streamed Install");
        let argv = fake.argv(0);
        assert_eq!(argv[..5], ["-s", "emulator-5554", "install", "-r", "-g"]);
        assert_eq!(argv[5], "/tmp/a b.apk");
        assert!(!argv.contains(&"-d".to_string()));

        fake.push(b"Failure [INSTALL_FAILED_INVALID_APK]", b"", 0);
        let result = adb
            .install_apk(
                &InstallSource::HostPath(std::path::Path::new("/tmp/b.apk")),
                &opts,
            )
            .unwrap();
        assert!(!result.success);
        assert!(result.message.contains("Failure"));
    }

    #[test]
    fn uninstall_and_list_packages() {
        let fake = Arc::new(FakeRunner::default());
        fake.push(b"Success\n", b"", 0);
        let adb = client(&fake);
        adb.uninstall_package("com.example.app", true).unwrap();
        assert_eq!(
            fake.argv(0),
            vec!["-s", "emulator-5554", "uninstall", "-k", "com.example.app"]
        );
        assert!(adb.uninstall_package("bad; rm -rf", false).is_err());

        fake.push(b"package:com.a\npackage:com.b\npackage:com.a\n", b"", 0);
        let apps = adb.list_packages(true).unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].package, "com.a");
        assert_eq!(
            fake.argv(1),
            vec!["-s", "emulator-5554", "shell", "pm list packages -3"]
        );
    }

    #[test]
    fn launch_app_resolves_component_when_missing() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        fake.push(b"priority=0 preferredOrder=0 match=0x108000 specificIndex=-1 isDefault=false\ncom.example.app/.MainActivity\n", b"", 0);
        fake.push(b"Starting: Intent { act=android.intent.action.MAIN cat=[android.intent.category.LAUNCHER] cmp=com.example.app/.MainActivity }\nStatus: ok\n", b"", 0);
        let result = adb.launch_app("com.example.app", None, true).unwrap();
        assert!(result.resumed);
        assert_eq!(result.activity.as_deref(), Some(".MainActivity"));
        assert!(result.waited_for_activity);
        let second = fake.argv(1);
        let am_start = second.last().unwrap();
        assert!(am_start.contains(" -W "), "{am_start}");
        assert!(
            am_start.contains("com.example.app/.MainActivity"),
            "{am_start}"
        );
    }

    #[test]
    fn logcat_and_ui_dump_parse() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        fake.push(
            b"12-31 10:00:00.000  1  1 I Tag: hello\n12-31 10:00:01.000  1  1 E Tag: bad\n",
            b"",
            0,
        );
        let result = adb
            .read_logs(&LogQuery {
                min_level: Some(aemu_core::LogLevel::Warn),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].message, "bad");
        let argv = fake.argv(0);
        assert_eq!(argv[2..], ["shell", "logcat -d -v threadtime -t 1"]);

        // uiautomator dump then cat
        fake.push(
            b"UI hierchary dumped to: /data/local/tmp/aemu-ui.xml\n",
            b"",
            0,
        );
        fake.push(br#"<hierarchy><node text="x" bounds="[0,0][5,5]" class="a" package="p" /></hierarchy>"#, b"", 0);
        let ui = adb.dump_ui(42, false).unwrap();
        assert_eq!(ui.nodes.len(), 1);
        assert_eq!(ui.nodes[0].text.as_deref(), Some("x"));
        assert_eq!(
            fake.argv(1),
            vec![
                "-s",
                "emulator-5554",
                "shell",
                "uiautomator dump /data/local/tmp/aemu-ui.xml"
            ]
        );
        assert_eq!(
            fake.argv(2),
            vec![
                "-s",
                "emulator-5554",
                "exec-out",
                "cat",
                "/data/local/tmp/aemu-ui.xml"
            ]
        );
    }

    #[test]
    fn screenshot_requires_png_signature() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        let png = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0];
        fake.push(&png, b"", 0);
        assert_eq!(adb.screenshot_png().unwrap(), png);
        fake.push(b"not a png", b"", 0);
        assert!(adb.screenshot_png().is_err());
    }

    #[test]
    fn pull_file_truncates_and_reports_size() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        fake.push(b"10\n", b"", 0); // stat
        fake.push(b"0123456789", b"", 0); // cat
        fake.push(
            b"012345678901234567890123456789012345678901234567890123456789abcd  /remote\n",
            b"",
            0,
        );
        let content = adb.pull_file("/remote", 4).unwrap();
        assert!(content.truncated);
        assert_eq!(content.size, 10);
        assert_eq!(content.data, b"0123");
        assert_eq!(content.sha256.len(), 64);
        assert_eq!(
            fake.argv(1),
            vec!["-s", "emulator-5554", "exec-out", "cat", "/remote"]
        );
        assert!(adb.pull_file("-rf", 10).is_err());
    }

    #[test]
    fn device_info_parses_props_and_screen_size() {
        let fake = Arc::new(FakeRunner::default());
        let adb = client(&fake);
        let values = [
            ("ro.product.model", "Pixel 6"),
            ("ro.product.manufacturer", "Google"),
            ("ro.build.version.release", "14"),
            ("ro.build.version.sdk", "34"),
            ("ro.product.cpu.abi", "x86_64"),
            ("sys.boot_completed", "1"),
            ("ro.sf.lcd_density", "420"),
        ];
        for (_, value) in values {
            fake.push(format!("{value}\n").as_bytes(), b"", 0);
        }
        fake.push(b"Physical size: 1080x2400\n", b"", 0);
        fake.push(b"Physical density: 420\n", b"", 0);
        let info = adb.device_info(100, 100).unwrap();
        assert_eq!(info.model.as_deref(), Some("Pixel 6"));
        assert_eq!(info.android_version.as_deref(), Some("14"));
        assert_eq!(info.sdk_level, Some(34));
        assert_eq!(info.width, 1080);
        assert_eq!(info.height, 2400);
        assert_eq!(info.density_dpi, Some(420));
        assert!(info.boot_completed);
        assert_eq!(info.serial, "emulator-5554");
    }

    #[test]
    fn push_file_writes_temp_and_sets_mode() {
        let fake = Arc::new(FakeRunner::default());
        fake.push(b"/tmp/x: 1 file pushed, 0 skipped. 0.1 MB/s\n", b"", 0);
        fake.push(b"", b"", 0); // chmod
        let adb = client(&fake);
        let info = adb
            .push_file(&PushFileRequest {
                remote_path: "/data/local/tmp/a.bin".to_string(),
                data: b"hello".to_vec(),
                mode: Some(0o644),
            })
            .unwrap();
        assert_eq!(info.size, 5);
        assert_eq!(info.path, "/data/local/tmp/a.bin");
        let push_argv = fake.argv(0);
        assert_eq!(push_argv[2], "push");
        assert_eq!(push_argv[4], "/data/local/tmp/a.bin");
        let chmod_argv = fake.argv(1);
        assert_eq!(chmod_argv[2], "shell");
        assert_eq!(chmod_argv[3], "chmod 644 /data/local/tmp/a.bin");
    }
}
