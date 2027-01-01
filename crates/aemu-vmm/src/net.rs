//! Adapter from the AEMU user-mode network (`aemu-net`) to the virtio-net
//! device model (`aemu-virtio`).
//!
//! The virtio-net device is synchronous: guest frames arrive through
//! [`NetBackend::transmit`] and host frames leave through [`NetBackend::poll`].
//! `aemu-net` works on a millisecond clock, so the adapter keeps its own
//! monotonic start instant and forwards both calls through one [`UserNet`],
//! buffering frames returned by `process_guest_frame` until the next poll.

use aemu_net::{UserNet, UserNetConfig};
use aemu_virtio::net::{MacAddr, NetBackend};
use std::collections::VecDeque;
use std::time::Instant;

/// `NetBackend` implementation backed by a user-mode network stack.
pub struct UserNetBackend {
    net: UserNet,
    pending: VecDeque<Vec<u8>>,
    started: Instant,
    mac: MacAddr,
}

impl UserNetBackend {
    /// Create a backend from a user-mode network configuration.
    pub fn new(config: UserNetConfig) -> Self {
        let net = UserNet::new(config);
        let mac = MacAddr(net.mac());
        Self {
            net,
            pending: VecDeque::new(),
            started: Instant::now(),
            mac,
        }
    }

    /// MAC address assigned to the guest interface.
    pub fn mac(&self) -> MacAddr {
        self.mac
    }

    /// Read access to the underlying network stack (stats, config).
    pub fn net(&self) -> &UserNet {
        &self.net
    }

    /// Mutable access to the underlying network stack.
    pub fn net_mut(&mut self) -> &mut UserNet {
        &mut self.net
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl NetBackend for UserNetBackend {
    fn transmit(&mut self, frame: &[u8]) {
        let now = self.now_ms();
        let out = self.net.process_guest_frame(frame, now);
        self.pending.extend(out);
    }

    fn poll(&mut self, out: &mut Vec<Vec<u8>>) {
        let now = self.now_ms();
        self.pending.extend(self.net.poll(now));
        out.extend(self.pending.drain(..));
    }

    fn link_up(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polls_without_traffic_yield_nothing() {
        let mut backend = UserNetBackend::new(UserNetConfig::default());
        let mut out = Vec::new();
        backend.poll(&mut out);
        assert!(out.is_empty());
        assert!(backend.link_up());
        assert_eq!(backend.mac().0, aemu_net::DEFAULT_GUEST_MAC);
    }

    #[test]
    fn arp_request_gets_queued_reply_via_poll() {
        let mut backend = UserNetBackend::new(UserNetConfig::default());
        // ARP request: who-has 10.0.2.2 tell 10.0.2.15
        let frame = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // dst broadcast
            0x52, 0x54, 0x00, 0x12, 0x34, 0x56, // src guest mac
            0x08, 0x06, // ARP
            0x00, 0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x01, // ethernet/ipv4
            0x52, 0x54, 0x00, 0x12, 0x34, 0x56, // sha
            10, 0, 2, 15, // spa
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // tha
            10, 0, 2, 2, // tpa
        ];
        backend.transmit(&frame);
        let mut out = Vec::new();
        backend.poll(&mut out);
        assert_eq!(out.len(), 1, "expected one ARP reply");
        assert_eq!(&out[0][12..14], &[0x08, 0x06]);
    }
}
