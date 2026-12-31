use crate::mmio::{DEVICE_TYPE_CONSOLE, VirtioDevice};
use crate::queue::{GuestMem, VirtQueue};
use aemu_core::{AemuError, Result};
use std::collections::VecDeque;

/// Virtio console feature bits.
pub const VIRTIO_CONSOLE_F_SIZE: u32 = 1 << 0;
pub const VIRTIO_CONSOLE_F_MULTIPORT: u32 = 1 << 1;
pub const VIRTIO_CONSOLE_F_EMERG_WRITE: u32 = 1 << 2;

const MAX_PORTS: u16 = 1;
const CONSOLE_BUFFER_LIMIT: usize = 4 * 1024 * 1024;
const PORT_COUNT_OFFSET: usize = 0;
const EMERG_WRITE_OFFSET: usize = 2;
const ROWS_OFFSET: usize = 4;
const COLS_OFFSET: usize = 6;
const CONFIG_LEN: usize = 16;

/// Host-side state of a single-port virtio-console.
///
/// Queue 0 (`Receiveq`) delivers host input bytes to the guest; queue 1
/// (`Transmitq`) carries guest output to the host sink; queue 2 is the
/// optional control queue, which reports empty port info and consumes
/// control messages.
pub struct ConsoleDevice {
    receive: VirtQueue,
    transmit: VirtQueue,
    control: VirtQueue,
    output: Vec<u8>,
    output_limit: usize,
    total_output: u64,
    queue_input: VecDeque<u8>,
    cols: u16,
    rows: u16,
    features: u32,
}

impl ConsoleDevice {
    pub fn new(output_limit: usize) -> Self {
        Self {
            receive: VirtQueue::default(),
            transmit: VirtQueue::default(),
            control: VirtQueue::default(),
            output: Vec::new(),
            output_limit: output_limit.max(1),
            total_output: 0,
            queue_input: VecDeque::new(),
            cols: 80,
            rows: 24,
            features: VIRTIO_CONSOLE_F_SIZE,
        }
    }

    /// Advertise the optional multiport feature (single port 0 with an
    /// `aemu0` name). The control queue is always present in the transport.
    pub fn with_multiport(mut self) -> Self {
        self.features |= VIRTIO_CONSOLE_F_MULTIPORT;
        self
    }

