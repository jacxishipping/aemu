use aemu_core::{AemuError, BackendKind, GpuMode, InstanceSpec, Result};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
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
    /// Expose a virtio-net device backed by the user-mode network on MMIO
    /// slot 4. `None` (default) leaves the slot empty.
    pub virtio_net: Option<NetConfig>,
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
            virtio_net: None,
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
            virtio_net: native.then(NetConfig::default),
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

/// User-mode network configuration for the native virtio-net device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetConfig {
    /// IPv4 address handed to the guest via DHCP (default `10.0.2.15`).
    pub guest_ip: Ipv4Addr,
    /// Virtual gateway / DHCP server address (default `10.0.2.2`).
    pub gateway_ip: Ipv4Addr,
    /// Virtual DNS resolver address (default `10.0.2.3`).
    pub dns_ip: Ipv4Addr,
    /// Subnet prefix length advertised via DHCP (default 24).
    pub prefix_len: u8,
    /// Ethernet MTU (default 1500).
    pub mtu: u16,
    /// TCP port forwards: host loopback port -> guest service port.
    pub forwards: Vec<PortForwardConfig>,
}

/// One TCP port forward for the user-mode network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardConfig {
    /// Port on the host loopback interface (127.0.0.1) the relay dials.
    pub host_port: u16,
    /// Port the guest connects to on the virtual guest address.
    pub guest_port: u16,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            gateway_ip: Ipv4Addr::new(10, 0, 2, 2),
            dns_ip: Ipv4Addr::new(10, 0, 2, 3),
            prefix_len: 24,
            mtu: 1500,
            forwards: Vec::new(),
        }
    }
}

impl From<NetConfig> for aemu_net::UserNetConfig {
    fn from(config: NetConfig) -> Self {
        Self {
            guest_ip: config.guest_ip,
            gateway_ip: config.gateway_ip,
            dns_ip: config.dns_ip,
            prefix_len: config.prefix_len,
            mtu: usize::from(config.mtu),
            forwards: config
                .forwards
                .into_iter()
                .map(|f| aemu_net::PortForward {
                    host_port: f.host_port,
                    guest_port: f.guest_port,
                })
                .collect(),
        }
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
            assert!(config.virtio_net.is_some(), "{gpu:?}");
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
        assert!(config.virtio_net.is_none());
    }

    #[test]
    fn net_config_maps_to_user_net_config() {
        let config = NetConfig {
            forwards: vec![PortForwardConfig {
                host_port: 15555,
                guest_port: 5555,
            }],
            ..NetConfig::default()
        };
        let user: aemu_net::UserNetConfig = config.into();
        assert_eq!(user.guest_ip, std::net::Ipv4Addr::new(10, 0, 2, 15));
        assert_eq!(user.mtu, 1500);
        assert_eq!(
            user.forwards,
            vec![aemu_net::PortForward {
                host_port: 15555,
                guest_port: 5555
            }]
        );
    }
}
