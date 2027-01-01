//! Platform MMIO bus for virtio-mmio slots.
//!
//! Devices sit at fixed guest-physical addresses `0xd000_0000 + slot * 0x1000`
//! (modern virtio-mmio v2, no PCI). Each slot raises one legacy ISA interrupt
//! line from [`MMIO_IRQS`] (5, 6, 7, 10, 11, 12, 13, 15), which a microVM
//! without PCI, IDE or PS/2 leaves unclaimed; the RTC (8) and ACPI SCI (9)
//! lines are never used. Until firmware tables describe the slots, guests
//! discover them from `virtio_mmio.device=...` kernel command line entries.
//!
//! The virtio transport ([`VirtioMmio`]) keeps its own queue geometry while
//! each device keeps a processing queue. [`adopt_geometry`] copies geometry
//! from the transport into the device before a notify so host-side queue
//! progress (`last_avail_idx`/`used_idx`) survives repeated notifies.
//!
//! Every access is infallible from the vCPU's point of view: accesses to
//! unassigned memory read as zero and writes are ignored, and device-level
//! rejections are logged rather than terminating the guest.

use crate::memory::GuestMemory;
use crate::net::UserNetBackend;
use aemu_core::{AemuError, Result};
use aemu_virtio::mmio::{MMIO_CONFIG_OFFSET, MMIO_REGION_SIZE, VirtioDevice, VirtioMmio};
use aemu_virtio::net::NetDevice;
use aemu_virtio::{
    BlockDevice, ConsoleDevice, GpuDevice, GuestMem, InputDevice, MmioEvent, VirtQueue,
};
use tracing::debug;
use vm_memory::{Bytes, GuestAddress};

/// Guest-physical base of MMIO slot 0.
pub const MMIO_BUS_BASE: u64 = 0xd000_0000;
/// Size of one virtio-mmio slot register block.
pub const MMIO_SLOT_SIZE: u64 = MMIO_REGION_SIZE;
/// Number of virtio-mmio slots on the platform bus.
pub const MMIO_MAX_SLOTS: usize = 8;
/// Interrupt line per slot. These are legacy ISA lines that Linux accepts
/// from the `virtio_mmio.device=` command line without firmware tables; lines
/// 8 (RTC) and 9 (SCI) and the 8250s (3, 4) are deliberately avoided.
pub const MMIO_IRQS: [u32; MMIO_MAX_SLOTS] = [5, 6, 7, 10, 11, 12, 13, 15];
/// Offset of the `Status` register (writing 0 resets the device).
const REG_STATUS: u64 = 0x070;

/// Guest-physical base of `slot`, or `None` when the slot does not exist.
pub fn slot_base(slot: usize) -> Option<u64> {
    if slot < MMIO_MAX_SLOTS {
        Some(MMIO_BUS_BASE + slot as u64 * MMIO_SLOT_SIZE)
    } else {
        None
    }
}

/// Interrupt line raised by `slot`, or `None` when the slot does not exist.
pub fn slot_irq(slot: usize) -> Option<u32> {
    MMIO_IRQS.get(slot).copied()
}

/// `aemu_virtio::GuestMem` over the VMM's guest RAM.
pub struct MemoryGuestMem<'a>(&'a GuestMemory);

impl<'a> MemoryGuestMem<'a> {
    pub fn new(memory: &'a GuestMemory) -> Self {
        Self(memory)
    }
}

impl GuestMem for MemoryGuestMem<'_> {
    fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        self.0
            .read_slice(buf, GuestAddress(addr))
            .map_err(|err| AemuError::InvalidInput(format!("guest read at {addr:#x}: {err:?}")))
    }

    fn write_bytes(&self, addr: u64, data: &[u8]) -> Result<()> {
        self.0
            .write_slice(data, GuestAddress(addr))
            .map_err(|err| AemuError::InvalidInput(format!("guest write at {addr:#x}: {err:?}")))
    }
}

/// One virtio device behind a modern MMIO transport.
pub enum MmioDevice {
    Block(VirtioMmio<BlockDevice>),
    Console(VirtioMmio<ConsoleDevice>),
    Gpu(VirtioMmio<GpuDevice>),
    Input(VirtioMmio<InputDevice>),
    Net(Box<VirtioMmio<NetDevice<UserNetBackend>>>),
}

impl std::fmt::Debug for MmioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Block(transport) => write!(
                f,
                "MmioDevice::Block(device_id={}, status={:#x})",
                transport.device().device_type(),
                transport.status()
            ),
            Self::Console(transport) => write!(
                f,
                "MmioDevice::Console(device_id={}, status={:#x})",
                transport.device().device_type(),
                transport.status()
            ),
            Self::Gpu(transport) => write!(
                f,
                "MmioDevice::Gpu(device_id={}, status={:#x})",
                transport.device().device_type(),
                transport.status()
            ),
            Self::Input(transport) => write!(
                f,
                "MmioDevice::Input(device_id={}, status={:#x})",
                transport.device().device_type(),
                transport.status()
            ),
            Self::Net(transport) => write!(
                f,
                "MmioDevice::Net(device_id={}, status={:#x})",
                transport.device().device_type(),
                transport.status()
            ),
        }
    }
}

impl MmioDevice {
    pub fn from_block(device: BlockDevice) -> Self {
        Self::Block(VirtioMmio::new(device))
    }

    pub fn from_console(device: ConsoleDevice) -> Self {
        Self::Console(VirtioMmio::new(device))
    }

    pub fn from_gpu(device: GpuDevice) -> Self {
        Self::Gpu(VirtioMmio::new(device))
    }

    pub fn from_input(device: InputDevice) -> Self {
        Self::Input(VirtioMmio::new(device))
    }

    pub fn from_net(device: NetDevice<UserNetBackend>) -> Self {
        Self::Net(Box::new(VirtioMmio::new(device)))
    }

    /// Virtio device type id reported in the `DeviceID` register.
    pub fn device_type(&self) -> u32 {
        match self {
            Self::Block(t) => t.device().device_type(),
            Self::Console(t) => t.device().device_type(),
            Self::Gpu(t) => t.device().device_type(),
            Self::Input(t) => t.device().device_type(),
            Self::Net(t) => t.device().device_type(),
        }
    }

    /// The console device, if this slot holds one.
    pub fn console(&self) -> Option<&ConsoleDevice> {
        match self {
            Self::Console(t) => Some(t.device()),
            _ => None,
        }
    }

