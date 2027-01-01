//! Virtio-net device model (device id 1).
//!
//! Modern-only (virtio-mmio v2) Ethernet device with two split virtqueues:
//! queue 0 (`receiveq`) carries host → guest frames and queue 1 (`transmitq`)
//! carries guest → host frames. Every buffer on both queues is prefixed with
//! the 12-byte `virtio_net_hdr` (no `VIRTIO_NET_F_MRG_RXBUF`, so `num_buffers`
//! is a single 16-bit field). No checksum/GSO offloads are negotiated, so all
//! header fields are zero except `num_buffers = 0`.
//!
//! The host-side network stack is supplied through [`NetBackend`]; the device
//! never performs socket I/O itself.

use crate::mmio::{DEVICE_TYPE_NET, VIRTIO_F_VERSION_1, VirtioDevice};
use crate::queue::{GuestMem, VirtQueue};
use aemu_core::{AemuError, Result};
use std::collections::VecDeque;
use std::fmt;

/// Virtio-net feature bit advertising a device-provided MAC address.
pub const VIRTIO_NET_F_MAC: u32 = 1 << 5;

/// `virtio_net_config.status` bit: link is up.
pub const VIRTIO_NET_S_LINK_UP: u16 = 1;

/// Size of the `virtio_net_hdr` prefix on every TX and RX buffer.
pub const NET_HEADER_LEN: usize = 12;

/// Queue index of the receive queue (host → guest).
pub const RX_QUEUE: usize = 0;
/// Queue index of the transmit queue (guest → host).
pub const TX_QUEUE: usize = 1;

/// Default MTU reported in the config space.
pub const DEFAULT_MTU: u16 = 1500;
/// Maximum number of host frames buffered before dropping new ones.
const MAX_PENDING_RX_FRAMES: usize = 256;

const CONFIG_LEN: usize = 12;
const CONFIG_MAC_OFFSET: usize = 0;
const CONFIG_STATUS_OFFSET: usize = 6;
const CONFIG_MAX_PAIRS_OFFSET: usize = 8;
const CONFIG_MTU_OFFSET: usize = 10;
const MAX_PAIRS: u16 = 1;

/// A 48-bit Ethernet MAC address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddr(pub [u8; 6]);

