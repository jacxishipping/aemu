//! Pure-Rust KVM x86_64 microVM and Linux direct-boot path for AEMU.
//!
//! The crate boots an uncompressed `bzImage` plus optional initrd straight to
//! 64-bit long mode on `/dev/kvm`, with anonymous guest RAM, an in-kernel
//! irqchip/PIT, a 16550 COM1 serial console, and reset/poweroff/exit ports.
//! It never touches a GPU. Phase 1 supports the boot CPU; AP bring-up and
//! virtio devices attach in later phases.

pub mod boot;
pub mod config;
mod error;
pub mod loader;
pub mod memory;
pub mod uart;
pub mod vm;

pub use config::{DEFAULT_CMDLINE, VmConfig};
pub use loader::BootImage;
pub use uart::{SerialOutput, Uart16550};
pub use vm::{BootOutcome, NativeVm, NativeVmInfo, VmControl, VmExitReason};

/// Architectural facts reported by the native backend.
pub const BACKEND_NAME: &str = "native";
/// Default guest memory for native smoke boots.
pub const DEFAULT_MEMORY_MB: u32 = 512;
/// Active vCPUs in Phase 1 (BSP only).
pub const ACTIVE_CPUS: u8 = 1;