    /// The virtio-gpu device, if this slot holds one.
    pub fn gpu(&self) -> Option<&GpuDevice> {
        match self {
            Self::Gpu(t) => Some(t.device()),
            _ => None,
        }
    }

    /// Mutable access to the virtio-gpu device on this slot.
    pub fn gpu_mut(&mut self) -> Option<&mut GpuDevice> {
        match self {
            Self::Gpu(t) => Some(t.device_mut()),
            _ => None,
        }
    }

    /// The virtio-input device, if this slot holds one.
    pub fn input(&self) -> Option<&InputDevice> {
        match self {
            Self::Input(t) => Some(t.device()),
            _ => None,
        }
    }

    /// Mutable access to the virtio-input device on this slot.
    pub fn input_mut(&mut self) -> Option<&mut InputDevice> {
        match self {
            Self::Input(t) => Some(t.device_mut()),
            _ => None,
        }
    }

    /// The virtio-net device, if this slot holds one.
    pub fn net(&self) -> Option<&NetDevice<UserNetBackend>> {
        match self {
            Self::Net(t) => Some(t.device()),
            _ => None,
        }
    }

    /// Mutable access to the virtio-net device on this slot.
    pub fn net_mut(&mut self) -> Option<&mut NetDevice<UserNetBackend>> {
        match self {
            Self::Net(t) => Some(t.device_mut()),
            _ => None,
        }
    }

    /// Transport queue geometry for a virtio-net slot (`index` 0 = RX).
    pub fn net_queue(&self, index: usize) -> Option<VirtQueue> {
        match self {
            Self::Net(t) => t.queue(index).cloned(),
            _ => None,
        }
    }

    /// Raise interrupt bits on the virtio-mmio transport of this slot.
    pub fn raise_interrupt(&mut self, bits: u32) {
        match self {
            Self::Block(t) => t.raise_interrupt(bits),
            Self::Console(t) => t.raise_interrupt(bits),
            Self::Gpu(t) => t.raise_interrupt(bits),
            Self::Input(t) => t.raise_interrupt(bits),
            Self::Net(t) => t.raise_interrupt(bits),
        }
    }

    /// Pending host-to-guest interrupt bits (`InterruptStatus`).
    pub fn interrupt_status(&self) -> u32 {
        match self {
            Self::Block(t) => t.interrupt_status(),
            Self::Console(t) => t.interrupt_status(),
            Self::Gpu(t) => t.interrupt_status(),
            Self::Input(t) => t.interrupt_status(),
            Self::Net(t) => t.interrupt_status(),
        }
    }

    fn reset_device(&mut self) {
        let zero = 0u32.to_le_bytes();
        let res = match self {
            Self::Block(t) => t.write(REG_STATUS, &zero),
            Self::Console(t) => t.write(REG_STATUS, &zero),
            Self::Gpu(t) => t.write(REG_STATUS, &zero),
            Self::Input(t) => t.write(REG_STATUS, &zero),
            Self::Net(t) => t.write(REG_STATUS, &zero),
        };
        if let Err(err) = res {
            debug!(%err, "virtio-mmio reset rejected");
        }
    }

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        match self {
            Self::Block(t) => transport_read(t, offset, out),
            Self::Console(t) => transport_read(t, offset, out),
            Self::Gpu(t) => transport_read(t, offset, out),
            Self::Input(t) => transport_read(t, offset, out),
            Self::Net(t) => transport_read(t, offset, out),
        }
    }

    fn write(&mut self, offset: u64, data: &[u8], mem: &impl GuestMem) -> Result<()> {
        match self {
            Self::Block(t) => write_block(t, offset, data, mem),
            Self::Console(t) => write_console(t, offset, data, mem),
            Self::Gpu(t) => write_gpu(t, offset, data, mem),
            Self::Input(t) => write_input(t, offset, data, mem),
            Self::Net(t) => write_net(t, offset, data, mem),
        }
    }
}

fn write_block(
    transport: &mut VirtioMmio<BlockDevice>,
    offset: u64,
    data: &[u8],
    mem: &impl GuestMem,
) -> Result<()> {
    match transport_write(transport, offset, data)? {
        None | Some(MmioEvent::Reset) => Ok(()),
        Some(MmioEvent::QueueNotify(index)) => {
            if index != 0 {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-blk has no queue {index}"
                )));
            }
            let Some(geometry) = transport.queue(0).cloned() else {
                return Ok(());
            };
            if !geometry.ready || geometry.size == 0 {
                return Ok(());
            }
            let mut queue = transport.device_mut().take_queue();
            adopt_geometry(&mut queue, &geometry);
            transport.device_mut().replace_queue(queue);
            let processed = transport.device_mut().process_queue(mem)?;
            if processed > 0 {
                transport.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
            Ok(())
        }
    }
}

fn write_console(
    transport: &mut VirtioMmio<ConsoleDevice>,
    offset: u64,
    data: &[u8],
    mem: &impl GuestMem,
) -> Result<()> {
    match transport_write(transport, offset, data)? {
        None | Some(MmioEvent::Reset) => Ok(()),
        Some(MmioEvent::QueueNotify(index)) => {
            let index = index as usize;
            let Some(geometry) = transport.queue(index).cloned() else {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-console has no queue {index}"
                )));
            };
            if !geometry.ready || geometry.size == 0 {
                return Ok(());
            }
            // Receive buffers stay queued until the host has input to give;
            // bouncing them back empty would only make the driver spin.
            if index == 0 && transport.device().pending_input_bytes() == 0 {
                return Ok(());
            }
            if let Some(queue) = transport.device_mut().queue_mut(index) {
                adopt_geometry(queue, &geometry);
            }
            let processed = transport.device_mut().process_queue(index, mem)?;
            if processed > 0 {
                transport.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
            Ok(())
        }
    }
}

fn write_gpu(
    transport: &mut VirtioMmio<GpuDevice>,
    offset: u64,
    data: &[u8],
    mem: &impl GuestMem,
) -> Result<()> {
    match transport_write(transport, offset, data)? {
        None | Some(MmioEvent::Reset) => Ok(()),
        Some(MmioEvent::QueueNotify(index)) => {
            let index = index as usize;
            let Some(geometry) = transport.queue(index).cloned() else {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-gpu has no queue {index}"
                )));
            };
            if !geometry.ready || geometry.size == 0 {
                return Ok(());
            }
            if let Some(queue) = transport.device_mut().queue_mut(index) {
                adopt_geometry(queue, &geometry);
            }
            let processed = transport.device_mut().process_queue(index, mem)?;
            if processed > 0 {
                transport.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
            Ok(())
        }
    }
}

