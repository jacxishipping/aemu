use crate::queue::VirtQueue;
use aemu_core::{AemuError, Result};

/// Modern (version 2) virtio-mmio magic value: ASCII "virt".
pub const VIRTIO_MMIO_MAGIC: u32 = 0x7472_6976;
/// Modern virtio-mmio transport version implemented here.
pub const VIRTIO_MMIO_VERSION: u32 = 2;
/// Virtio vendor id (the PCI SIG vendor id used by MMIO transports).
pub const VIRTIO_VENDOR_ID: u32 = 0x554d_4551;
pub const VIRTIO_MMIO_QUEUE_NUM_MAX: u32 = 1024;

/// Device status bits from the virtio specification.
pub const STATUS_ACKNOWLEDGE: u32 = 1;
pub const STATUS_DRIVER: u32 = 2;
pub const STATUS_DRIVER_OK: u32 = 4;
pub const STATUS_FEATURES_OK: u32 = 8;
pub const STATUS_DEVICE_NEEDS_RESET: u32 = 64;
pub const STATUS_FAILED: u32 = 128;
pub const STATUS_MASK: u32 = STATUS_ACKNOWLEDGE
    | STATUS_DRIVER
    | STATUS_DRIVER_OK
    | STATUS_FEATURES_OK
    | STATUS_DEVICE_NEEDS_RESET
    | STATUS_FAILED;

/// Common virtio feature bits (low 32-bit space).
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

/// Virtio device type ids.
pub const DEVICE_TYPE_NET: u32 = 1;
pub const DEVICE_TYPE_BLOCK: u32 = 2;
pub const DEVICE_TYPE_CONSOLE: u32 = 3;
pub const DEVICE_TYPE_GPU: u32 = 16;
pub const DEVICE_TYPE_INPUT: u32 = 18;

/// Sizes and offsets of the MMIO register block.
pub const MMIO_REGION_SIZE: u64 = 0x1000;
/// Byte offset where device-specific configuration starts.
pub const MMIO_CONFIG_OFFSET: u64 = 0x100;

const REG_MAGIC: u64 = 0x000;
const REG_VERSION: u64 = 0x004;
const REG_DEVICE_ID: u64 = 0x008;
const REG_VENDOR_ID: u64 = 0x00c;
const REG_DEVICE_FEATURES: u64 = 0x010;
const REG_DEVICE_FEATURES_SEL: u64 = 0x014;
const REG_DRIVER_FEATURES: u64 = 0x020;
const REG_DRIVER_FEATURES_SEL: u64 = 0x024;
const REG_QUEUE_SEL: u64 = 0x030;
const REG_QUEUE_NUM_MAX: u64 = 0x034;
const REG_QUEUE_NUM: u64 = 0x038;
const REG_QUEUE_READY: u64 = 0x044;
const REG_QUEUE_NOTIFY: u64 = 0x050;
const REG_INTERRUPT_STATUS: u64 = 0x060;
const REG_INTERRUPT_ACK: u64 = 0x064;
const REG_STATUS: u64 = 0x070;
const REG_QUEUE_DESC_LOW: u64 = 0x080;
const REG_QUEUE_DESC_HIGH: u64 = 0x084;
const REG_QUEUE_DRIVER_LOW: u64 = 0x090;
const REG_QUEUE_DRIVER_HIGH: u64 = 0x094;
const REG_QUEUE_DEVICE_LOW: u64 = 0x0a0;
const REG_QUEUE_DEVICE_HIGH: u64 = 0x0a4;
const REG_CONFIG_GENERATION: u64 = 0x0fc;

/// Host interrupt source asserted through `interrupt_status`.
pub const INTERRUPT_QUEUE: u32 = 1;
#[allow(dead_code)]
pub const INTERRUPT_CONFIG: u32 = 2;

