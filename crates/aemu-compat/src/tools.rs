use aemu_core::{AemuError, Result};
use std::path::{Path, PathBuf};

/// Paths to the Android SDK command-line tools used by the compatibility
/// backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkTools {
    pub adb: PathBuf,
    pub emulator: PathBuf,
    pub avdmanager: PathBuf,
    pub sdk_root: Option<PathBuf>,
}

impl SdkTools {
    pub fn new(
        adb: impl Into<PathBuf>,
        emulator: impl Into<PathBuf>,
        avdmanager: impl Into<PathBuf>,
    ) -> Self {
        Self {
            adb: adb.into(),
            emulator: emulator.into(),
            avdmanager: avdmanager.into(),
            sdk_root: None,
        }
    }

    /// Discover tools from `ANDROID_SDK_ROOT` / `ANDROID_HOME` and `PATH`.
    ///
    /// Returns the paths even if some of them do not exist yet; callers use
    /// [`SdkTools::missing`] / [`SdkTools::is_available`] to report precisely.
    pub fn discover() -> Self {
        let sdk_root = std::env::var_os("ANDROID_SDK_ROOT")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("ANDROID_HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from);
        let find = |name: &str, sdk_rel: &[&str]| -> PathBuf {
            if let Some(root) = &sdk_root {
                for rel in sdk_rel {
                    let candidate = root.join(rel);
                    if is_executable(&candidate) {
                        return candidate;
                    }
                }
            }
            if let Some(found) = find_in_path(name) {
                return found;
            }
            // Report the conventional SDK location so diagnostics are useful.
            sdk_root
                .as_ref()
                .map(|root| root.join(sdk_rel.first().copied().unwrap_or(name)))
                .unwrap_or_else(|| PathBuf::from(name))
        };
        Self {
            adb: find("adb", &["platform-tools/adb"]),
            emulator: find("emulator", &["emulator/emulator"]),
            avdmanager: find(
                "avdmanager",
                &[
                    "cmdline-tools/latest/bin/avdmanager",
                    "cmdline-tools/bin/avdmanager",
                    "tools/bin/avdmanager",
                ],
            ),
            sdk_root,
        }
    }

    /// Tools that are missing or not executable.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if !is_executable(&self.adb) {
            missing.push("adb");
        }
        if !is_executable(&self.emulator) {
            missing.push("emulator");
        }
        if !is_executable(&self.avdmanager) {
            missing.push("avdmanager");
        }
        missing
    }

    pub fn is_available(&self) -> bool {
        self.missing().is_empty()
    }

    /// Fail with an actionable `Unavailable` error when a required tool is
    /// absent.
    pub fn require(&self) -> Result<()> {
        let missing = self.missing();
        if missing.is_empty() {
            return Ok(());
        }
        Err(AemuError::Unavailable(format!(
            "Android SDK tools missing or not executable: {} (set ANDROID_SDK_ROOT or install cmdline-tools/platform-tools/emulator)",
            missing.join(", ")
        )))
    }

    pub fn require_adb(&self) -> Result<()> {
        if is_executable(&self.adb) {
            Ok(())
        } else {
            Err(AemuError::Unavailable(format!(
                "adb not found or not executable at {}",
                self.adb.display()
            )))
        }
    }
}

/// Default AVD home (`ANDROID_AVD_HOME`, else `~/.android/avd`).
pub fn default_avd_home() -> PathBuf {
    if let Some(custom) = std::env::var_os("ANDROID_AVD_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(custom);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".android").join("avd")
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn explicit_tools_report_missing_and_available() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tool");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        // Not executable yet.
        assert!(!is_executable(&script));
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable(&script));
        let tools = SdkTools {
            adb: script.clone(),
            emulator: script.clone(),
            avdmanager: dir.path().join("absent"),
            sdk_root: None,
        };
        assert_eq!(tools.missing(), vec!["avdmanager"]);
        assert!(!tools.is_available());
        let err = tools.require().unwrap_err();
        assert_eq!(err.code(), "unavailable");
        assert!(err.to_string().contains("avdmanager"));
        assert!(tools.require_adb().is_ok());
    }

    #[test]
    fn discover_always_returns_paths() {
        let tools = SdkTools::discover();
        assert!(!tools.adb.as_os_str().is_empty());
        assert!(!tools.emulator.as_os_str().is_empty());
        assert!(!tools.avdmanager.as_os_str().is_empty());
    }
}
