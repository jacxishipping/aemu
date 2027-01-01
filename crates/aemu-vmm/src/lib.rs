//! Pure-Rust KVM x86_64 microVM and Linux direct-boot path for AEMU.
//!
//! The crate boots an uncompressed `bzImage` plus optional initrd straight to
//! 64-bit long mode on `/dev/kvm`, with anonymous guest RAM, an in-kernel
//! irqchip/PIT, a 16550 COM1 serial console, and reset/poweroff/exit ports.
//! It never touches a GPU. Devices attach behind a platform MMIO bus: modern
//! virtio-mmio slots at `0xd000_0000 + n*0x1000` with one GSI per slot
//! (`16..=23`). The boot CPU only; AP bring-up and firmware hand-off arrive
//! in later phases.

pub mod boot;
pub mod bus;
pub mod config;
mod error;
pub mod loader;
pub mod memory;
pub mod net;
pub mod uart;
pub mod vm;

pub use bus::{
    MMIO_BUS_BASE, MMIO_IRQS, MMIO_MAX_SLOTS, MMIO_SLOT_SIZE, MemoryGuestMem, MmioBus, MmioDevice,
    slot_base, slot_irq,
};
pub use config::{DEFAULT_CMDLINE, NetConfig, PortForwardConfig, VmConfig};
pub use loader::BootImage;
pub use uart::{SerialOutput, Uart16550};
pub use vm::{
    BootOutcome, CONSOLE_MMIO_SLOT, DISPLAY_HEIGHT, DISPLAY_WIDTH, GPU_MMIO_SLOT, INPUT_MMIO_SLOT,
    NET_MMIO_SLOT, NativeVm, NativeVmInfo, VmControl, VmExitReason,
};

/// Architectural facts reported by the native backend.
pub const BACKEND_NAME: &str = "native";
/// Default guest memory for native smoke boots.
pub const DEFAULT_MEMORY_MB: u32 = 512;
/// Active vCPUs in Phase 1 (BSP only).
pub const ACTIVE_CPUS: u8 = 1;