/// Side effects produced while handling an MMIO access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmioEvent {
    /// Driver wrote the queue index to `QueueNotify`; the device should
    /// process that queue and later call [`VirtioMmio::raise_interrupt`].
    QueueNotify(u16),
    /// Driver reset the device by writing status 0.
    Reset,
}

/// Virtio device-specific operations glued to the MMIO transport.
pub trait VirtioDevice {
    /// Device type id (e.g. 2 for block, 3 for console).
    fn device_type(&self) -> u32;
    /// Device-specific feature bits (low 32 bits plus optional high bits).
    fn device_features(&self) -> u64 {
        0
    }
    /// Called before the queue geometry of `index` changes.
    fn queue_reset(&mut self, _index: usize) {}
    /// Called when the driver notifies `index`.
    fn queue_notify(&mut self, _index: usize) -> Result<()> {
        Ok(())
    }
    /// Number of queues the device uses (1 for block, 2+ for console).
    fn queue_count(&self) -> usize;
    /// Read `size` bytes at `offset` from the device-specific config space.
    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()>;
    /// Write `data` at `offset` into the device-specific config space.
    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()>;
    /// Called on device reset (status 0).
    fn reset(&mut self);
}

/// Virtio MMIO transport register block (modern virtio-mmio v2).
///
/// Handles the generic register protocol: feature negotiation, queue setup,
/// status handshake, interrupt status/ack and config-space forwarding. The
/// driver is expected to write 32-bit values to aligned registers; narrower
/// accesses are accepted and masked so unit tests can probe individual fields.
#[derive(Debug, Clone)]
pub struct VirtioMmio<D: VirtioDevice> {
    device: D,
    device_features_sel: u32,
    driver_features_sel: u32,
    driver_features: [u32; 2],
    queue_sel: u16,
    queues: Vec<VirtQueue>,
    status: u32,
    interrupt_status: u32,
    config_generation: u32,
}

impl<D: VirtioDevice> VirtioMmio<D> {
    pub fn new(device: D) -> Self {
        let queue_count = device.queue_count().max(1);
        Self {
            device,
            device_features_sel: 0,
            driver_features_sel: 0,
            driver_features: [0; 2],
            queue_sel: 0,
            queues: vec![VirtQueue::default(); queue_count],
            status: 0,
            interrupt_status: 0,
            config_generation: 0,
        }
    }

    pub fn device(&self) -> &D {
        &self.device
    }

    pub fn device_mut(&mut self) -> &mut D {
        &mut self.device
    }

    pub fn status(&self) -> u32 {
        self.status
    }

    pub fn interrupt_status(&self) -> u32 {
        self.interrupt_status
    }

    /// Assert host interrupt bits (OR-ed into `interrupt_status`).
    pub fn raise_interrupt(&mut self, bits: u32) {
        self.interrupt_status |= bits & (INTERRUPT_QUEUE | INTERRUPT_CONFIG);
    }

    /// True when the device is ready to process queues.
    pub fn driver_ok(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0
    }

    pub fn queue(&self, index: usize) -> Option<&VirtQueue> {
        self.queues.get(index)
    }

    pub fn queues(&self) -> &[VirtQueue] {
        &self.queues
    }

    pub fn selected_queue(&self) -> Option<&VirtQueue> {
        self.queues.get(self.queue_sel as usize)
    }

    /// Negotiated feature bits after masking with device features.
    pub fn negotiated_features(&self) -> u64 {
        (u64::from(self.driver_features[0]) | (u64::from(self.driver_features[1]) << 32))
            & self.device.device_features()
    }