fn write_input(
    transport: &mut VirtioMmio<InputDevice>,
    offset: u64,
    data: &[u8],
    mem: &impl GuestMem,
) -> Result<()> {
    match transport_write(transport, offset, data)? {
        None | Some(MmioEvent::Reset) => Ok(()),
        Some(MmioEvent::QueueNotify(index)) => {
            let index = index as usize;
            let Some(geometry) = transport.queue(index).cloned() else {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-input has no queue {index}"
                )));
            };
            if !geometry.ready || geometry.size == 0 {
                return Ok(());
            }
            // Event buffers stay queued until the host has input to give;
            // with no pending events there is nothing to complete or notify.
            if index == 0 && !transport.device().has_pending_events() {
                return Ok(());
            }
            if let Some(queue) = transport.device_mut().queue_mut(index) {
                adopt_geometry(queue, &geometry);
            }
            let processed = transport.device_mut().process_queue(index, mem)?;
            if processed > 0 {
                transport.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
            Ok(())
        }
    }
}

fn write_net(
    transport: &mut VirtioMmio<NetDevice<UserNetBackend>>,
    offset: u64,
    data: &[u8],
    mem: &impl GuestMem,
) -> Result<()> {
    match transport_write(transport, offset, data)? {
        None | Some(MmioEvent::Reset) => Ok(()),
        Some(MmioEvent::QueueNotify(index)) => {
            let index = index as usize;
            let Some(geometry) = transport.queue(index).cloned() else {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-net has no queue {index}"
                )));
            };
            if !geometry.ready || geometry.size == 0 {
                return Ok(());
            }
            if let Some(queue) = transport.device_mut().queue_mut(index) {
                adopt_geometry(queue, &geometry);
            }
            let processed = transport.device_mut().process_queue(index, mem)?;
            if processed > 0 {
                transport.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
            Ok(())
        }
    }
}

/// Copy queue geometry from the transport into the device queue, preserving
/// host-side progress when the geometry is unchanged.
fn adopt_geometry(device: &mut VirtQueue, transport: &VirtQueue) {
    let same = device.size == transport.size
        && device.desc_addr == transport.desc_addr
        && device.avail_addr == transport.avail_addr
        && device.used_addr == transport.used_addr
        && device.ready == transport.ready;
    if same {
        return;
    }
    let mut fresh = transport.clone();
    fresh.last_avail_idx = 0;
    fresh.used_idx = 0;
    fresh.next_avail_idx_for_snapshot = 0;
    *device = fresh;
}

/// Register-block read that tolerates narrow accesses.
///
/// The transport only accepts aligned 32-bit register reads; sub-word reads
/// are served by extracting the addressed bytes from the containing word.
/// Config space (offset >= `0x100`) is forwarded as-is.
fn transport_read<D: VirtioDevice>(
    transport: &mut VirtioMmio<D>,
    offset: u64,
    out: &mut [u8],
) -> Result<()> {
    let size = out.len();
    if offset >= MMIO_CONFIG_OFFSET {
        return transport.read(offset, size, out);
    }
    if size == 4 && offset % 4 == 0 {
        return transport.read(offset, 4, out);
    }
    let word_offset = offset & !0x3;
    let lane = (offset & 0x3) as usize;
    if lane + size > 4 {
        return Err(AemuError::Unsupported(format!(
            "virtio MMIO register read at {offset:#x} size {size} crosses a register word"
        )));
    }
    let mut word = [0u8; 4];
    transport.read(word_offset, 4, &mut word)?;
    out[..size].copy_from_slice(&word[lane..lane + size]);
    Ok(())
}

/// Register-block write that tolerates narrow accesses by reading the
/// containing word and writing it back with the addressed bytes replaced.
/// Returns the transport side effect (queue notify or reset) for the caller.
fn transport_write<D: VirtioDevice>(
    transport: &mut VirtioMmio<D>,
    offset: u64,
    data: &[u8],
) -> Result<Option<MmioEvent>> {
    let size = data.len();
    if offset >= MMIO_CONFIG_OFFSET {
        transport.write(offset, data)?;
        return Ok(None);
    }
    if size == 4 && offset % 4 == 0 {
        return transport.write(offset, data);
    }
    let word_offset = offset & !0x3;
    let lane = (offset & 0x3) as usize;
    if lane + size > 4 {
        return Err(AemuError::Unsupported(format!(
            "virtio MMIO register write at {offset:#x} size {size} crosses a register word"
        )));
    }
    let mut word = [0u8; 4];
    if transport.read(word_offset, 4, &mut word).is_err() {
        // Write-only register: the untouched lanes are zero.
        word = [0u8; 4];
    }
    word[lane..lane + size].copy_from_slice(data);
    transport.write(word_offset, &word)
}

/// Map an absolute guest-physical address to `(slot, offset within slot)`.
fn locate(addr: u64) -> Option<(usize, u64)> {
    if addr < MMIO_BUS_BASE {
        return None;
    }
    let relative = addr - MMIO_BUS_BASE;
    let slot = usize::try_from(relative / MMIO_SLOT_SIZE).ok()?;
    if slot >= MMIO_MAX_SLOTS {
        return None;
    }
    Some((slot, relative % MMIO_SLOT_SIZE))
}

/// Platform virtio-mmio bus.
pub struct MmioBus {
    slots: [Option<MmioDevice>; MMIO_MAX_SLOTS],
}

impl Default for MmioBus {
    fn default() -> Self {
        Self::new()
    }
}

