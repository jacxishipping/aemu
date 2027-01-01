//! Virtio primitives for the AEMU native VMM: split virtqueue parsing,
//! the modern MMIO transport register block, and block/console/net device state.
//!
//! These types are deliberately host-testable without KVM: the VM integration
//! adapts its guest RAM to [`queue::GuestMem`] and drives the transport on
//! MMIO exits. Device models do not perform I/O on their own threads.

pub mod block;
pub mod console;
pub mod gpu;
pub mod input;
pub mod mmio;
pub mod net;
pub mod queue;

pub use block::{BlockDevice, DiskBackend, FileDisk, MemoryDisk};
pub use console::ConsoleDevice;
pub use gpu::GpuDevice;
pub use input::{InputDevice, InputEvent};
pub use mmio::{MmioEvent, VirtioDevice, VirtioMmio};
pub use net::{
    DEFAULT_MAC, DEFAULT_MTU, MacAddr, NET_HEADER_LEN, NetBackend, NetDevice, NetStats, RX_QUEUE,
    TX_QUEUE, VIRTIO_NET_F_MAC, VIRTIO_NET_S_LINK_UP,
};
pub use queue::{Descriptor, DescriptorChain, GuestMem, SharedMem, VirtQueue};
