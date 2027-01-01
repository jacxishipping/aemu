use aemu_core::{AemuError, BackendKind, GpuMode, InstanceSpec, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Default command line for a headless Linux bring-up guest.
pub const DEFAULT_CMDLINE: &str = "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 panic=-1";

/// CPU-only KVM microVM configuration.
///
/// The VMM deliberately has no GPU or display dependency. A booted guest's
/// serial console is the first observation surface; virtio devices and the
/// software framebuffer attach in later phases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VmConfig {
    /// Guest RAM in MiB. Must be at least 32 MiB.
    pub memory_mb: u32,
    /// Requested vCPU count. Phase 1 boots the boot CPU and reports this value
    /// in capabilities; AP bring-up arrives with ACPI/MP-table support.
    pub cpus: u8,
    /// Uncompressed x86_64 bzImage. Required.
    pub kernel: Option<PathBuf>,
    /// Optional initramfs/initrd image.
    pub initrd: Option<PathBuf>,
    /// Kernel command line (max 2047 bytes).
    pub cmdline: String,
    /// Upper bound on retained serial output, in bytes.
    pub serial_capture_limit: usize,
    /// Optional raw disk image exposed as a virtio-blk device on MMIO slot 0.
    pub virtio_blk: Option<PathBuf>,
    /// Expose a virtio-console device (port 0, plus the control queue) on
    /// MMIO slot 1.
    pub virtio_console: bool,
    /// Expose a virtio-gpu 2D device (scanout 0, 720x1280 default) on MMIO
    /// slot 2.
    pub virtio_gpu: bool,
    /// Expose a virtio-input touchscreen (720x1280 coordinate space) on MMIO
    /// slot 3.
    pub virtio_input: bool,
    /// Load ACPI discovery tables (RSDP/XSDT/RSDT/FADT/MADT/DSDT) into the
    /// FSEG and pass the RSDP address to the kernel. When enabled, Linux
    /// discovers the virtio-mmio slots through ACPI (`LNRO0005` nodes with an
    /// MMIO window and GSI) and no `virtio_mmio.device=` command line hints
    /// are appended. Disable to fall back to the legacy command-line hints.
    pub acpi: bool,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            memory_mb: 512,
            cpus: 1,
            kernel: None,
            initrd: None,
            cmdline: DEFAULT_CMDLINE.to_string(),
            serial_capture_limit: 4 * 1024 * 1024,
            virtio_blk: None,
            virtio_console: false,
            virtio_gpu: false,
            virtio_input: false,
            acpi: true,
        }
    }
}

impl VmConfig {
    /// Build a native VMM configuration from the shared agent-facing spec.
    pub fn from_instance_spec(spec: &InstanceSpec) -> Result<Self> {
        let kernel = spec.kernel.clone().ok_or_else(|| {
            AemuError::InvalidInput(
                "native backend requires `kernel` (an x86_64 bzImage path)".to_string(),
            )
        })?;
        let native = spec.backend == BackendKind::Native;
        Ok(Self {
            memory_mb: spec.memory_mb,
            cpus: spec.cpus.max(1),
            kernel: Some(kernel),
            initrd: spec.initrd.clone(),
            cmdline: spec
                .kernel_cmdline
                .clone()
                .unwrap_or_else(|| DEFAULT_CMDLINE.to_string()),
            // Native guests get the 2D software scanout (GPU modes that can
            // fall back to software) plus a touchscreen; AVD instances are
            // not booted by this VMM so leave both off.
            virtio_gpu: native && matches!(spec.gpu, GpuMode::Software | GpuMode::Auto),
            virtio_input: native,
            ..Self::default()
        })
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.memory_mb < 32 {
            return Err(AemuError::InvalidInput(format!(
                "memory_mb must be at least 32 (got {})",
                self.memory_mb
            )));
        }
        if u64::from(self.memory_mb) * 1024 * 1024 > (1u64 << 46) {
            return Err(AemuError::InvalidInput(format!(
                "memory_mb {} exceeds the supported guest RAM size",
                self.memory_mb
            )));
        }
        if self.cpus == 0 {
            return Err(AemuError::InvalidInput(
                "cpus must be at least 1".to_string(),
            ));
        }
        if self.kernel.is_none() {
            return Err(AemuError::InvalidInput(
                "kernel path is required for the native backend".to_string(),
            ));
        }
        if self.cmdline.len() >= 2048 {
            return Err(AemuError::InvalidInput(format!(
                "kernel command line is {} bytes; maximum is 2047",
                self.cmdline.len()
            )));
        }
        if self.cmdline.as_bytes().contains(&0) {
            return Err(AemuError::InvalidInput(
                "kernel command line must not contain NUL bytes".to_string(),
            ));
        }
        if self.serial_capture_limit == 0 {
            return Err(AemuError::InvalidInput(
                "serial_capture_limit must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_spec(gpu: GpuMode) -> InstanceSpec {
        InstanceSpec {
            backend: BackendKind::Native,
            kernel: Some(PathBuf::from("/tmp/bzImage")),
            gpu,
            ..InstanceSpec::default()
        }
    }

    #[test]
    fn defaults_disable_gpu_and_input() {
        let config = VmConfig::default();
        assert!(!config.virtio_gpu);
        assert!(!config.virtio_input);
        assert!(!config.virtio_console);
    }

    #[test]
    fn native_software_spec_enables_gpu_and_input() {
        for gpu in [GpuMode::Software, GpuMode::Auto] {
            let config = VmConfig::from_instance_spec(&native_spec(gpu)).unwrap();
            assert!(config.virtio_gpu, "{gpu:?}");
            assert!(config.virtio_input, "{gpu:?}");
            assert!(!config.virtio_console, "console stays opt-in");
        }
    }

    #[test]
    fn native_host_spec_leaves_gpu_off_but_keeps_input() {
        let config = VmConfig::from_instance_spec(&native_spec(GpuMode::Host)).unwrap();
        assert!(!config.virtio_gpu);
        assert!(config.virtio_input);
    }

    #[test]
    fn non_native_spec_leaves_gpu_and_input_off() {
        let mut spec = native_spec(GpuMode::Software);
        spec.backend = BackendKind::AndroidAvd;
        let config = VmConfig::from_instance_spec(&spec).unwrap();
        assert!(!config.virtio_gpu);
        assert!(!config.virtio_input);
    }
}