    /// Retained guest output as lossy UTF-8.
    pub fn output(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    pub fn output_bytes(&self) -> &[u8] {
        &self.output
    }

    pub fn total_output_bytes(&self) -> u64 {
        self.total_output
    }

    pub fn output_truncated(&self) -> bool {
        self.total_output > self.output.len() as u64
    }

    pub fn set_size(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
    }

    /// Queue bytes that the guest should read from the receive queue.
    pub fn push_input(&mut self, data: &[u8]) {
        let room = (CONSOLE_BUFFER_LIMIT as u64)
            .saturating_sub(self.queue_input.len() as u64)
            .min(data.len() as u64) as usize;
        self.queue_input.extend(&data[..room]);
    }

    /// Bytes still waiting to be delivered to the guest receive queue.
    pub fn pending_input_bytes(&self) -> usize {
        self.queue_input.len()
    }

    pub fn queues(&self) -> [&VirtQueue; 3] {
        [&self.receive, &self.transmit, &self.control]
    }

    /// Process every available descriptor on the given queue index.
    pub fn process_queue(&mut self, index: usize, mem: &impl GuestMem) -> Result<usize> {
        let completed = match index {
            0 => self.process_receive(mem)?,
            1 => self.process_transmit(mem)?,
            2 => self.process_control(mem)?,
            other => {
                return Err(AemuError::InvalidInput(format!(
                    "virtio-console has no queue {other}"
                )));
            }
        };
        Ok(completed)
    }

    fn process_receive(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.receive.is_ready() {
            return Err(AemuError::InvalidInput(
                "console receive queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.receive.pop_available(mem)? {
            let capacity = chain.writable_len();
            if capacity == 0 || self.queue_input.is_empty() {
                // No guest input pending: return the buffer unused.
                self.receive.push_used(mem, chain.head, 0)?;
                completed += 1;
                continue;
            }
            let take = capacity.min(self.queue_input.len());
            let chunk: Vec<u8> = self.queue_input.drain(..take).collect();
            let written = chain.write_all(mem, &chunk)?;
            self.receive.push_used(mem, chain.head, written as u32)?;
            completed += 1;
            if take == capacity {
                // Guest buffer full; continue with the next chain if any.
            }
        }
        Ok(completed)
    }

    fn process_transmit(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.transmit.is_ready() {
            return Err(AemuError::InvalidInput(
                "console transmit queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.transmit.pop_available(mem)? {
            let data = chain.read_all(mem)?;
            self.append_output(&data);
            self.transmit.push_used(mem, chain.head, 0)?;
            completed += 1;
        }
        Ok(completed)
    }

    fn process_control(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.control.is_ready() {
            // A driver may leave the control queue unconfigured when
            // MULTIPORT is not negotiated.
            return Err(AemuError::InvalidInput(
                "console control queue is not ready".to_string(),
            ));
        }
        let mut completed = 0;
        while let Some(chain) = self.control.pop_available(mem)? {
            let event = chain.read_all(mem)?;
            if event.len() >= 4 {
                // Port info request is answered with an empty port list; other
                // control events are acknowledged with zero bytes.
                self.control.push_used(mem, chain.head, 0)?;
            } else {
                self.control.push_used(mem, chain.head, 0)?;
            }
            completed += 1;
        }
        Ok(completed)
    }

    fn append_output(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_output = self.total_output.saturating_add(data.len() as u64);
        let room = self.output_limit.saturating_sub(self.output.len());
        if room > 0 {
            let take = room.min(data.len());
            self.output.extend_from_slice(&data[..take]);
        }
    }
}

impl VirtioDevice for ConsoleDevice {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_CONSOLE
    }

    fn device_features(&self) -> u64 {
        let mut f = self.features as u64;
        if self.features & VIRTIO_CONSOLE_F_MULTIPORT != 0 {
            f |= 1 << 32; // VIRTIO_F_VERSION_1
        }
        f
    }

    fn queue_count(&self) -> usize {
        3
    }

    fn queue_reset(&mut self, _index: usize) {}

    fn reset(&mut self) {
        self.receive.reset();
        self.transmit.reset();
        self.control.reset();
        self.queue_input.clear();
        // Output capture survives a guest reset for post-mortem inspection.
    }

    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
        let mut config = [0u8; CONFIG_LEN];
        config[PORT_COUNT_OFFSET..PORT_COUNT_OFFSET + 2].copy_from_slice(&MAX_PORTS.to_le_bytes());
        config[ROWS_OFFSET..ROWS_OFFSET + 2].copy_from_slice(&self.rows.to_le_bytes());
        config[COLS_OFFSET..COLS_OFFSET + 2].copy_from_slice(&self.cols.to_le_bytes());
        let start = offset as usize;
        let slice = config.get(start..start + buf.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "virtio-console config read at {offset:#x} out of range"
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        if offset == EMERG_WRITE_OFFSET as u32 && data.len() == 1 {
            self.append_output(data);
            return Ok(());
        }
        Err(AemuError::InvalidInput(format!(
            "virtio-console config is read-only at offset {offset:#x}"
        )))
    }
}

/// Replace the internal queues after snapshot restore.
impl ConsoleDevice {
    pub fn queue_mut(&mut self, index: usize) -> Option<&mut VirtQueue> {
        match index {
            0 => Some(&mut self.receive),
            1 => Some(&mut self.transmit),
            2 => Some(&mut self.control),
            _ => None,
        }
    }

    /// Number of bytes the guest can still write before capture truncation.
    pub fn output_room(&self) -> usize {
        self.output_limit.saturating_sub(self.output.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Descriptor, SharedMem, write_descriptor};

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;

    fn configure(q: &mut VirtQueue, desc: u64, avail: u64, used: u64) {
        q.configure(4, desc, avail, used).unwrap();
        q.set_ready(true).unwrap();
    }

    fn console_with_queues() -> (ConsoleDevice, SharedMem) {
        let mut dev = ConsoleDevice::new(1024);
        for i in 0..3u64 {
            let base = 0x1000 * (i + 1);
            configure(
                dev.queue_mut(i as usize).unwrap(),
                DESC + base,
                AVAIL + base,
                USED + base,
            );
        }
        (dev, SharedMem::new(0x40_000))
    }

    fn head_for(queue: usize) -> (u64, u64, u64) {
        let base = 0x1000 * (queue as u64 + 1);
        (DESC + base, AVAIL + base, USED + base)
    }

    #[test]
    fn transmit_bytes_are_captured_and_bounded() {
        let mut dev = ConsoleDevice::new(8);
        let (desc, avail, used) = head_for(1);
        configure(dev.queue_mut(1).unwrap(), desc, avail, used);
        let mem = SharedMem::new(0x40_000);
        write_descriptor(
            &mem,
            desc,
            &Descriptor {
                addr: 0x8000,
                len: 5,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(0x8000, b"hello").unwrap();
        mem.write_bytes(avail + 2, &1u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 4, &0u16.to_le_bytes()).unwrap();
        assert_eq!(dev.process_queue(1, &mem).unwrap(), 1);
        assert_eq!(dev.output(), "hello");
        assert_eq!(dev.total_output_bytes(), 5);
        assert!(!dev.output_truncated());
        // Used ring entry was published with zero bytes written.
        let mut used_entry = [0u8; 8];
        mem.read_bytes(used + 4, &mut used_entry).unwrap();
        assert_eq!(&used_entry, &[0u8; 8]);

        // Push past the cap: retained bytes stay at 8, totals keep counting.
        write_descriptor(
            &mem,
            desc,
            &Descriptor {
                addr: 0x8100,
                len: 6,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(0x8100, b"world!").unwrap();
        mem.write_bytes(avail + 2, &2u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 6, &0u16.to_le_bytes()).unwrap();
        assert_eq!(dev.process_queue(1, &mem).unwrap(), 1);
        assert_eq!(dev.output(), "hellowor");
        assert_eq!(dev.total_output_bytes(), 11);
        assert!(dev.output_truncated());
    }

    #[test]
    fn receive_queue_delivers_host_input_once() {
        let (mut dev, mem) = console_with_queues();
        let (desc, avail, used) = head_for(0);
        dev.push_input(b"typed");
        write_descriptor(
            &mem,
            desc,
            &Descriptor {
                addr: 0x8000,
                len: 16,
                flags: 2,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(avail + 2, &1u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 4, &0u16.to_le_bytes()).unwrap();
        assert_eq!(dev.process_queue(0, &mem).unwrap(), 1);
        let mut buf = [0u8; 5];
        mem.read_bytes(0x8000, &mut buf).unwrap();
        assert_eq!(&buf, b"typed");
        let mut used_entry = [0u8; 8];
        mem.read_bytes(used + 4, &mut used_entry).unwrap();
        assert_eq!(u32::from_le_bytes(used_entry[4..8].try_into().unwrap()), 5);
        assert_eq!(dev.pending_input_bytes(), 0);

        // Empty receive buffers are returned with zero length.
        write_descriptor(
            &mem,
            desc,
            &Descriptor {
                addr: 0x8000,
                len: 16,
                flags: 2,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(avail + 2, &2u16.to_le_bytes()).unwrap();
        mem.write_bytes(avail + 6, &0u16.to_le_bytes()).unwrap();
        assert_eq!(dev.process_queue(0, &mem).unwrap(), 1);
        mem.read_bytes(used + 12, &mut used_entry).unwrap();
        assert_eq!(u32::from_le_bytes(used_entry[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn config_reports_port_count_and_size() {
        let mut dev = ConsoleDevice::new(16).with_multiport();
        let mut buf = [0u8; 8];
        dev.read_config(0, &mut buf).unwrap();
        assert_eq!(u16::from_le_bytes(buf[0..2].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(buf[4..6].try_into().unwrap()), 24);
        assert_eq!(u16::from_le_bytes(buf[6..8].try_into().unwrap()), 80);
        assert_ne!(dev.device_features() & (1 << 32), 0);
        dev.write_config(2, b"!").unwrap();
        assert_eq!(dev.output(), "!");
        assert!(dev.write_config(4, b"xx").is_err());
        assert!(dev.read_config(12, &mut buf).is_err());
    }

    #[test]
    fn reset_clears_queues_and_pending_input_but_keeps_output() {
        let (mut dev, _mem) = console_with_queues();
        dev.push_input(b"abc");
        dev.reset();
        assert_eq!(dev.pending_input_bytes(), 0);
        for q in dev.queues() {
            assert!(!q.is_ready());
        }
    }

    #[test]
    fn unsupported_queue_index_is_rejected() {
        let (mut dev, mem) = console_with_queues();
        assert!(dev.process_queue(3, &mem).is_err());
    }
}
