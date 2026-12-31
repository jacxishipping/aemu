//! Real KVM boot smoke test using the Alpine virt kernel + smoke initramfs
//! prepared under `/tmp/aemu-boot` by the VMM workstream. Skips cleanly when
//! the kernel, initramfs, or `/dev/kvm` is unavailable.

use aemu_core::device::WaitCondition;
use aemu_core::device::WaitRequest;
use aemu_core::{AgentControl, BackendKind, InstanceSpec};
use aemu_runtime::{AemuRuntime, RuntimeConfig};

fn fixture(name: &str) -> Option<std::path::PathBuf> {
    let path = std::path::PathBuf::from("/tmp/aemu-boot").join(name);
    path.is_file().then_some(path)
}

#[tokio::test]
async fn boots_alpine_smoke_initramfs_to_serial_marker() {
    let (Some(kernel), Some(initrd)) =
        (fixture("vmlinuz-virt"), fixture("initramfs-aemu-smoke.gz"))
    else {
        eprintln!("skipping: /tmp/aemu-boot fixtures not present");
        return;
    };
    if std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_err()
    {
        eprintln!("skipping: /dev/kvm is not accessible");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = RuntimeConfig::new(dir.path());
    config.native_timeout_ms = 15_000;
    config.native_boot_wait_ms = 10_000;
    let rt = AemuRuntime::new(
        config,
        std::sync::Arc::new(aemu_android::runner::SystemRunner::new()),
        std::sync::Arc::new(aemu_compat::SystemSpawner::new()),
    )
    .unwrap();
    let spec = InstanceSpec {
        name: "native-smoke".to_string(),
        backend: BackendKind::Native,
        kernel: Some(kernel),
        initrd: Some(initrd),
        memory_mb: 512,
        cpus: 1,
        ..InstanceSpec::default()
    };
    let created = rt.create_instance(spec).await.unwrap();
    assert_eq!(created.backend, BackendKind::Native);
    let started = rt.start_instance(&created.id, false).await.unwrap();
    assert!(
        started.status.booted,
        "guest did not print AEMU_BOOT_OK; console tail: {:?}",
        started.console_tail
    );
    let tail = started.console_tail.clone().unwrap_or_default();
    assert!(tail.contains("AEMU_BOOT_OK"), "console tail: {tail}");
    // BootCompleted wait is satisfied from the serial marker.
    let waited = rt
        .wait_for(&created.id, WaitRequest::new(WaitCondition::BootCompleted))
        .await
        .unwrap();
    assert!(waited.satisfied);
    // LogContains also reads the serial console for native guests.
    let matched = rt
        .wait_for(
            &created.id,
            WaitRequest::new(WaitCondition::LogContains {
                pattern: "Linux version".to_string(),
                package: None,
            }),
        )
        .await
        .unwrap();
    assert!(matched.satisfied, "serial tail: {tail}");
    // Stop is idempotent and releases the vCPU thread.
    let stopped = rt.stop_instance(&created.id, false).await.unwrap();
    assert!(!stopped.status.booted);
    assert!(!stopped.status.state.is_running());
    // Native snapshots are metadata-only and not restorable.
    let err = rt.snapshot_restore(&created.id, "x").await.unwrap_err();
    assert_eq!(err.code(), "not_found");
    rt.delete_instance(&created.id).await.unwrap();
}