impl MmioBus {
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
        }
    }

    /// Attach a virtio-block device to `slot`.
    pub fn attach_block(&mut self, slot: usize, device: BlockDevice) -> Result<()> {
        self.attach(slot, MmioDevice::from_block(device))
    }

    /// Attach a virtio-console device to `slot`.
    pub fn attach_console(&mut self, slot: usize, device: ConsoleDevice) -> Result<()> {
        self.attach(slot, MmioDevice::from_console(device))
    }

    /// Attach a virtio-gpu device to `slot`.
    pub fn attach_gpu(&mut self, slot: usize, device: GpuDevice) -> Result<()> {
        self.attach(slot, MmioDevice::from_gpu(device))
    }

    /// Attach a virtio-input device to `slot`.
    pub fn attach_input(&mut self, slot: usize, device: InputDevice) -> Result<()> {
        self.attach(slot, MmioDevice::from_input(device))
    }

    /// Attach a virtio-net device to `slot`.
    pub fn attach_net(&mut self, slot: usize, device: NetDevice<UserNetBackend>) -> Result<()> {
        self.attach(slot, MmioDevice::from_net(device))
    }

    fn attach(&mut self, slot: usize, device: MmioDevice) -> Result<()> {
        let Some(entry) = self.slots.get_mut(slot) else {
            return Err(AemuError::InvalidInput(format!(
                "virtio-mmio slot {slot} is out of range (0..{MMIO_MAX_SLOTS})"
            )));
        };
        if entry.is_some() {
            return Err(AemuError::Conflict(format!(
                "virtio-mmio slot {slot} is already occupied"
            )));
        }
        *entry = Some(device);
        Ok(())
    }

    pub fn device(&self, slot: usize) -> Option<&MmioDevice> {
        self.slots.get(slot).and_then(|entry| entry.as_ref())
    }

    pub fn device_mut(&mut self, slot: usize) -> Option<&mut MmioDevice> {
        self.slots.get_mut(slot).and_then(|entry| entry.as_mut())
    }

    /// The virtio-gpu device on `slot`, if that slot holds one.
    pub fn gpu(&self, slot: usize) -> Option<&GpuDevice> {
        self.device(slot).and_then(MmioDevice::gpu)
    }

    /// Mutable access to the virtio-gpu device on `slot`.
    pub fn gpu_mut(&mut self, slot: usize) -> Option<&mut GpuDevice> {
        self.device_mut(slot).and_then(MmioDevice::gpu_mut)
    }

    /// The virtio-input device on `slot`, if that slot holds one.
    pub fn input(&self, slot: usize) -> Option<&InputDevice> {
        self.device(slot).and_then(MmioDevice::input)
    }

    /// Mutable access to the virtio-input device on `slot`.
    pub fn input_mut(&mut self, slot: usize) -> Option<&mut InputDevice> {
        self.device_mut(slot).and_then(MmioDevice::input_mut)
    }

    /// The virtio-net device on `slot`, if that slot holds one.
    pub fn net(&self, slot: usize) -> Option<&NetDevice<UserNetBackend>> {
        self.device(slot).and_then(MmioDevice::net)
    }

    /// Mutable access to the virtio-net device on `slot`.
    pub fn net_mut(&mut self, slot: usize) -> Option<&mut NetDevice<UserNetBackend>> {
        self.device_mut(slot).and_then(MmioDevice::net_mut)
    }

    /// Poll a virtio-net slot for host frames and deliver them into the guest
    /// receive queue. Returns the number of RX descriptors completed. Slots
    /// without a net device return `Ok(0)`.
    pub fn poll_net_rx(&mut self, slot: usize, mem: &impl GuestMem) -> Result<usize> {
        let Some(geometry) = self.device(slot).and_then(|d| d.net_queue(0)) else {
            return Ok(0);
        };
        let Some(device) = self.device_mut(slot).and_then(MmioDevice::net_mut) else {
            return Ok(0);
        };
        device.poll_backend();
        if !geometry.ready || geometry.size == 0 || !device.queue_ready(0) {
            return Ok(0);
        }
        if device.pending_rx_frames() == 0 {
            return Ok(0);
        }
        if let Some(queue) = device.queue_mut(0) {
            adopt_geometry(queue, &geometry);
        }
        let completed = device.process_queue(0, mem)?;
        if completed > 0 {
            if let Some(device) = self.device_mut(slot) {
                device.raise_interrupt(aemu_virtio::mmio::INTERRUPT_QUEUE);
            }
        }
        Ok(completed)
    }

    /// True when the slot holds a device.
    pub fn is_attached(&self, slot: usize) -> bool {
        self.device(slot).is_some()
    }

    /// Slots that currently hold a device, in ascending order.
    pub fn attached_slots(&self) -> Vec<usize> {
        (0..MMIO_MAX_SLOTS)
            .filter(|slot| self.is_attached(*slot))
            .collect()
    }

    /// True when `slot` is asserting its interrupt line.
    pub fn irq_level(&self, slot: usize) -> bool {
        self.device(slot)
            .is_some_and(|device| device.interrupt_status() != 0)
    }

    /// Bitmask of asserting slots (bit `n` set means slot `n` raised its GSI).
    pub fn irq_bitmap(&self) -> u32 {
        (0..MMIO_MAX_SLOTS).fold(0u32, |mask, slot| {
            if self.irq_level(slot) {
                mask | (1 << slot)
            } else {
                mask
            }
        })
    }

    /// Guest MMIO read. Never fails: unassigned memory reads as zero.
    pub fn read(&mut self, addr: u64, data: &mut [u8]) {
        data.fill(0);
        let Some((slot, offset)) = locate(addr) else {
            return;
        };
        let len = data.len() as u64;
        if offset
            .checked_add(len)
            .is_none_or(|end| end > MMIO_SLOT_SIZE)
        {
            debug!(
                addr = format_args!("{addr:#x}"),
                len, "virtio-mmio read crosses slot end"
            );
            return;
        }
        let Some(device) = self.slots[slot].as_mut() else {
            return;
        };
        if let Err(err) = device.read(offset, data) {
            debug!(
                slot,
                offset = format_args!("{offset:#x}"),
                len,
                %err,
                "virtio-mmio read rejected"
            );
            data.fill(0);
        }
    }

    /// Guest MMIO write. Never fails: unassigned memory ignores writes.
    pub fn write(&mut self, addr: u64, data: &[u8], mem: &impl GuestMem) {
        let Some((slot, offset)) = locate(addr) else {
            return;
        };
        let len = data.len() as u64;
        if offset
            .checked_add(len)
            .is_none_or(|end| end > MMIO_SLOT_SIZE)
        {
            debug!(
                addr = format_args!("{addr:#x}"),
                len, "virtio-mmio write crosses slot end"
            );
            return;
        }
        let Some(device) = self.slots[slot].as_mut() else {
            return;
        };
        if let Err(err) = device.write(offset, data, mem) {
            debug!(
                slot,
                offset = format_args!("{offset:#x}"),
                len,
                %err,
                "virtio-mmio write rejected"
            );
        }
    }

    /// Reset every attached device to its power-on state.
    pub fn reset(&mut self) {
        for device in self.slots.iter_mut().flatten() {
            device.reset_device();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aemu_virtio::block::{
        BlockIoLayout, DiskBackend, MemoryDisk, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN,
    };
    use aemu_virtio::gpu::{GPU_CMD_GET_DISPLAY_INFO, GPU_RESP_OK_DISPLAY_INFO};
    use aemu_virtio::mmio::{
        DEVICE_TYPE_BLOCK, DEVICE_TYPE_CONSOLE, DEVICE_TYPE_GPU, DEVICE_TYPE_INPUT,
        INTERRUPT_QUEUE, VIRTIO_MMIO_MAGIC, VIRTIO_MMIO_VERSION, VIRTIO_VENDOR_ID,
    };
    use aemu_virtio::queue::{
        Descriptor, SharedMem, VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE, write_descriptor,
    };

    const DESC: u64 = 0x2_0000;
    const AVAIL: u64 = 0x3_0000;
    const USED: u64 = 0x4_0000;
    const SCRATCH: u64 = 0x5_0000;
    const DATA: u64 = 0x6_0000;
    const STATUS: u64 = 0x7_0000;

    fn base(slot: usize) -> u64 {
        slot_base(slot).unwrap()
    }

    fn write_reg(bus: &mut MmioBus, slot: usize, offset: u64, value: u32, mem: &SharedMem) {
        bus.write(base(slot) + offset, &value.to_le_bytes(), mem);
    }

    fn read_reg(bus: &mut MmioBus, slot: usize, offset: u64) -> u32 {
        let mut buf = [0u8; 4];
        bus.read(base(slot) + offset, &mut buf);
        u32::from_le_bytes(buf)
    }

    fn attach_block(bus: &mut MmioBus, disk: MemoryDisk) -> Result<()> {
        let block = BlockDevice::new(Box::new(disk))?;
        bus.attach_block(0, block)
    }

    /// Drive the virtio status handshake to DRIVER_OK.
    fn handshake(bus: &mut MmioBus, slot: usize, mem: &SharedMem) {
        write_reg(bus, slot, 0x070, 1, mem); // ACKNOWLEDGE
        write_reg(bus, slot, 0x070, 3, mem); // DRIVER
        write_reg(bus, slot, 0x070, 11, mem); // FEATURES_OK
        assert_eq!(read_reg(bus, slot, 0x070) & 8, 8, "FEATURES_OK accepted");
        write_reg(bus, slot, 0x070, 15, mem); // DRIVER_OK
    }

    /// Program queue 0 of `slot` to `size` descriptors at DESC/AVAIL/USED.
    fn configure_queue0(bus: &mut MmioBus, slot: usize, size: u32, mem: &SharedMem) {
        write_reg(bus, slot, 0x030, 0, mem); // QueueSel
        write_reg(bus, slot, 0x038, size, mem); // QueueNum
        write_reg(bus, slot, 0x080, DESC as u32, mem);
        write_reg(bus, slot, 0x084, (DESC >> 32) as u32, mem);
        write_reg(bus, slot, 0x090, AVAIL as u32, mem);
        write_reg(bus, slot, 0x094, (AVAIL >> 32) as u32, mem);
        write_reg(bus, slot, 0x0a0, USED as u32, mem);
        write_reg(bus, slot, 0x0a4, (USED >> 32) as u32, mem);
        write_reg(bus, slot, 0x044, 1, mem); // QueueReady
        assert_eq!(read_reg(bus, slot, 0x044), 1);
    }

    fn publish(mem: &SharedMem, idx: u16, heads: &[u16]) {
        mem.write_bytes(AVAIL + 2, &idx.to_le_bytes()).unwrap();
        for (slot, head) in heads.iter().enumerate() {
            mem.write_bytes(AVAIL + 4 + slot as u64 * 2, &head.to_le_bytes())
                .unwrap();
        }
    }

    #[test]
    fn slot_addresses_and_irqs_cover_eight_slots() {
        assert_eq!(slot_base(0), Some(0xd000_0000));
        assert_eq!(slot_base(1), Some(0xd000_1000));
        assert_eq!(slot_base(7), Some(0xd000_7000));
        assert_eq!(slot_base(8), None);
        assert_eq!(slot_irq(0), Some(5));
        assert_eq!(slot_irq(1), Some(6));
        assert_eq!(slot_irq(7), Some(15));
        assert_eq!(slot_irq(8), None);
        // Legacy ISA lines that a PCI/IDE/PS-2-less microVM leaves free:
        // never the 8250s (3, 4), the RTC (8) or the ACPI SCI (9).
        for irq in MMIO_IRQS {
            assert!(irq < 16);
            assert!(![3, 4, 8, 9].contains(&irq));
        }
        assert_eq!(MMIO_SLOT_SIZE, 0x1000);
    }

    #[test]
    fn attach_rejects_out_of_range_and_occupied_slots() {
        let mut bus = MmioBus::new();
        let block = || BlockDevice::new(Box::new(MemoryDisk::new(512).unwrap())).unwrap();
        assert_eq!(
            bus.attach_block(MMIO_MAX_SLOTS, block())
                .err()
                .unwrap()
                .code(),
            "invalid_input"
        );
        bus.attach_block(3, block()).unwrap();
        assert_eq!(
            bus.attach_block(3, block()).err().unwrap().code(),
            "conflict"
        );
        assert_eq!(bus.attached_slots(), vec![3]);
    }

    #[test]
    fn block_slot_identifies_as_modern_virtio_mmio() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        attach_block(&mut bus, MemoryDisk::new(4096).unwrap()).unwrap();
        assert_eq!(read_reg(&mut bus, 0, 0x000), VIRTIO_MMIO_MAGIC);
        assert_eq!(read_reg(&mut bus, 0, 0x004), VIRTIO_MMIO_VERSION);
        assert_eq!(read_reg(&mut bus, 0, 0x008), DEVICE_TYPE_BLOCK);
        assert_eq!(read_reg(&mut bus, 0, 0x00c), VIRTIO_VENDOR_ID);
        // Spec offsets: 0x010 is the DeviceFeatures data register and 0x014
        // is DeviceFeaturesSel. Virtio 1 (modern) requires VERSION_1 (bit 32,
        // i.e. bit 0 of the high word).
        assert_eq!(read_reg(&mut bus, 0, 0x010), 0x0a46, "low feature word");
        write_reg(&mut bus, 0, 0x014, 1, &mem); // DeviceFeaturesSel = high word
        assert_ne!(read_reg(&mut bus, 0, 0x010) & 1, 0, "VERSION_1 offered");
        // Block config space exposes capacity (8 sectors) at config offset 0.
        let mut cap = [0u8; 8];
        bus.read(base(0) + 0x100, &mut cap);
        assert_eq!(u64::from_le_bytes(cap), 8);
    }

    #[test]
    fn console_slot_identifies_as_console() {
        let mut bus = MmioBus::new();
        bus.attach_console(1, ConsoleDevice::new(1024)).unwrap();
        let mut id = [0u8; 4];
        bus.read(base(1) + 0x008, &mut id);
        assert_eq!(u32::from_le_bytes(id), DEVICE_TYPE_CONSOLE);
        assert_eq!(read_reg(&mut bus, 0, 0x008), 0, "empty slot reads zero");
    }

    #[test]
    fn unassigned_and_out_of_range_accesses_are_inert() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x1000);
        // Before the bus base, between slots beyond the map, and an empty slot.
        for addr in [0u64, 0xcfff_f000, 0xd000_8000, 0xffff_0000] {
            let mut buf = [0xffu8; 4];
            bus.read(addr, &mut buf);
            assert_eq!(buf, [0u8; 4], "read at {addr:#x}");
            bus.write(addr, &[1, 2, 3, 4], &mem);
        }
        // An access that would cross the end of a slot.
        let mut buf = [0xffu8; 8];
        bus.read(base(0) + 0x0ffc, &mut buf);
        assert_eq!(buf, [0u8; 8]);
        // Attaching at slot 0 then reading past it must not leak into slot 1.
        attach_block(&mut bus, MemoryDisk::new(4096).unwrap()).unwrap();
        let mut wide = [0xffu8; 8];
        bus.read(base(0) + 0x0ff8, &mut wide);
        assert_eq!(wide, [0u8; 8]);
    }

    #[test]
    fn narrow_reads_extract_register_bytes() {
        let mut bus = MmioBus::new();
        attach_block(&mut bus, MemoryDisk::new(4096).unwrap()).unwrap();
        // Magic "virt" little-endian at register 0x000: v=0x76, i=0x69, r=0x72, t=0x74.
        let mut byte = [0u8; 1];
        bus.read(base(0), &mut byte);
        assert_eq!(byte[0], b'v');
        bus.read(base(0) + 2, &mut byte);
        assert_eq!(byte[0], b'r');
        let mut half = [0u8; 2];
        bus.read(base(0) + 2, &mut half);
        assert_eq!(u16::from_le_bytes(half), 0x7472);
        // Version register (0x004) read as bytes.
        bus.read(base(0) + 4, &mut half);
        assert_eq!(u16::from_le_bytes(half), VIRTIO_MMIO_VERSION as u16);
    }

    #[test]
    fn block_request_through_mmio_completes_and_raises_irq() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        let mut disk = MemoryDisk::new(4096).unwrap();
        disk.write_at(1024, b"MMIO-ROUNDTRIP-1").unwrap();
        attach_block(&mut bus, disk).unwrap();
        handshake(&mut bus, 0, &mem);
        configure_queue0(&mut bus, 0, 8, &mem);

        let header = BlockIoLayout::new(VIRTIO_BLK_T_IN, 2);
        mem.write_bytes(SCRATCH, &header.header).unwrap();
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: SCRATCH,
                len: 16,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 16,
            &Descriptor {
                addr: DATA,
                len: 16,
                flags: VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                next: 2,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 32,
            &Descriptor {
                addr: STATUS,
                len: 1,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish(&mem, 1, &[0]);

        // No interrupt before the notify.
        assert_eq!(read_reg(&mut bus, 0, 0x060), 0);
        write_reg(&mut bus, 0, 0x050, 0, &mem); // QueueNotify 0

        let mut got = [0u8; 16];
        mem.read_bytes(DATA, &mut got).unwrap();
        assert_eq!(&got, b"MMIO-ROUNDTRIP-1");
        let mut status = [0u8; 1];
        mem.read_bytes(STATUS, &mut status).unwrap();
        assert_eq!(status[0], VIRTIO_BLK_S_OK);
        let mut used_idx = [0u8; 2];
        mem.read_bytes(USED + 2, &mut used_idx).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx), 1);
        // Interrupt status is raised and mapped onto the slot's IRQ bitmap.
        assert_eq!(read_reg(&mut bus, 0, 0x060), INTERRUPT_QUEUE);
        assert!(bus.irq_level(0));
        assert_eq!(bus.irq_bitmap(), 1);
        // Acknowledge clears it.
        write_reg(&mut bus, 0, 0x064, INTERRUPT_QUEUE, &mem);
        assert_eq!(read_reg(&mut bus, 0, 0x060), 0);
        assert!(!bus.irq_level(0));
        assert_eq!(bus.irq_bitmap(), 0);
    }

    #[test]
    fn block_queue_progress_survives_repeated_notifies() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        let mut disk = MemoryDisk::new(4096).unwrap();
        disk.write_at(0, b"FIRST-SECTOR-01").unwrap();
        disk.write_at(512, b"SECOND-SECTOR-2").unwrap();
        attach_block(&mut bus, disk).unwrap();
        handshake(&mut bus, 0, &mem);
        configure_queue0(&mut bus, 0, 8, &mem);

        for (request, sector, want) in [
            (0u16, 1u64, &b"SECOND-SECTOR-2"[..]),
            (1, 0, &b"FIRST-SECTOR-01"[..]),
        ] {
            let header = BlockIoLayout::new(VIRTIO_BLK_T_IN, sector);
            mem.write_bytes(SCRATCH, &header.header).unwrap();
            write_descriptor(
                &mem,
                DESC,
                &Descriptor {
                    addr: SCRATCH,
                    len: 16,
                    flags: VIRTQ_DESC_F_NEXT,
                    next: 1,
                },
            )
            .unwrap();
            write_descriptor(
                &mem,
                DESC + 16,
                &Descriptor {
                    addr: DATA,
                    len: 16,
                    flags: VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                    next: 2,
                },
            )
            .unwrap();
            write_descriptor(
                &mem,
                DESC + 32,
                &Descriptor {
                    addr: STATUS,
                    len: 1,
                    flags: VIRTQ_DESC_F_WRITE,
                    next: 0,
                },
            )
            .unwrap();
            publish(&mem, request + 1, &[0]);
            write_reg(&mut bus, 0, 0x050, 0, &mem);
            let mut got = [0u8; 16];
            mem.read_bytes(DATA, &mut got).unwrap();
            assert_eq!(&got[..want.len()], want, "request {request}");
            let mut used_idx = [0u8; 2];
            mem.read_bytes(USED + 2, &mut used_idx).unwrap();
            assert_eq!(u16::from_le_bytes(used_idx), request + 1);
        }
    }

    #[test]
    fn device_reset_clears_transport_and_queue_state() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        attach_block(&mut bus, MemoryDisk::new(4096).unwrap()).unwrap();
        handshake(&mut bus, 0, &mem);
        configure_queue0(&mut bus, 0, 8, &mem);
        let header = BlockIoLayout::new(VIRTIO_BLK_T_IN, 0);
        mem.write_bytes(SCRATCH, &header.header).unwrap();
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: SCRATCH,
                len: 16,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 16,
            &Descriptor {
                addr: DATA,
                len: 16,
                flags: VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
                next: 2,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 32,
            &Descriptor {
                addr: STATUS,
                len: 1,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish(&mem, 1, &[0]);
        write_reg(&mut bus, 0, 0x050, 0, &mem);
        assert!(bus.irq_level(0));

        write_reg(&mut bus, 0, 0x070, 0, &mem); // Status = 0 resets
        assert_eq!(read_reg(&mut bus, 0, 0x070), 0);
        assert_eq!(read_reg(&mut bus, 0, 0x060), 0, "interrupt status cleared");
        assert_eq!(bus.irq_bitmap(), 0);
        // QueueReady reads 0 after reset and must be reprogrammed.
        assert_eq!(read_reg(&mut bus, 0, 0x044), 0);

        // Bus-level reset does the same for every attached device.
        handshake(&mut bus, 0, &mem);
        configure_queue0(&mut bus, 0, 8, &mem);
        bus.reset();
        assert_eq!(read_reg(&mut bus, 0, 0x070), 0);
        assert_eq!(read_reg(&mut bus, 0, 0x044), 0);
    }

    fn console_transmit_descriptor(mem: &SharedMem, msg: &[u8]) {
        mem.write_bytes(SCRATCH, msg).unwrap();
        write_descriptor(
            mem,
            DESC,
            &Descriptor {
                addr: SCRATCH,
                len: msg.len() as u32,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
    }

    #[test]
    fn console_transmit_through_mmio_reaches_host_output() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        bus.attach_console(1, ConsoleDevice::new(4096)).unwrap();
        handshake(&mut bus, 1, &mem);
        configure_queue0(&mut bus, 1, 8, &mem);
        // Transmit queue is index 1: re-point queue 1 at the same rings.
        write_reg(&mut bus, 1, 0x030, 1, &mem);
        write_reg(&mut bus, 1, 0x038, 8, &mem);
        write_reg(&mut bus, 1, 0x080, DESC as u32, &mem);
        write_reg(&mut bus, 1, 0x084, (DESC >> 32) as u32, &mem);
        write_reg(&mut bus, 1, 0x090, AVAIL as u32, &mem);
        write_reg(&mut bus, 1, 0x094, (AVAIL >> 32) as u32, &mem);
        write_reg(&mut bus, 1, 0x0a0, USED as u32, &mem);
        write_reg(&mut bus, 1, 0x0a4, (USED >> 32) as u32, &mem);
        write_reg(&mut bus, 1, 0x044, 1, &mem);
        console_transmit_descriptor(&mem, b"hello virtio-console\n");
        publish(&mem, 1, &[0]);
        write_reg(&mut bus, 1, 0x050, 1, &mem); // notify queue 1

        let console = bus.device(1).unwrap().console().unwrap();
        assert_eq!(console.output(), "hello virtio-console\n");
        let mut used_idx = [0u8; 2];
        mem.read_bytes(USED + 2, &mut used_idx).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx), 1);
        assert_eq!(read_reg(&mut bus, 1, 0x060), INTERRUPT_QUEUE);
        assert_eq!(bus.irq_bitmap(), 1 << 1);
    }

    #[test]
    fn console_receive_notify_without_input_leaves_buffers_queued() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        bus.attach_console(1, ConsoleDevice::new(4096)).unwrap();
        handshake(&mut bus, 1, &mem);
        configure_queue0(&mut bus, 1, 8, &mem); // queue 0 = receive
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: DATA,
                len: 64,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish(&mem, 1, &[0]);
        write_reg(&mut bus, 1, 0x050, 0, &mem);
        // Nothing was consumed, so the driver sees no interrupt and no used entry.
        let mut used_idx = [0xffu8; 2];
        mem.read_bytes(USED + 2, &mut used_idx).unwrap();
        assert_eq!(u16::from_le_bytes(used_idx), 0);
        assert_eq!(read_reg(&mut bus, 1, 0x060), 0);
        assert!(!bus.irq_level(1));
    }

    #[test]
    fn status_handshake_rejects_features_ok_without_driver() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x1000);
        attach_block(&mut bus, MemoryDisk::new(4096).unwrap()).unwrap();
        write_reg(&mut bus, 0, 0x070, 1, &mem); // ACKNOWLEDGE
        write_reg(&mut bus, 0, 0x070, 9, &mem); // ACKNOWLEDGE | FEATURES_OK
        let status = read_reg(&mut bus, 0, 0x070);
        assert_eq!(status & 8, 0, "FEATURES_OK rejected without DRIVER");
    }
    #[test]
    fn net_slot_identifies_and_serves_config_space() {
        let config = aemu_net::UserNetConfig::default();
        let backend = UserNetBackend::new(config);
        let mac = backend.mac();
        let mut bus = MmioBus::new();
        bus.attach_net(4, NetDevice::new(mac, 1500, backend))
            .unwrap();
        assert_eq!(bus.attached_slots(), vec![4]);
        assert_eq!(
            read_reg(&mut bus, 4, 0x008),
            aemu_virtio::mmio::DEVICE_TYPE_NET
        );
        assert!(bus.net(4).is_some());
        assert!(bus.net(0).is_none());
        assert!(bus.gpu(4).is_none());
        assert!(format!("{:?}", bus.device(4).unwrap()).contains("Net"));
        // Config space offset 0x100 exposes the MAC address.
        let mut mac_bytes = [0u8; 6];
        bus.read(
            base(4) + aemu_virtio::mmio::MMIO_CONFIG_OFFSET,
            &mut mac_bytes,
        );
        assert_eq!(mac_bytes, mac.0);
        // Second attach conflicts.
        let backend = UserNetBackend::new(aemu_net::UserNetConfig::default());
        let mac = backend.mac();
        assert!(
            bus.attach_net(4, NetDevice::new(mac, 1500, backend))
                .is_err()
        );
    }

    #[test]
    fn gpu_and_input_slots_identify_and_expose_accessors() {
        let mut bus = MmioBus::new();
        bus.attach_gpu(2, GpuDevice::new(720, 1280).unwrap())
            .unwrap();
        bus.attach_input(3, InputDevice::new(720, 1280).unwrap())
            .unwrap();
        assert_eq!(bus.attached_slots(), vec![2, 3]);
        // Device type register (0x008) reads the virtio device ids.
        assert_eq!(read_reg(&mut bus, 2, 0x008), DEVICE_TYPE_GPU);
        assert_eq!(read_reg(&mut bus, 3, 0x008), DEVICE_TYPE_INPUT);
        assert_eq!(
            bus.device(2).unwrap().device_type(),
            DEVICE_TYPE_GPU,
            "device() covers Gpu"
        );
        assert_eq!(
            bus.device(3).unwrap().device_type(),
            DEVICE_TYPE_INPUT,
            "device() covers Input"
        );
        // Typed accessors only match the right device kind.
        assert!(bus.gpu(2).is_some());
        assert!(bus.input(2).is_none());
        assert!(bus.input(3).is_some());
        assert!(bus.gpu(3).is_none());
        assert!(bus.gpu(0).is_none());
        // Mutable accessors reach the same device the transport drives.
        assert!(bus.gpu_mut(2).unwrap().queue_mut(0).is_some());
        assert!(bus.gpu_mut(2).is_some());
        bus.input_mut(3).unwrap().queue_key("A", true).unwrap();
        assert_eq!(bus.input(3).unwrap().pending_events(), 2);
        // Formatting covers the new variants.
        assert!(format!("{:?}", bus.device(2).unwrap()).contains("Gpu"));
        assert!(format!("{:?}", bus.device(3).unwrap()).contains("Input"));
    }

    #[test]
    fn gpu_control_command_through_mmio_completes_and_raises_irq() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        bus.attach_gpu(2, GpuDevice::new(720, 1280).unwrap())
            .unwrap();
        handshake(&mut bus, 2, &mem);
        configure_queue0(&mut bus, 2, 8, &mem);

        // GET_DISPLAY_INFO: 24-byte request + 408-byte response buffer.
        let mut request = [0u8; 24];
        request[..4].copy_from_slice(&GPU_CMD_GET_DISPLAY_INFO.to_le_bytes());
        mem.write_bytes(SCRATCH, &request).unwrap();
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: SCRATCH,
                len: 24,
                flags: VIRTQ_DESC_F_NEXT,
                next: 1,
            },
        )
        .unwrap();
        write_descriptor(
            &mem,
            DESC + 16,
            &Descriptor {
                addr: DATA,
                len: 408,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish(&mem, 1, &[0]);

        assert_eq!(read_reg(&mut bus, 2, 0x060), 0, "no irq before notify");
        write_reg(&mut bus, 2, 0x050, 0, &mem); // QueueNotify 0
        assert_eq!(read_reg(&mut bus, 2, 0x060), INTERRUPT_QUEUE);
        assert!(bus.irq_level(2));
        assert_eq!(bus.irq_bitmap(), 1 << 2);
        let mut hdr = [0u8; 8];
        mem.read_bytes(DATA, &mut hdr).unwrap();
        assert_eq!(
            u32::from_le_bytes(hdr[..4].try_into().unwrap()),
            GPU_RESP_OK_DISPLAY_INFO
        );
        // Acknowledge clears status; resetting the device clears it too.
        write_reg(&mut bus, 2, 0x064, INTERRUPT_QUEUE, &mem);
        assert!(!bus.irq_level(2));
        assert!(bus.device_mut(2).is_some());
        bus.write(base(2) + 0x070, &[0u8; 4], &mem);
        assert_eq!(read_reg(&mut bus, 2, 0x060), 0);
        assert!(!bus.irq_level(2));
    }

    #[test]
    fn input_events_flow_through_mmio_only_when_pending() {
        let mut bus = MmioBus::new();
        let mem = SharedMem::new(0x10_0000);
        bus.attach_input(3, InputDevice::new(720, 1280).unwrap())
            .unwrap();
        handshake(&mut bus, 3, &mem);
        configure_queue0(&mut bus, 3, 8, &mem);

        // Event queue buffer: 8 readable events.
        write_descriptor(
            &mem,
            DESC,
            &Descriptor {
                addr: DATA,
                len: 64,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        publish(&mem, 1, &[0]);

        // No pending input: notify leaves the buffer untouched, no interrupt.
        write_reg(&mut bus, 3, 0x050, 0, &mem);
        assert_eq!(read_reg(&mut bus, 3, 0x060), 0);
        assert!(!bus.irq_level(3));
        let mut used = [0u8; 2];
        mem.read_bytes(USED + 2, &mut used).unwrap();
        assert_eq!(u16::from_le_bytes(used), 0);

        // Queue key press; notify delivers key + SYN and raises the IRQ.
        bus.input_mut(3).unwrap().queue_key("A", true).unwrap();
        write_reg(&mut bus, 3, 0x050, 0, &mem);
        assert_eq!(read_reg(&mut bus, 3, 0x060), INTERRUPT_QUEUE);
        assert!(bus.irq_level(3));
        assert_eq!(bus.irq_bitmap(), 1 << 3);
        mem.read_bytes(USED + 2, &mut used).unwrap();
        assert_eq!(u16::from_le_bytes(used), 1);
        let mut events = [0u8; 16];
        mem.read_bytes(DATA, &mut events).unwrap();
        let kind = u16::from_le_bytes(events[0..2].try_into().unwrap());
        let value = u32::from_le_bytes(events[4..8].try_into().unwrap());
        assert_eq!(kind, aemu_virtio::input::EV_KEY);
        assert_eq!(value, 1, "key pressed");
        let syn = u16::from_le_bytes(events[8..10].try_into().unwrap());
        assert_eq!(syn, aemu_virtio::input::EV_SYN);
    }
}
