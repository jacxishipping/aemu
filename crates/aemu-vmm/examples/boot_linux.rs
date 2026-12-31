//! Boot a Linux bzImage + optional initrd on KVM and print the serial console.
//!
//! Usage:
//!   cargo run -p aemu-vmm --example boot_linux -- \
//!     <kernel-bzImage> [initrd] [memory_mb] [timeout_ms] [cmdline...]
//!
//! Pass `0` as timeout_ms to wait until the guest resets/powers off. The
//! process prints captured serial output to stdout and a JSON summary to
//! stderr. It requires `/dev/kvm`; no GPU is used.

use aemu_vmm::{DEFAULT_MEMORY_MB, NativeVm, VmConfig, VmExitReason};
use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: boot_linux <kernel-bzImage> [initrd|-] [memory_mb] [timeout_ms] [cmdline...]"
    );
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    let kernel = PathBuf::from(&args[0]);
    let initrd = args
        .get(1)
        .filter(|value| value.as_str() != "-")
        .map(PathBuf::from);
    let memory_mb = args
        .get(2)
        .map(|value| value.parse::<u32>().unwrap_or_else(|_| usage()))
        .unwrap_or(DEFAULT_MEMORY_MB);
    let timeout_ms = args
        .get(3)
        .map(|value| value.parse::<u64>().unwrap_or_else(|_| usage()))
        .unwrap_or(30_000);
    let cmdline = if args.len() > 4 {
        args[4..].join(" ")
    } else {
        VmConfig::default().cmdline
    };

    let config = VmConfig {
        memory_mb,
        kernel: Some(kernel),
        initrd,
        cmdline,
        ..VmConfig::default()
    };

    let vm = match NativeVm::new(config) {
        Ok(vm) => vm,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    };
    eprintln!("info: {:?}", vm.info());

    match vm.boot(Duration::from_millis(timeout_ms)) {
        Ok(outcome) => {
            print!("{}", outcome.serial);
            eprintln!(
                "summary: elapsed_ms={} serial_bytes={} exit={:?}",
                outcome.elapsed_ms, outcome.serial_bytes, outcome.exit_reason
            );
            if !matches!(
                outcome.exit_reason,
                VmExitReason::Reset | VmExitReason::Shutdown | VmExitReason::DebugExit { .. }
            ) {
                std::process::exit(3);
            }
        }
        Err(err) => {
            eprintln!("boot failed: {err}");
            std::process::exit(1);
        }
    }
}