    /// Byte-wise MMIO read. `offset` is relative to the transport base.
    pub fn read(&mut self, offset: u64, size: usize, out: &mut [u8]) -> Result<()> {
        if out.len() < size {
            return Err(AemuError::InvalidInput(
                "MMIO read buffer shorter than requested access size".to_string(),
            ));
        }
        if offset >= MMIO_CONFIG_OFFSET {
            if offset + size as u64 > MMIO_REGION_SIZE {
                return Err(AemuError::InvalidInput(format!(
                    "virtio MMIO read at {offset:#x} size {size} crosses region end"
                )));
            }
            return self
                .device
                .read_config((offset - MMIO_CONFIG_OFFSET) as u32, &mut out[..size]);
        }
        if offset % 4 != 0 || size != 4 {
            return Err(AemuError::Unsupported(format!(
                "virtio MMIO registers require aligned 4-byte accesses (offset {offset:#x}, size {size})"
            )));
        }
        let value = self.read_reg(offset)?;
        out[..4].copy_from_slice(&value.to_le_bytes());
        Ok(())
    }

    /// Byte-wise MMIO write, returning any side effect for the caller.
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<Option<MmioEvent>> {
        if offset >= MMIO_CONFIG_OFFSET {
            if offset + data.len() as u64 > MMIO_REGION_SIZE {
                return Err(AemuError::InvalidInput(format!(
                    "virtio MMIO write at {offset:#x} size {} crosses region end",
                    data.len()
                )));
            }
            self.device
                .write_config((offset - MMIO_CONFIG_OFFSET) as u32, data)?;
            return Ok(None);
        }
        if offset % 4 != 0 || data.len() != 4 {
            return Err(AemuError::Unsupported(format!(
                "virtio MMIO registers require aligned 4-byte accesses (offset {offset:#x}, size {})",
                data.len()
            )));
        }
        let value = u32::from_le_bytes(data[..4].try_into().unwrap());
        self.write_reg(offset, value)
    }

