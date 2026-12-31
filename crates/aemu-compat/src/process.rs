use crate::tools::is_executable;
use aemu_android::runner::CommandSpec;
use aemu_core::{AemuError, Result};
use std::path::Path;
use std::process::{Command, Stdio};

/// Abstraction over detached child-process management so tests can observe
/// launches without starting a real emulator.
pub trait ProcessSpawner: Send + Sync {
    /// Start a long-running process detached from the daemon and return its PID.
    fn spawn(&self, spec: &CommandSpec) -> Result<u32>;
    /// Ask a process to exit. When `force` is true SIGKILL is used, otherwise
    /// SIGTERM (the emulator handles SIGTERM and shuts down cleanly).
    fn kill(&self, pid: u32, force: bool) -> Result<()>;
    /// True while the PID refers to a live process.
    fn alive(&self, pid: u32) -> bool;
}

/// Real spawner using `std::process::Command` without a shell.
#[derive(Debug, Default)]
pub struct SystemSpawner;

impl SystemSpawner {
    pub fn new() -> Self {
        Self
    }
}

impl ProcessSpawner for SystemSpawner {
    fn spawn(&self, spec: &CommandSpec) -> Result<u32> {
        if !is_executable(Path::new(&spec.program)) {
            return Err(AemuError::Unavailable(format!(
                "emulator binary not found or not executable at {}",
                spec.program.to_string_lossy()
            )));
        }
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().map_err(|err| {
            AemuError::Unavailable(format!(
                "cannot start emulator {}: {err}",
                spec.program.to_string_lossy()
            ))
        })?;
        let pid = child.id();
        // Detach: the Child handle is dropped without waiting, so the emulator
        // keeps running after the launching thread returns.
        drop(child);
        Ok(pid)
    }

    fn kill(&self, pid: u32, force: bool) -> Result<()> {
        if pid == 0 || pid > i32::MAX as u32 {
            return Err(AemuError::InvalidInput(format!("invalid pid {pid}")));
        }
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // SAFETY: `kill(2)` with a valid pid and signal number has no memory
        // safety preconditions; failure is reported through its return value.
        let rc = unsafe { libc::kill(pid as i32, signal) };
        if rc == 0 {
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                // Already gone: idempotent stop.
                Ok(())
            } else {
                Err(AemuError::Io(err))
            }
        }
    }

    fn alive(&self, pid: u32) -> bool {
        if pid == 0 || pid > i32::MAX as u32 {
            return false;
        }
        // SAFETY: signal 0 performs only the existence/permission check.
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            // Guard against a zombie child that still answers signal 0.
            if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) {
                    let state = rest.trim_start().chars().next();
                    return !matches!(state, Some('Z') | Some('X'));
                }
            }
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn spawn_kill_and_liveness_on_real_sleeper() {
        let spawner = SystemSpawner::new();
        let spec = CommandSpec::new(
            std::ffi::OsString::from("/bin/sh"),
            vec!["-c".to_string(), "exec sleep 30".to_string()],
            Duration::from_secs(5),
        );
        let pid = spawner.spawn(&spec).unwrap();
        assert!(spawner.alive(pid));
        spawner.kill(pid, false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while spawner.alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!spawner.alive(pid), "SIGTERM must end the sleeper");
        // Killing a gone process is idempotent.
        spawner.kill(pid, true).unwrap();
        assert!(!spawner.alive(pid));
    }

    #[test]
    fn spawn_reports_missing_or_non_executable_binary() {
        let spawner = SystemSpawner::new();
        let spec = CommandSpec::new(
            std::ffi::OsString::from("/definitely/not/here"),
            vec![],
            Duration::from_secs(1),
        );
        let err = spawner.spawn(&spec).unwrap_err();
        assert_eq!(err.code(), "unavailable");
        assert!(!spawner.alive(0));
        assert_eq!(spawner.kill(0, false).unwrap_err().code(), "invalid_input");
    }
}
