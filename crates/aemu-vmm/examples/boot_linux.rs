//! Boot a Linux bzImage + optional initrd on KVM and print the serial console.
//!
//! Usage:
//!   cargo run -p aemu-vmm --example boot_linux -- [--disk PATH] [--console] \
//!     [--gpu] [--input] [--net] [--net-forward HOST:GUEST] [--no-acpi] <kernel-bzImage> [initrd|-] [memory_mb] \
//!     [timeout_ms] [cmdline...]
//!
//! `--disk PATH` attaches a raw disk image as a virtio-blk device on MMIO
//! slot 0; `--console` attaches a virtio-console on slot 1; `--gpu` attaches a
//! virtio-gpu 2D device on slot 2 (720x1280 scanout) and `--input` attaches a
//! virtio-input touchscreen on slot 3. By default ACPI
//! tables (RSDP/XSDT/FADT/MADT/DSDT) are loaded into the FSEG and describe both
//! slots as `LNRO0005` devices, so no command line hints are needed.
//! `--no-acpi` disables the tables and falls back to `virtio_mmio.device=`
//! command line entries appended automatically. Pass `0` as timeout_ms to wait
//! until the guest resets/powers off. The process prints captured serial output
//! to stdout and a JSON summary to stderr. It requires `/dev/kvm`; no GPU is
//! used.

use aemu_vmm::{DEFAULT_MEMORY_MB, NativeVm, VmConfig, VmExitReason};
use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!(
        "usage: boot_linux [--disk PATH] [--console] [--gpu] [--input] [--net] [--net-forward HOST:GUEST] [--no-acpi] <kernel-bzImage> [initrd|-] [memory_mb] [timeout_ms] [cmdline...]"
    );
    std::process::exit(2);
}

fn main() {
    let mut raw: Vec<String> = std::env::args().skip(1).collect();
    let mut disk: Option<PathBuf> = None;
    let mut console = false;
    let mut gpu = false;
    let mut input = false;
    let mut net = false;
    let mut forwards: Vec<aemu_vmm::PortForwardConfig> = Vec::new();
    let mut acpi = true;
    while let Some(flag) = raw.first() {
        match flag.as_str() {
            "--disk" => {
                if raw.len() < 2 {
                    usage();
                }
                disk = Some(PathBuf::from(raw.remove(1)));
                raw.remove(0);
            }
            "--console" => {
                console = true;
                raw.remove(0);
            }
            "--gpu" => {
                gpu = true;
                raw.remove(0);
            }
            "--input" => {
                input = true;
                raw.remove(0);
            }
            "--net" => {
                net = true;
                raw.remove(0);
            }
            "--net-forward" => {
                if raw.len() < 2 {
                    usage();
                }
                let value = raw.remove(1);
                let (host, guest) = value
                    .split_once(':')
                    .and_then(|(h, g)| Some((h.parse().ok()?, g.parse().ok()?)))
                    .unwrap_or_else(|| usage());
                forwards.push(aemu_vmm::PortForwardConfig {
                    host_port: host,
                    guest_port: guest,
                });
                raw.remove(0);
            }
            "--no-acpi" => {
                acpi = false;
                raw.remove(0);
            }
            _ => break,
        }
    }
    let args = raw;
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
        virtio_blk: disk,
        virtio_console: console,
        virtio_gpu: gpu,
        virtio_input: input,
        virtio_net: net.then(|| aemu_vmm::NetConfig {
            forwards,
            ..aemu_vmm::NetConfig::default()
        }),
        acpi,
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
    let vm_has_gpu = vm.bus().gpu(aemu_vmm::GPU_MMIO_SLOT).is_some();
    let vm_has_input = vm.bus().input(aemu_vmm::INPUT_MMIO_SLOT).is_some();
    let vm_has_net = vm.bus().net(aemu_vmm::NET_MMIO_SLOT).is_some();

    match vm.boot(Duration::from_millis(timeout_ms)) {
        Ok(outcome) => {
            print!("{}", outcome.serial);
            eprintln!(
                "summary: elapsed_ms={} serial_bytes={} exit={:?} virtio_gpu={} virtio_input={} virtio_net={}",
                outcome.elapsed_ms,
                outcome.serial_bytes,
                outcome.exit_reason,
                vm_has_gpu,
                vm_has_input,
                vm_has_net
            );
            if !outcome.virtio_console.is_empty() {
                eprintln!("--- virtio-console ---\n{}", outcome.virtio_console);
            }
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