/// Default locally administered MAC: 52:54:00:12:34:56.
pub const DEFAULT_MAC: MacAddr = MacAddr([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);

impl MacAddr {
    pub const fn new(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    pub const fn octets(&self) -> [u8; 6] {
        self.0
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

/// Counters exposed by [`NetDevice::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetStats {
    /// Frames delivered to the guest through the receive queue.
    pub rx_frames: u64,
    /// Frames handed to the backend through the transmit queue.
    pub tx_frames: u64,
    /// Frames dropped (no RX buffer, short TX header, link down, overflow).
    pub dropped: u64,
}

/// Host-side network backend used by [`NetDevice`].
pub trait NetBackend: Send {
    /// Send one Ethernet frame (without the virtio-net header) from the guest.
    fn transmit(&mut self, frame: &[u8]);
    /// Append host-originated Ethernet frames (without header) for the guest.
    fn poll(&mut self, out: &mut Vec<Vec<u8>>);
    /// Physical link state reported through the config status field.
    fn link_up(&self) -> bool {
        true
    }
}

/// Host-side state of a virtio-net device.
///
/// Queue 0 receives frames from [`NetBackend::poll`] and writes them into
/// guest buffers as `virtio_net_hdr` + Ethernet frame; queue 1 strips the
/// header from guest buffers and passes the frame to [`NetBackend::transmit`].
pub struct NetDevice<B: NetBackend> {
    mac: MacAddr,
    mtu: u16,
    link_up: bool,
    backend: B,
    rx: VirtQueue,
    tx: VirtQueue,
    pending_rx: VecDeque<Vec<u8>>,
    stats: NetStats,
}

impl<B: NetBackend> NetDevice<B> {
    pub fn new(mac: MacAddr, mtu: u16, backend: B) -> Self {
        Self {
            mac,
            mtu,
            link_up: true,
            backend,
            rx: VirtQueue::default(),
            tx: VirtQueue::default(),
            pending_rx: VecDeque::new(),
            stats: NetStats::default(),
        }
    }

    pub fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Replace the MAC address reported in the config space.
    pub fn set_mac(&mut self, mac: MacAddr) {
        self.mac = mac;
    }

    pub fn mtu(&self) -> u16 {
        self.mtu
    }

    pub fn set_mtu(&mut self, mtu: u16) {
        self.mtu = mtu;
    }

    /// Effective link state: the device flag AND the backend's link.
    pub fn link_up(&self) -> bool {
        self.link_up && self.backend.link_up()
    }

    /// Force the link state reported in the config status field.
    pub fn set_link(&mut self, up: bool) {
        self.link_up = up;
    }

    pub fn stats(&self) -> NetStats {
        self.stats
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Number of host frames waiting for a guest RX buffer.
    pub fn pending_rx_frames(&self) -> usize {
        self.pending_rx.len()
    }

    pub fn queues(&self) -> [&VirtQueue; 2] {
        [&self.rx, &self.tx]
    }

    /// Mutable access to a queue (used by tests, snapshot restore and the
    /// platform bus when it adopts queue geometry from the transport).
    pub fn queue_mut(&mut self, index: usize) -> Option<&mut VirtQueue> {
        match index {
            RX_QUEUE => Some(&mut self.rx),
            TX_QUEUE => Some(&mut self.tx),
            _ => None,
        }
    }

    /// True when the given queue has been configured and marked ready.
    pub fn queue_ready(&self, index: usize) -> bool {
        match index {
            RX_QUEUE => self.rx.is_ready(),
            TX_QUEUE => self.tx.is_ready(),
            _ => false,
        }
    }

    /// Pull frames from the backend into the pending RX queue.
    ///
    /// Returns the number of newly queued frames. Frames beyond
    /// [`MAX_PENDING_RX_FRAMES`] are counted as dropped.
    pub fn poll_backend(&mut self) -> usize {
        let mut frames = Vec::new();
        self.backend.poll(&mut frames);
        let mut queued = 0;
        for frame in frames {
            if !self.link_up() {
                self.stats.dropped = self.stats.dropped.saturating_add(1);
                continue;
            }
            if self.pending_rx.len() >= MAX_PENDING_RX_FRAMES {
                self.stats.dropped = self.stats.dropped.saturating_add(1);
                continue;
            }
            self.pending_rx.push_back(frame);
            queued += 1;
        }
        queued
    }

    /// Process every available descriptor on the given queue index.
    pub fn process_queue(&mut self, index: usize, mem: &impl GuestMem) -> Result<usize> {
        match index {
            RX_QUEUE => self.process_rx(mem),
            TX_QUEUE => self.process_tx(mem),
            other => Err(AemuError::InvalidInput(format!(
                "virtio-net has no queue {other}"
            ))),
        }
    }

    fn process_rx(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.rx.is_ready() {
            return Err(AemuError::InvalidInput(
                "net receive queue is not ready".to_string(),
            ));
        }
        self.poll_backend();
        let mut completed = 0;
        while let Some(chain) = self.rx.pop_available(mem)? {
            completed += 1;
            let Some(frame) = self.pending_rx.pop_front() else {
                // No host frame pending: return the buffer unused.
                self.rx.push_used(mem, chain.head, 0)?;
                continue;
            };
            let capacity = chain.writable_len();
            let needed = NET_HEADER_LEN + frame.len();
            if needed > capacity {
                // Buffer too small for header + frame; drop the frame.
                self.stats.dropped = self.stats.dropped.saturating_add(1);
                self.rx.push_used(mem, chain.head, 0)?;
                continue;
            }
            let mut buf = vec![0u8; needed];
            // All virtio_net_hdr fields stay zero (no offloads, no MRG_RXBUF).
            buf[NET_HEADER_LEN..].copy_from_slice(&frame);
            chain.write_all(mem, &buf)?;
            self.rx.push_used(mem, chain.head, buf.len() as u32)?;
            self.stats.rx_frames = self.stats.rx_frames.saturating_add(1);
        }
        // Frames left over had no available buffer: drop them.
        let leftover = self.pending_rx.len() as u64;
        if leftover > 0 {
            self.pending_rx.clear();
            self.stats.dropped = self.stats.dropped.saturating_add(leftover);
        }
        Ok(completed)
    }

    fn process_tx(&mut self, mem: &impl GuestMem) -> Result<usize> {
        if !self.tx.is_ready() {
            return Err(AemuError::InvalidInput(
                "net transmit queue is not ready".to_string(),
            ));
        }
        let link = self.link_up();
        let mut completed = 0;
        while let Some(chain) = self.tx.pop_available(mem)? {
            let data = chain.read_all(mem)?;
            self.tx.push_used(mem, chain.head, 0)?;
            completed += 1;
            if data.len() < NET_HEADER_LEN {
                self.stats.dropped = self.stats.dropped.saturating_add(1);
                continue;
            }
            if !link {
                self.stats.dropped = self.stats.dropped.saturating_add(1);
                continue;
            }
            self.backend.transmit(&data[NET_HEADER_LEN..]);
            self.stats.tx_frames = self.stats.tx_frames.saturating_add(1);
        }
        Ok(completed)
    }
}

impl<B: NetBackend> VirtioDevice for NetDevice<B> {
    fn device_type(&self) -> u32 {
        DEVICE_TYPE_NET
    }

    fn device_features(&self) -> u64 {
        // Modern (version 2) MMIO transport: VERSION_1 is always offered.
        u64::from(VIRTIO_NET_F_MAC) | VIRTIO_F_VERSION_1
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn queue_reset(&mut self, index: usize) {
        match index {
            RX_QUEUE => {
                self.rx.reset();
                // Queued frames lose their guest buffers with the queue.
                let lost = self.pending_rx.len() as u64;
                if lost > 0 {
                    self.pending_rx.clear();
                    self.stats.dropped = self.stats.dropped.saturating_add(lost);
                }
            }
            TX_QUEUE => self.tx.reset(),
            _ => {}
        }
    }

    fn reset(&mut self) {
        self.queue_reset(RX_QUEUE);
        self.queue_reset(TX_QUEUE);
        // MAC, link flag, counters and the backend survive a guest reset.
    }

    fn read_config(&self, offset: u32, buf: &mut [u8]) -> Result<()> {
        let mut config = [0u8; CONFIG_LEN];
        config[CONFIG_MAC_OFFSET..CONFIG_MAC_OFFSET + 6].copy_from_slice(&self.mac.0);
        let status = if self.link_up() {
            VIRTIO_NET_S_LINK_UP
        } else {
            0
        };
        config[CONFIG_STATUS_OFFSET..CONFIG_STATUS_OFFSET + 2]
            .copy_from_slice(&status.to_le_bytes());
        config[CONFIG_MAX_PAIRS_OFFSET..CONFIG_MAX_PAIRS_OFFSET + 2]
            .copy_from_slice(&MAX_PAIRS.to_le_bytes());
        config[CONFIG_MTU_OFFSET..CONFIG_MTU_OFFSET + 2].copy_from_slice(&self.mtu.to_le_bytes());
        let start = offset as usize;
        let slice = config.get(start..start + buf.len()).ok_or_else(|| {
            AemuError::InvalidInput(format!(
                "virtio-net config read at {offset:#x} out of range"
            ))
        })?;
        buf.copy_from_slice(slice);
        Ok(())
    }

    fn write_config(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        let start = offset as usize;
        let end = start + data.len();
        if start < CONFIG_MAC_OFFSET + 6 && end <= CONFIG_MAC_OFFSET + 6 {
            self.mac.0[start..end].copy_from_slice(data);
            return Ok(());
        }
        Err(AemuError::InvalidInput(format!(
            "virtio-net config is read-only at offset {offset:#x}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mmio::VIRTIO_F_VERSION_1;
    use crate::queue::{Descriptor, SharedMem, VIRTQ_DESC_F_WRITE, write_descriptor};

    const DESC: u64 = 0x1000;
    const AVAIL: u64 = 0x4000;
    const USED: u64 = 0x5000;

    /// Backend that records transmitted frames and hands out scripted RX frames.
    struct RecordingBackend {
        tx: Vec<Vec<u8>>,
        rx: VecDeque<Vec<u8>>,
        link: bool,
    }

    impl RecordingBackend {
        fn new() -> Self {
            Self {
                tx: Vec::new(),
                rx: VecDeque::new(),
                link: true,
            }
        }

        fn with_rx(frames: &[&[u8]]) -> Self {
            Self {
                rx: frames.iter().map(|f| f.to_vec()).collect(),
                ..Self::new()
            }
        }
    }

    impl NetBackend for RecordingBackend {
        fn transmit(&mut self, frame: &[u8]) {
            self.tx.push(frame.to_vec());
        }
        fn poll(&mut self, out: &mut Vec<Vec<u8>>) {
            while let Some(frame) = self.rx.pop_front() {
                out.push(frame);
            }
        }
        fn link_up(&self) -> bool {
            self.link
        }
    }

    type TestNet = NetDevice<RecordingBackend>;

    fn head_for(queue: usize) -> (u64, u64, u64) {
        let base = 0x1000 * (queue as u64 + 1);
        (DESC + base, AVAIL + base, USED + base)
    }

    fn configure(q: &mut VirtQueue, desc: u64, avail: u64, used: u64) {
        q.configure(4, desc, avail, used).unwrap();
        q.set_ready(true).unwrap();
    }

    fn net_with_queues(mac: MacAddr, mtu: u16, backend: RecordingBackend) -> (TestNet, SharedMem) {
        let mut dev = NetDevice::new(mac, mtu, backend);
        for i in 0..2u64 {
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

    /// Publish an RX buffer (device-writable) to the RX avail ring.
    fn publish_rx(mem: &SharedMem, ring_slot: u16, head: u16, addr: u64, len: u32) {
        let (desc, avail, _) = head_for(0);
        write_descriptor(
            mem,
            desc + u64::from(head) * 16,
            &Descriptor {
                addr,
                len,
                flags: VIRTQ_DESC_F_WRITE,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(avail + 2, &ring_slot.to_le_bytes())
            .unwrap();
        mem.write_bytes(
            avail + 4 + u64::from(ring_slot - 1) * 2,
            &head.to_le_bytes(),
        )
        .unwrap();
    }

    /// Publish a readable TX buffer holding `data` to the TX avail ring.
    fn publish_tx(mem: &SharedMem, ring_slot: u16, head: u16, addr: u64, data: &[u8]) {
        let (desc, avail, _) = head_for(1);
        mem.write_bytes(addr, data).unwrap();
        write_descriptor(
            mem,
            desc + u64::from(head) * 16,
            &Descriptor {
                addr,
                len: data.len() as u32,
                flags: 0,
                next: 0,
            },
        )
        .unwrap();
        mem.write_bytes(avail + 2, &ring_slot.to_le_bytes())
            .unwrap();
        mem.write_bytes(
            avail + 4 + u64::from(ring_slot - 1) * 2,
            &head.to_le_bytes(),
        )
        .unwrap();
    }

    fn used_len(mem: &SharedMem, queue: usize, slot: u16) -> u32 {
        let (_, _, used) = head_for(queue);
        let mut entry = [0u8; 8];
        mem.read_bytes(used + 4 + u64::from(slot) * 8, &mut entry)
            .unwrap();
        u32::from_le_bytes(entry[4..8].try_into().unwrap())
    }

    fn net_header() -> [u8; NET_HEADER_LEN] {
        [0u8; NET_HEADER_LEN]
    }

    #[test]
    fn config_reports_mac_status_pairs_and_mtu() {
        let (mut dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        let mut buf = [0u8; CONFIG_LEN];
        dev.read_config(0, &mut buf).unwrap();
        assert_eq!(&buf[0..6], &[0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        assert_eq!(u16::from_le_bytes(buf[6..8].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(buf[8..10].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(buf[10..12].try_into().unwrap()), 1500);

        // Byte-wise reads at individual offsets.
        let mut one = [0u8; 1];
        dev.read_config(1, &mut one).unwrap();
        assert_eq!(one[0], 0x54);
        let mut pairs = [0u8; 2];
        dev.read_config(8, &mut pairs).unwrap();
        assert_eq!(u16::from_le_bytes(pairs), 1);
        // Out-of-range read is rejected.
        assert!(dev.read_config(CONFIG_LEN as u32, &mut one).is_err());

        // MAC is settable through the config space and the setter.
        dev.write_config(0, &[0x02, 0x11, 0x22, 0x33, 0x44, 0x55])
            .unwrap();
        assert_eq!(
            dev.mac(),
            MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55])
        );
        assert_eq!(dev.mac().to_string(), "02:11:22:33:44:55");
        dev.set_mac(DEFAULT_MAC);
        let mut mac = [0u8; 6];
        dev.read_config(0, &mut mac).unwrap();
        assert_eq!(mac, DEFAULT_MAC.octets());
        // Status and MTU are read-only.
        assert!(dev.write_config(6, &[1, 0]).is_err());
        assert!(dev.write_config(10, &[0xdc, 0x05]).is_err());

        let custom = MacAddr::new([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        dev.set_mac(custom);
        dev.set_mtu(9000);
        let mut buf = [0u8; CONFIG_LEN];
        dev.read_config(0, &mut buf).unwrap();
        assert_eq!(&buf[0..6], &custom.octets());
        assert_eq!(u16::from_le_bytes(buf[10..12].try_into().unwrap()), 9000);
    }

    #[test]
    fn features_are_version_1_and_mac_only() {
        let (dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        let features = dev.device_features();
        assert_eq!(features, u64::from(VIRTIO_NET_F_MAC) | VIRTIO_F_VERSION_1);
        assert_eq!(features & VIRTIO_F_VERSION_1, VIRTIO_F_VERSION_1);
        assert_eq!(features & u64::from(VIRTIO_NET_F_MAC), 1 << 5);
        // No MRG_RXBUF (bit 15) or status/mtu/offload features offered.
        assert_eq!(features & (1 << 15), 0);
        assert_eq!(features & (1 << 16), 0);
        assert_eq!(features, (1 << 5) | (1 << 32));
    }

    #[test]
    fn device_type_and_queues_match_virtio_net() {
        let (dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        assert_eq!(dev.device_type(), 1);
        assert_eq!(dev.queue_count(), 2);
        assert!(dev.queue_ready(RX_QUEUE));
        assert!(dev.queue_ready(TX_QUEUE));
        assert!(!dev.queue_ready(2));
        assert_eq!(dev.queues().len(), 2);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        assert!(dev.process_queue(2, &mem).is_err());
        dev.queue_mut(RX_QUEUE).unwrap().reset();
        dev.queue_mut(TX_QUEUE).unwrap().reset();
        assert!(dev.process_queue(RX_QUEUE, &mem).is_err());
        assert!(dev.process_queue(TX_QUEUE, &mem).is_err());
    }

    #[test]
    fn tx_frame_reaches_backend_with_header_stripped() {
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        let mut buf = net_header().to_vec();
        buf.extend_from_slice(&[1, 2, 3, 4, 5, 0xaa]);
        publish_tx(&mem, 1, 0, 0x8000, &buf);
        assert_eq!(dev.process_queue(TX_QUEUE, &mem).unwrap(), 1);
        assert_eq!(dev.backend().tx, vec![vec![1, 2, 3, 4, 5, 0xaa]]);
        assert_eq!(used_len(&mem, 1, 0), 0);
        let stats = dev.stats();
        assert_eq!(stats.tx_frames, 1);
        assert_eq!(stats.rx_frames, 0);
        assert_eq!(stats.dropped, 0);
    }

    #[test]
    fn tx_multiple_frames_in_one_queue_notify() {
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        for (head, payload) in [(0u16, b"one".as_slice()), (1, b"two")] {
            let mut buf = net_header().to_vec();
            buf.extend_from_slice(payload);
            publish_tx(&mem, head + 1, head, 0x8000 + u64::from(head) * 0x100, &buf);
        }
        assert_eq!(dev.process_queue(TX_QUEUE, &mem).unwrap(), 2);
        assert_eq!(dev.backend().tx, vec![b"one".to_vec(), b"two".to_vec()]);
        assert_eq!(dev.stats().tx_frames, 2);
        assert_eq!(used_len(&mem, 1, 0), 0);
        assert_eq!(used_len(&mem, 1, 1), 0);
    }

    #[test]
    fn tx_buffer_shorter_than_header_is_dropped() {
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        publish_tx(&mem, 1, 0, 0x8000, &[0u8; NET_HEADER_LEN - 1]);
        let mut full = net_header().to_vec();
        full.extend_from_slice(b"ok");
        publish_tx(&mem, 2, 1, 0x8100, &full);
        assert_eq!(dev.process_queue(TX_QUEUE, &mem).unwrap(), 2);
        assert_eq!(dev.backend().tx, vec![b"ok".to_vec()]);
        let stats = dev.stats();
        assert_eq!(stats.tx_frames, 1);
        assert_eq!(stats.dropped, 1);
        // Both chains were completed even though one frame was dropped.
        assert_eq!(used_len(&mem, 1, 0), 0);
        assert_eq!(used_len(&mem, 1, 1), 0);
    }

    #[test]
    fn rx_frame_delivered_as_header_plus_payload() {
        let backend = RecordingBackend::with_rx(&[&[0xde, 0xad, 0xbe, 0xef, 0x01]]);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        // Give one buffer at 0x8000 with room for header + payload + slack.
        mem.write_bytes(0x8000, &[0xffu8; 64]).unwrap();
        publish_rx(&mem, 1, 0, 0x8000, 64);
        assert_eq!(dev.process_queue(RX_QUEUE, &mem).unwrap(), 1);
        let written = used_len(&mem, 0, 0);
        assert_eq!(written, 17);
        let mut buf = [0u8; 17];
        mem.read_bytes(0x8000, &mut buf).unwrap();
        assert_eq!(&buf[..NET_HEADER_LEN], &net_header());
        assert_eq!(&buf[NET_HEADER_LEN..], &[0xde, 0xad, 0xbe, 0xef, 0x01]);
        // Bytes after the written length are untouched.
        let mut tail = [0u8; 3];
        mem.read_bytes(0x8000 + 17, &mut tail).unwrap();
        assert_eq!(tail, [0xff, 0xff, 0xff]);
        let stats = dev.stats();
        assert_eq!(stats.rx_frames, 1);
        assert_eq!(stats.dropped, 0);
        assert_eq!(dev.pending_rx_frames(), 0);

        // No further frames: next buffer is returned unused with length 0.
        publish_rx(&mem, 2, 1, 0x8100, 64);
        assert_eq!(dev.process_queue(RX_QUEUE, &mem).unwrap(), 1);
        assert_eq!(used_len(&mem, 0, 1), 0);
        assert_eq!(dev.stats().rx_frames, 1);
    }

    #[test]
    fn rx_frame_without_available_buffer_is_dropped() {
        let backend = RecordingBackend::with_rx(&[&[1, 2, 3, 4], &[5, 6, 7, 8]]);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        // No RX buffer published at all.
        assert_eq!(dev.process_queue(RX_QUEUE, &mem).unwrap(), 0);
        let stats = dev.stats();
        assert_eq!(stats.rx_frames, 0);
        assert_eq!(stats.dropped, 2);
        assert_eq!(dev.pending_rx_frames(), 0);
        // Backend queue is drained (polled once).
        assert!(dev.backend().rx.is_empty());
    }

    #[test]
    fn rx_frames_exceeding_buffers_drop_leftovers_and_small_buffer_drops_frame() {
        let backend = RecordingBackend::with_rx(&[&[9; 4], &[8; 4], &[7; 4]]);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        // Buffer 0 is too small (header + 4 needs 16 bytes, only 8 given).
        publish_rx(&mem, 1, 0, 0x8000, 8);
        // Buffer 1 fits frame #2 (the second frame; first is dropped on buffer 0).
        publish_rx(&mem, 2, 1, 0x8100, 64);
        assert_eq!(dev.process_queue(RX_QUEUE, &mem).unwrap(), 2);
        assert_eq!(used_len(&mem, 0, 0), 0);
        assert_eq!(used_len(&mem, 0, 1), 16);
        let mut buf = [0u8; 16];
        mem.read_bytes(0x8100, &mut buf).unwrap();
        assert_eq!(&buf[..NET_HEADER_LEN], &net_header());
        assert_eq!(&buf[NET_HEADER_LEN..], &[8u8; 4]);
        let stats = dev.stats();
        // Frame #1 (too small), frame #3 (no buffer left) dropped.
        assert_eq!(stats.rx_frames, 1);
        assert_eq!(stats.dropped, 2);
    }

    #[test]
    fn link_status_bit_follows_device_and_backend_state() {
        let (mut dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, RecordingBackend::new());
        let mut status = [0u8; 2];
        dev.read_config(6, &mut status).unwrap();
        assert_eq!(u16::from_le_bytes(status), 1);
        assert!(dev.link_up());

        dev.set_link(false);
        dev.read_config(6, &mut status).unwrap();
        assert_eq!(u16::from_le_bytes(status), 0);
        assert!(!dev.link_up());

        dev.set_link(true);
        dev.backend_mut().link = false;
        dev.read_config(6, &mut status).unwrap();
        assert_eq!(u16::from_le_bytes(status), 0);
        assert!(!dev.link_up());

        dev.backend_mut().link = true;
        dev.read_config(6, &mut status).unwrap();
        assert_eq!(u16::from_le_bytes(status), 1);
    }

    #[test]
    fn tx_while_link_down_is_dropped_and_rx_while_down_is_dropped() {
        let backend = RecordingBackend::with_rx(&[&[1, 2, 3, 4]]);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        dev.set_link(false);
        let mut buf = net_header().to_vec();
        buf.extend_from_slice(b"dropped");
        publish_tx(&mem, 1, 0, 0x8000, &buf);
        assert_eq!(dev.process_queue(TX_QUEUE, &mem).unwrap(), 1);
        assert!(dev.backend().tx.is_empty());
        assert_eq!(dev.stats().tx_frames, 0);
        assert_eq!(dev.stats().dropped, 1);
        assert_eq!(used_len(&mem, 1, 0), 0);

        publish_rx(&mem, 1, 0, 0x8100, 64);
        assert_eq!(dev.process_queue(RX_QUEUE, &mem).unwrap(), 1);
        assert_eq!(used_len(&mem, 0, 0), 0);
        assert_eq!(dev.stats().rx_frames, 0);
        assert_eq!(dev.stats().dropped, 2);
        assert_eq!(dev.pending_rx_frames(), 0);
    }

    #[test]
    fn reset_clears_queue_state_and_pending_frames_but_keeps_backend_and_mac() {
        let backend = RecordingBackend::with_rx(&[&[1, 2, 3, 4]]);
        let (mut dev, mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        // Poll a frame into pending without consuming it.
        assert_eq!(dev.poll_backend(), 1);
        assert_eq!(dev.pending_rx_frames(), 1);
        // A reset drops queued frames and resets both queues.
        dev.reset();
        assert_eq!(dev.pending_rx_frames(), 0);
        assert_eq!(dev.stats().dropped, 1);
        assert!(!dev.queue_ready(RX_QUEUE));
        assert!(!dev.queue_ready(TX_QUEUE));
        assert!(!dev.queues()[0].is_ready());
        assert!(!dev.queues()[1].is_ready());
        // MAC, link state and the backend survive.
        assert_eq!(dev.mac(), DEFAULT_MAC);
        assert!(dev.link_up());
        dev.backend_mut().transmit(b"direct");
        assert_eq!(dev.backend().tx, vec![b"direct".to_vec()]);

        // Reconfigure and check the device works again.
        for i in 0..2u64 {
            let (desc, avail, used) = head_for(i as usize);
            configure(dev.queue_mut(i as usize).unwrap(), desc, avail, used);
        }
        let mut buf = net_header().to_vec();
        buf.extend_from_slice(b"again");
        publish_tx(&mem, 1, 0, 0x8000, &buf);
        assert_eq!(dev.process_queue(TX_QUEUE, &mem).unwrap(), 1);
        assert_eq!(dev.backend().tx.last().unwrap(), b"again");
    }

    #[test]
    fn queue_reset_drops_pending_frames_only_for_rx_queue() {
        let backend = RecordingBackend::with_rx(&[&[1, 2, 3, 4], &[5, 6, 7, 8]]);
        let (mut dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        assert_eq!(dev.poll_backend(), 2);
        // Resetting the TX queue leaves RX frames untouched.
        dev.queue_reset(TX_QUEUE);
        assert_eq!(dev.pending_rx_frames(), 2);
        assert!(!dev.queue_ready(TX_QUEUE));
        // Resetting the RX queue drops the pending frames.
        dev.queue_reset(RX_QUEUE);
        assert_eq!(dev.pending_rx_frames(), 0);
        assert_eq!(dev.stats().dropped, 2);
    }

    #[test]
    fn poll_backend_bounds_pending_queue() {
        let frames: Vec<Vec<u8>> = (0..MAX_PENDING_RX_FRAMES + 5)
            .map(|i| vec![(i % 251) as u8; 4])
            .collect();
        let backend = RecordingBackend {
            rx: frames.into_iter().collect(),
            ..RecordingBackend::new()
        };
        let (mut dev, _mem) = net_with_queues(DEFAULT_MAC, DEFAULT_MTU, backend);
        assert_eq!(dev.poll_backend(), MAX_PENDING_RX_FRAMES);
        assert_eq!(dev.pending_rx_frames(), MAX_PENDING_RX_FRAMES);
        assert_eq!(dev.stats().dropped, 5);
    }
}