    fn read_reg(&self, offset: u64) -> Result<u32> {
        let value = match offset {
            REG_MAGIC => VIRTIO_MMIO_MAGIC,
            REG_VERSION => VIRTIO_MMIO_VERSION,
            REG_DEVICE_ID => self.device.device_type(),
            REG_VENDOR_ID => VIRTIO_VENDOR_ID,
            REG_DEVICE_FEATURES => {
                let features = self.device.device_features();
                if self.device_features_sel == 0 {
                    features as u32
                } else if self.device_features_sel == 1 {
                    (features >> 32) as u32
                } else {
                    0
                }
            }
            REG_QUEUE_SEL => u32::from(self.queue_sel),
            REG_QUEUE_NUM_MAX => {
                if self.selected_queue_index().is_some() {
                    VIRTIO_MMIO_QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            REG_QUEUE_NUM => self
                .selected_queue()
                .map(|q| u32::from(q.size))
                .unwrap_or(0),
            REG_QUEUE_READY => self
                .selected_queue()
                .map(|q| u32::from(q.ready))
                .unwrap_or(0),
            REG_INTERRUPT_STATUS => self.interrupt_status,
            REG_STATUS => self.status,
            REG_QUEUE_DESC_LOW => self
                .selected_queue()
                .map(|q| q.desc_addr as u32)
                .unwrap_or(0),
            REG_QUEUE_DESC_HIGH => self
                .selected_queue()
                .map(|q| (q.desc_addr >> 32) as u32)
                .unwrap_or(0),
            REG_QUEUE_DRIVER_LOW => self
                .selected_queue()
                .map(|q| q.avail_addr as u32)
                .unwrap_or(0),
            REG_QUEUE_DRIVER_HIGH => self
                .selected_queue()
                .map(|q| (q.avail_addr >> 32) as u32)
                .unwrap_or(0),
            REG_QUEUE_DEVICE_LOW => self
                .selected_queue()
                .map(|q| q.used_addr as u32)
                .unwrap_or(0),
            REG_QUEUE_DEVICE_HIGH => self
                .selected_queue()
                .map(|q| (q.used_addr >> 32) as u32)
                .unwrap_or(0),
            REG_CONFIG_GENERATION => self.config_generation,
            REG_DEVICE_FEATURES_SEL | REG_DRIVER_FEATURES_SEL | REG_DRIVER_FEATURES => 0,
            _ => {
                return Err(AemuError::InvalidInput(format!(
                    "unmapped virtio MMIO register read at {offset:#x}"
                )));
            }
        };
        Ok(value)
    }

    fn write_reg(&mut self, offset: u64, value: u32) -> Result<Option<MmioEvent>> {
        match offset {
            REG_DEVICE_FEATURES_SEL => self.device_features_sel = value,
            REG_DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            REG_DRIVER_FEATURES => {
                if self.driver_features_sel < 2 {
                    self.driver_features[self.driver_features_sel as usize] = value;
                }
            }
            REG_QUEUE_SEL => {
                let index = value;
                if index >= self.queues.len() as u32 {
                    // The driver probes how many queues exist by selecting
                    // increasing indices and observing QueueNumMax == 0.
                    self.queue_sel = u16::MAX;
                } else {
                    self.queue_sel = index as u16;
                }
            }
            REG_QUEUE_NUM => {
                if let Some(index) = self.selected_queue_index() {
                    if self.queues[index].ready {
                        return Err(AemuError::Conflict(
                            "cannot change QueueNum of a ready queue".to_string(),
                        ));
                    }
                    if value != 0 && (!value.is_power_of_two() || value > VIRTIO_MMIO_QUEUE_NUM_MAX)
                    {
                        return Err(AemuError::InvalidInput(format!(
                            "QueueNum {value} must be a power of two <= {VIRTIO_MMIO_QUEUE_NUM_MAX}"
                        )));
                    }
                    self.queues[index].size = value as u16;
                }
            }
            REG_QUEUE_READY => {
                let index = self.selected_queue_index().ok_or_else(|| {
                    AemuError::InvalidInput(
                        "QueueReady written with no valid queue selected".to_string(),
                    )
                })?;
                {
                    let ready = value & 1 != 0;
                    if ready {
                        let q = &self.queues[index];
                        if q.size == 0 {
                            return Err(AemuError::InvalidInput(
                                "QueueReady set before QueueNum".to_string(),
                            ));
                        }
                        if q.desc_addr == 0 || q.avail_addr == 0 || q.used_addr == 0 {
                            return Err(AemuError::InvalidInput(
                                "QueueReady set before queue addresses".to_string(),
                            ));
                        }
                        if self.queues[index].ready {
                            return Err(AemuError::Conflict("queue is already ready".to_string()));
                        }
                        self.device.queue_reset(index);
                    }
                    self.queues[index].set_ready(ready)?;
                }
            }
            REG_QUEUE_NOTIFY => {
                let index = value as usize;
                if index >= self.queues.len() {
                    return Err(AemuError::InvalidInput(format!(
                        "queue notify for unknown queue {index}"
                    )));
                }
                return Ok(Some(MmioEvent::QueueNotify(index as u16)));
            }
            REG_INTERRUPT_ACK => {
                self.interrupt_status &= !(value & (INTERRUPT_QUEUE | INTERRUPT_CONFIG));
            }
            REG_STATUS => {
                if value == 0 {
                    self.reset_transport();
                    return Ok(Some(MmioEvent::Reset));
                }
                if value & STATUS_MASK != value {
                    return Err(AemuError::InvalidInput(format!(
                        "invalid device status {value:#x}"
                    )));
                }
                let old = self.status;
                if old & STATUS_DEVICE_NEEDS_RESET != 0 && value & STATUS_DEVICE_NEEDS_RESET == 0 {
                    return Err(AemuError::Conflict(
                        "device needs reset before status can be changed".to_string(),
                    ));
                }
                if value & STATUS_FEATURES_OK != 0
                    && (value & STATUS_ACKNOWLEDGE == 0 || value & STATUS_DRIVER == 0)
                {
                    return Err(AemuError::InvalidInput(
                        "FEATURES_OK requires ACKNOWLEDGE and DRIVER".to_string(),
                    ));
                }
                if value & STATUS_DRIVER_OK != 0 && value & STATUS_FEATURES_OK == 0 {
                    return Err(AemuError::InvalidInput(
                        "DRIVER_OK requires FEATURES_OK".to_string(),
                    ));
                }
                if old & STATUS_FEATURES_OK == 0 && value & STATUS_FEATURES_OK != 0 {
                    let requested = u64::from(self.driver_features[0])
                        | (u64::from(self.driver_features[1]) << 32);
                    let unsupported = requested & !self.device.device_features();
                    if unsupported != 0 {
                        // Clearing FEATURES_OK tells the driver negotiation failed.
                        self.status = value & !STATUS_FEATURES_OK;
                        return Ok(None);
                    }
                }
                self.status = value;
            }
            _ if (0x080..=0x0ac).contains(&offset) => {
                if let Some(index) = self.selected_queue_index() {
                    if self.queues[index].ready {
                        return Err(AemuError::Conflict(
                            "cannot change addresses of a ready queue".to_string(),
                        ));
                    }
                    let q = &mut self.queues[index];
                    match offset {
                        REG_QUEUE_DESC_LOW => set_low(&mut q.desc_addr, value),
                        REG_QUEUE_DESC_HIGH => set_high(&mut q.desc_addr, value),
                        REG_QUEUE_DRIVER_LOW => set_low(&mut q.avail_addr, value),
                        REG_QUEUE_DRIVER_HIGH => set_high(&mut q.avail_addr, value),
                        REG_QUEUE_DEVICE_LOW => set_low(&mut q.used_addr, value),
                        REG_QUEUE_DEVICE_HIGH => set_high(&mut q.used_addr, value),
                        _ => {}
                    }
                }
            }
            REG_MAGIC | REG_VERSION | REG_DEVICE_ID | REG_VENDOR_ID => {
                // Read-only identification registers ignore writes.
            }
            _ => {
                return Err(AemuError::InvalidInput(format!(
                    "unmapped virtio MMIO register write at {offset:#x}"
                )));
            }
        }
        Ok(None)
    }

    fn selected_queue_index(&self) -> Option<usize> {
        let index = self.queue_sel as usize;
        if index < self.queues.len() {
            Some(index)
        } else {
            None
        }
    }

    fn reset_transport(&mut self) {
        for (index, queue) in self.queues.iter_mut().enumerate() {
            *queue = VirtQueue::default();
            self.device.queue_reset(index);
        }
        self.status = 0;
        self.interrupt_status = 0;
        self.driver_features = [0; 2];
        self.driver_features_sel = 0;
        self.device_features_sel = 0;
        self.queue_sel = 0;
        self.device.reset();
    }
}

fn set_low(addr: &mut u64, value: u32) {
    *addr = (*addr & !0xffff_ffff) | u64::from(value);
}

fn set_high(addr: &mut u64, value: u32) {
    *addr = (*addr & 0xffff_ffff) | (u64::from(value) << 32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct DummyDevice {
        notified: Vec<usize>,
        config: Vec<u8>,
        resets: usize,
    }

    impl VirtioDevice for DummyDevice {
        fn device_type(&self) -> u32 {
            DEVICE_TYPE_BLOCK
        }
        fn device_features(&self) -> u64 {
            0x1234_5678_9abc_def0 & !(1 << 50)
        }
        fn queue_notify(&mut self, index: usize) -> Result<()> {
            self.notified.push(index);
            Ok(())
        }
        fn queue_count(&self) -> usize {
            2
        }
        fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
            let start = offset as usize;
            let slice = self
                .config
                .get(start..start + buf.len())
                .ok_or_else(|| AemuError::InvalidInput("config read out of range".to_string()))?;
            buf.copy_from_slice(slice);
            Ok(())
        }
        fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
            let start = offset as usize;
            let slice = self
                .config
                .get_mut(start..start + data.len())
                .ok_or_else(|| AemuError::InvalidInput("config write out of range".to_string()))?;
            slice.copy_from_slice(data);
            Ok(())
        }
        fn reset(&mut self) {
            self.resets += 1;
        }
    }

    fn read_u32(dev: &mut VirtioMmio<DummyDevice>, offset: u64) -> u32 {
        let mut buf = [0u8; 4];
        dev.read(offset, 4, &mut buf).unwrap();
        u32::from_le_bytes(buf)
    }

    fn write_u32(dev: &mut VirtioMmio<DummyDevice>, offset: u64, value: u32) {
        dev.write(offset, &value.to_le_bytes()).unwrap();
    }

    #[test]
    fn identification_registers() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        assert_eq!(read_u32(&mut dev, REG_MAGIC), VIRTIO_MMIO_MAGIC);
        assert_eq!(read_u32(&mut dev, REG_VERSION), VIRTIO_MMIO_VERSION);
        assert_eq!(read_u32(&mut dev, REG_DEVICE_ID), DEVICE_TYPE_BLOCK);
        assert_eq!(read_u32(&mut dev, REG_VENDOR_ID), VIRTIO_VENDOR_ID);
    }

    #[test]
    fn feature_selection_reads_high_and_low_words() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        let expected = DummyDevice::default().device_features();
        assert_eq!(read_u32(&mut dev, REG_DEVICE_FEATURES), expected as u32);
        write_u32(&mut dev, REG_DEVICE_FEATURES_SEL, 1);
        assert_eq!(
            read_u32(&mut dev, REG_DEVICE_FEATURES),
            (expected >> 32) as u32
        );
        write_u32(&mut dev, REG_DEVICE_FEATURES_SEL, 2);
        assert_eq!(read_u32(&mut dev, REG_DEVICE_FEATURES), 0);
    }

    #[test]
    fn status_handshake_requires_ordering() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        assert!(
            dev.write(REG_STATUS, &STATUS_DRIVER_OK.to_le_bytes())
                .is_err()
        );
        write_u32(&mut dev, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(
            &mut dev,
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        assert_eq!(dev.status(), 11);
        write_u32(&mut dev, REG_STATUS, 15);
        assert!(dev.driver_ok());
        assert!(dev.write(REG_STATUS, &0xffu32.to_le_bytes()).is_err());
    }

    #[test]
    fn feature_ok_clears_when_driver_requests_unsupported_feature() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        write_u32(&mut dev, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        // Set high bit not offered by the device.
        write_u32(&mut dev, REG_DRIVER_FEATURES_SEL, 1);
        write_u32(&mut dev, REG_DRIVER_FEATURES, 1 << 18);
        write_u32(&mut dev, REG_STATUS, 3 | STATUS_FEATURES_OK);
        assert_eq!(dev.status() & STATUS_FEATURES_OK, 0);
        assert_eq!(dev.negotiated_features() & (1 << 50), 0);
    }

    #[test]
    fn queue_setup_and_notify() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        // Out-of-range queue selection reports QueueNumMax 0.
        write_u32(&mut dev, REG_QUEUE_SEL, 5);
        assert_eq!(read_u32(&mut dev, REG_QUEUE_NUM_MAX), 0);
        write_u32(&mut dev, REG_QUEUE_NUM, 8);
        assert!(dev.write(REG_QUEUE_READY, &1u32.to_le_bytes()).is_err());

        write_u32(&mut dev, REG_QUEUE_SEL, 0);
        assert_eq!(
            read_u32(&mut dev, REG_QUEUE_NUM_MAX),
            VIRTIO_MMIO_QUEUE_NUM_MAX
        );
        write_u32(&mut dev, REG_QUEUE_NUM, 8);
        write_u32(&mut dev, REG_QUEUE_DESC_LOW, 0x1000);
        write_u32(&mut dev, REG_QUEUE_DESC_HIGH, 0);
        write_u32(&mut dev, REG_QUEUE_DRIVER_LOW, 0x2000);
        write_u32(&mut dev, REG_QUEUE_DRIVER_HIGH, 0);
        write_u32(&mut dev, REG_QUEUE_DEVICE_LOW, 0x3000);
        write_u32(&mut dev, REG_QUEUE_DEVICE_HIGH, 0);
        write_u32(&mut dev, REG_QUEUE_READY, 1);
        assert!(dev.queue(0).unwrap().is_ready());
        // Ready queues reject geometry changes.
        assert!(dev.write(REG_QUEUE_NUM, &16u32.to_le_bytes()).is_err());
        assert!(
            dev.write(REG_QUEUE_DESC_LOW, &0x4000u32.to_le_bytes())
                .is_err()
        );

        let event = dev.write(REG_QUEUE_NOTIFY, &0u32.to_le_bytes()).unwrap();
        assert_eq!(event, Some(MmioEvent::QueueNotify(0)));
        assert!(dev.write(REG_QUEUE_NOTIFY, &7u32.to_le_bytes()).is_err());
    }

    #[test]
    fn interrupts_raise_and_ack() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        dev.raise_interrupt(INTERRUPT_QUEUE | INTERRUPT_CONFIG);
        assert_eq!(read_u32(&mut dev, REG_INTERRUPT_STATUS), 3);
        write_u32(&mut dev, REG_INTERRUPT_ACK, INTERRUPT_QUEUE);
        assert_eq!(read_u32(&mut dev, REG_INTERRUPT_STATUS), 2);
        write_u32(&mut dev, REG_INTERRUPT_ACK, INTERRUPT_CONFIG);
        assert_eq!(dev.interrupt_status(), 0);
    }

    #[test]
    fn config_space_forwards_device_specific_accesses() {
        let inner = DummyDevice {
            config: vec![0u8; 16],
            ..Default::default()
        };
        let mut dev = VirtioMmio::new(inner);
        dev.write(MMIO_CONFIG_OFFSET + 4, &[9, 8, 7, 6]).unwrap();
        let mut buf = [0u8; 4];
        dev.read(MMIO_CONFIG_OFFSET + 4, 4, &mut buf).unwrap();
        assert_eq!(buf, [9, 8, 7, 6]);
        let mut buf = [0u8; 8];
        assert!(dev.read(MMIO_CONFIG_OFFSET + 12, 8, &mut buf).is_err());
        assert!(dev.read(0x1000, 4, &mut buf).is_err());
    }

    #[test]
    fn reset_zeroes_status_queues_and_features() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        write_u32(&mut dev, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);
        write_u32(&mut dev, REG_QUEUE_SEL, 0);
        write_u32(&mut dev, REG_QUEUE_NUM, 4);
        write_u32(&mut dev, REG_QUEUE_DESC_LOW, 0x1000);
        write_u32(&mut dev, REG_QUEUE_DRIVER_LOW, 0x2000);
        write_u32(&mut dev, REG_QUEUE_DEVICE_LOW, 0x3000);
        write_u32(&mut dev, REG_QUEUE_READY, 1);
        dev.raise_interrupt(INTERRUPT_QUEUE);
        let event = dev.write(REG_STATUS, &0u32.to_le_bytes()).unwrap();
        assert_eq!(event, Some(MmioEvent::Reset));
        assert_eq!(dev.status(), 0);
        assert_eq!(dev.interrupt_status(), 0);
        assert!(dev.queue(0).is_none() || !dev.queue(0).unwrap().ready);
        assert_eq!(dev.device().resets, 1);
    }

    #[test]
    fn unaligned_or_narrow_register_access_is_rejected() {
        let mut dev = VirtioMmio::new(DummyDevice::default());
        let mut buf = [0u8; 4];
        assert!(dev.read(REG_MAGIC, 2, &mut buf).is_err());
        assert!(dev.write(REG_QUEUE_SEL, &[1, 0]).is_err());
        assert!(dev.read(0x004, 4, &mut buf).is_ok());
    }
}
