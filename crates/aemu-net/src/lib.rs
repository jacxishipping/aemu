//! User-mode network stack (slirp-style) for the AEMU native microVM.
//!
//! The guest sees a simple Ethernet NIC whose frames the VMM hands to
//! [`UserNet::process_guest_frame`]; frames destined *to* the guest come back
//! either as the return value of that call or from [`UserNet::poll`]. No host
//! socket is bound for the guest link itself: everything is synthesised in
//! user space from raw frames.
//!
//! Services provided:
//! * ARP for the virtual gateway/DNS/guest addresses (answered by smoltcp)
//! * DHCPv4 server (Discover/Request -> Offer/Ack/Nak, lease 3600 s)
//! * ICMP echo to the virtual gateway / DNS / guest address
//! * DNS stub that answers every query with NXDOMAIN
//! * TCP port forwards: a connection from the guest to `guest_ip:guest_port`
//!   is relayed to `127.0.0.1:host_port` on the host through a non-blocking
//!   `std::net::TcpStream` (smoltcp implements the guest-facing TCP).
//!
//! Everything is deterministic given the `now_ms` timestamps passed in, so the
//! crate is testable without any real network or clock.

mod services;
mod wire;

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{ChecksumCapabilities, Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpCidr, IpListenEndpoint};

use wire::{BROADCAST_MAC, ETHERTYPE_ARP, IPPROTO_ICMP, IPPROTO_TCP, IPPROTO_UDP};

/// Default guest MAC address (QEMU's classic 52:54:00:12:34:56).
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// A TCP port forward: guest connections to `guest_ip:guest_port` are
/// relayed to `127.0.0.1:host_port` on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PortForward {
    /// Port on the host loopback interface (127.0.0.1) that the relay dials.
    pub host_port: u16,
    /// Port the guest connects to on the virtual guest address.
    pub guest_port: u16,
}

/// Configuration of the user-mode network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserNetConfig {
    /// IPv4 address handed to the guest via DHCP and used as the guest-facing
    /// interface address. Default `10.0.2.15`.
    pub guest_ip: Ipv4Addr,
    /// Virtual gateway address (also the DHCP server identifier). Default
    /// `10.0.2.2`.
    pub gateway_ip: Ipv4Addr,
    /// Virtual DNS resolver address. Default `10.0.2.3`.
    pub dns_ip: Ipv4Addr,
    /// Subnet prefix length (netmask) advertised via DHCP. Default 24.
    pub prefix_len: u8,
    /// Maximum transmission unit reported to the stack. Default 1500.
    pub mtu: usize,
    /// TCP port forwards, host loopback -> guest service.
    pub forwards: Vec<PortForward>,
}

impl Default for UserNetConfig {
    fn default() -> Self {
        UserNetConfig {
            guest_ip: Ipv4Addr::new(10, 0, 2, 15),
            gateway_ip: Ipv4Addr::new(10, 0, 2, 2),
            dns_ip: Ipv4Addr::new(10, 0, 2, 3),
            prefix_len: 24,
            mtu: 1500,
            forwards: Vec::new(),
        }
    }
}

/// Counters for the user-mode network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UserNetStats {
    /// Frames accepted from the guest in [`UserNet::process_guest_frame`].
    pub rx_frames: u64,
    /// Frames emitted towards the guest (process + poll return values).
    pub tx_frames: u64,
    /// Frames discarded because they were malformed, unsupported, or no
    /// socket could accept them.
    pub dropped: u64,
    /// TCP connections relayed to a host loopback stream.
    pub tcp_connections: u64,
}

const TCP_BUFFER_SIZE: usize = 16 * 1024;
const RELAY_PENDING_CAP: usize = 16 * 1024;
/// Listeners kept ready per forwarded port so simultaneous connections can
/// be accepted while older ones are relayed.
const LISTENERS_PER_FORWARD: usize = 8;
/// Upper bound on pump iterations per call (each round = one smoltcp poll
/// plus relay work).
const MAX_PUMP_ROUNDS: usize = 8;
const TCP_SYN: u8 = 0x02;
const TCP_ACK: u8 = 0x10;

/// In-memory frame device backing the smoltcp interface.
struct NetDevice {
    rx: VecDeque<Vec<u8>>,
    tx: Vec<Vec<u8>>,
    /// Frame currently handed out through an `RxToken` (kept alive while the
    /// token borrows it).
    rx_slot: Option<Vec<u8>>,
    mtu: usize,
}

struct Rx<'a>(&'a [u8]);
struct Tx<'a>(&'a mut Vec<Vec<u8>>);

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0)
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut buf = vec![0u8; len];
        let result = f(&mut buf);
        self.0.push(buf);
        result
    }
}

impl Device for NetDevice {
    type RxToken<'a> = Rx<'a>;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        if self.rx.is_empty() {
            return None;
        }
        self.rx_slot = self.rx.pop_front();
        let slot = self.rx_slot.as_deref()?;
        Some((Rx(slot), Tx(&mut self.tx)))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        Some(Tx(&mut self.tx))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu;
        caps.max_burst_size = None;
        caps.checksum = ChecksumCapabilities::default();
        caps
    }
}

/// One accepted guest TCP connection being relayed to a host loopback stream.
struct RelayConn {
    socket: SocketHandle,
    stream: TcpStream,
    /// Bytes read from the host stream, waiting for room in the smoltcp send
    /// buffer (host -> guest).
    to_guest: VecDeque<u8>,
    /// Bytes read from the smoltcp receive buffer, waiting for the host stream
    /// to accept them (guest -> host).
    to_host: VecDeque<u8>,
    /// Host stream read hit EOF (or failed): no more host -> guest data.
    host_eof: bool,
    /// Host stream write side has been shut down (or failed).
    host_write_closed: bool,
    /// Guest sent FIN: no more guest -> host data.
    guest_eof: bool,
    /// `socket.close()` has been issued after the host EOF.
    close_queued: bool,
}

impl RelayConn {
    fn new(socket: SocketHandle, stream: TcpStream) -> Self {
        RelayConn {
            socket,
            stream,
            to_guest: VecDeque::new(),
            to_host: VecDeque::new(),
            host_eof: false,
            host_write_closed: false,
            guest_eof: false,
            close_queued: false,
        }
    }
}

struct ForwardState {
    host_port: u16,
    guest_port: u16,
    listeners: Vec<SocketHandle>,
    relays: Vec<RelayConn>,
    /// Aborted sockets waiting for smoltcp to emit their reset packet; they
    /// are re-armed as listeners on the next pump round.
    cooling: Vec<SocketHandle>,
}

/// User-mode network stack for a single guest NIC.
pub struct UserNet {
    config: UserNetConfig,
    mac: [u8; 6],
    device: NetDevice,
    iface: Interface,
    sockets: SocketSet<'static>,
    forwards: Vec<ForwardState>,
    stats: UserNetStats,
}

impl UserNet {
    /// Create a new user-mode network from `config`.
    pub fn new(config: UserNetConfig) -> Self {
        let mac = DEFAULT_GUEST_MAC;
        let mut device = NetDevice {
            rx: VecDeque::new(),
            tx: Vec::new(),
            rx_slot: None,
            mtu: config.mtu.max(576),
        };
        let iface_config = IfaceConfig::new(HardwareAddress::Ethernet(
            smoltcp::wire::EthernetAddress(mac),
        ));
        let mut iface = Interface::new(iface_config, &mut device, Instant::from_millis(0));
        iface.update_ip_addrs(|addrs| {
            // Only the guest address lives on the smoltcp interface (its
            // address table is fixed-size). ARP for the gateway and DNS
            // addresses is answered directly in `handle_arp`.
            let _ = addrs.push(IpCidr::new(
                smoltcp::wire::IpAddress::Ipv4(config.guest_ip),
                config.prefix_len.min(32),
            ));
        });
        let mut sockets: SocketSet<'static> = SocketSet::new(Vec::new());

        let mut forwards: Vec<ForwardState> = Vec::with_capacity(config.forwards.len());
        for fwd in &config.forwards {
            let mut listeners = Vec::with_capacity(LISTENERS_PER_FORWARD);
            for _ in 0..LISTENERS_PER_FORWARD {
                if let Some(handle) = add_listener(&mut sockets, config.guest_ip, fwd.guest_port) {
                    listeners.push(handle);
                }
            }
            forwards.push(ForwardState {
                host_port: fwd.host_port,
                guest_port: fwd.guest_port,
                listeners,
                relays: Vec::new(),
                cooling: Vec::new(),
            });
        }

        UserNet {
            config,
            mac,
            device,
            iface,
            sockets,
            forwards,
            stats: UserNetStats::default(),
        }
    }

    /// The guest-facing device MAC address used as Ethernet source for all
    /// frames the stack emits.
    pub fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// The configuration this network was created with.
    pub fn config(&self) -> &UserNetConfig {
        &self.config
    }

    /// Counters for frames processed so far.
    pub fn stats(&self) -> UserNetStats {
        self.stats
    }

    /// Feed one Ethernet frame from the guest NIC and return the frames the
    /// network wants to send back to the guest as a result of this call.
    ///
    /// `now_ms` is a monotonic millisecond timestamp supplied by the caller;
    /// it drives all smoltcp timers (retransmission, delayed ACK, TIME-WAIT).
    pub fn process_guest_frame(&mut self, frame: &[u8], now_ms: u64) -> Vec<Vec<u8>> {
        self.stats.rx_frames += 1;

        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut to_stack = false;
        match wire::ethertype(frame) {
            Some(ETHERTYPE_ARP) => {
                if frame.len() < wire::ETH_HEADER_LEN + 28 {
                    self.stats.dropped += 1;
                } else {
                    to_stack = self.handle_arp(frame, &mut out);
                }
            }
            Some(wire::ETHERTYPE_IPV4) => match wire::parse_ipv4(frame) {
                Some(view) if !view.fragment => match view.proto {
                    IPPROTO_ICMP => self.handle_icmp(&view, &mut out),
                    IPPROTO_UDP => self.handle_udp(&view, &mut out),
                    IPPROTO_TCP => to_stack = self.handle_tcp(&view),
                    _ => self.stats.dropped += 1,
                },
                _ => self.stats.dropped += 1,
            },
            _ => self.stats.dropped += 1,
        }
        if to_stack {
            self.device.rx.push_back(frame.to_vec());
        }

        out.extend(self.pump(now_ms));
        self.stats.tx_frames += out.len() as u64;
        out
    }

    /// Advance timers and relay any pending data without new guest input.
    /// Returns the frames to deliver to the guest NIC.
    pub fn poll(&mut self, now_ms: u64) -> Vec<Vec<u8>> {
        let out = self.pump(now_ms);
        self.stats.tx_frames += out.len() as u64;
        out
    }

    /// Handle an incoming ARP frame. Requests for the guest address go to
    /// smoltcp (so it also learns the guest's MAC); requests for the virtual
    /// gateway/DNS addresses are answered directly because smoltcp's address
    /// table is too small to hold all three.
    fn handle_arp(&mut self, frame: &[u8], out: &mut Vec<Vec<u8>>) -> bool {
        let arp = &frame[wire::ETH_HEADER_LEN..wire::ETH_HEADER_LEN + 28];
        if arp[0..2] != [0, 1] || arp[2..4] != [0x08, 0x00] || arp[4] != 6 || arp[5] != 4 {
            return false;
        }
        let operation = u16::from_be_bytes([arp[6], arp[7]]);
        let sender_mac: [u8; 6] = match arp[8..14].try_into() {
            Ok(m) => m,
            Err(_) => return false,
        };
        let sender_ip = Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]);
        let target_ip = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);
        if target_ip == self.config.guest_ip {
            return true;
        }
        if operation != 1 {
            return false; // only requests are answered
        }
        if target_ip != self.config.gateway_ip && target_ip != self.config.dns_ip {
            return false;
        }
        let payload = wire::build_arp_payload(2, self.mac, target_ip, sender_mac, sender_ip);
        out.push(wire::build_ethernet(
            sender_mac,
            self.mac,
            ETHERTYPE_ARP,
            &payload,
        ));
        false
    }

    /// An ARP reply from the guest announcing its own MAC/IP, fed to smoltcp
    /// so its neighbour cache is filled before we answer the guest's traffic.
    fn arp_announce(&self, guest_mac: [u8; 6], guest_ip: Ipv4Addr) -> Vec<u8> {
        let payload =
            wire::build_arp_payload(2, guest_mac, guest_ip, self.mac, self.config.guest_ip);
        wire::build_ethernet(self.mac, guest_mac, ETHERTYPE_ARP, &payload)
    }

    fn handle_icmp(&mut self, view: &wire::Ipv4View<'_>, out: &mut Vec<Vec<u8>>) {
        let icmp = view.payload;
        let is_owned = view.dst_ip == self.config.gateway_ip
            || view.dst_ip == self.config.dns_ip
            || view.dst_ip == self.config.guest_ip;
        // Echo request (type 8, code 0), at least type/code/checksum/id/seq.
        if icmp.len() >= 8 && icmp[0] == 8 && icmp[1] == 0 && is_owned {
            if wire::checksum16(icmp) != 0 {
                self.stats.dropped += 1;
                return;
            }
            let mut reply = Vec::with_capacity(icmp.len());
            reply.extend_from_slice(&[0, 0, 0, 0]); // type 0 (echo reply), code 0, checksum placeholder
            reply.extend_from_slice(&icmp[4..]); // identifier, sequence, data
            let csum = wire::checksum16(&reply);
            reply[2..4].copy_from_slice(&csum.to_be_bytes());
            out.push(wire::build_ipv4_frame(
                view.src_mac,
                self.mac,
                view.dst_ip,
                view.src_ip,
                IPPROTO_ICMP,
                &reply,
            ));
        } else {
            self.stats.dropped += 1;
        }
    }

    fn handle_udp(&mut self, view: &wire::Ipv4View<'_>, out: &mut Vec<Vec<u8>>) {
        let Some((src_port, dst_port, payload)) = wire::parse_udp(view.payload) else {
            self.stats.dropped += 1;
            return;
        };
        match dst_port {
            67 => {
                // DHCP client -> server.
                match services::dhcp_reply(&self.config, payload) {
                    Some(reply) => {
                        let (dst_mac, dst_ip) = if reply.broadcast {
                            (BROADCAST_MAC, Ipv4Addr::BROADCAST)
                        } else {
                            (reply.client_mac, reply.client_ip)
                        };
                        out.push(wire::build_udp_frame(
                            dst_mac,
                            self.mac,
                            self.config.gateway_ip,
                            dst_ip,
                            67,
                            68,
                            &reply.message,
                        ));
                    }
                    None => self.stats.dropped += 1,
                }
            }
            53 => {
                // DNS query -> stub NXDOMAIN answer.
                let is_resolver = view.dst_ip == self.config.dns_ip
                    || view.dst_ip == self.config.gateway_ip
                    || view.dst_ip == self.config.guest_ip;
                match services::dns_nxdomain(payload) {
                    Some(reply) if is_resolver => {
                        out.push(wire::build_udp_frame(
                            view.src_mac,
                            self.mac,
                            view.dst_ip,
                            view.src_ip,
                            53,
                            src_port,
                            &reply,
                        ));
                    }
                    _ => self.stats.dropped += 1,
                }
            }
            _ => self.stats.dropped += 1,
        }
    }

    /// Validate a guest TCP segment and decide whether smoltcp should see it.
    /// Returns true when the frame was queued for the stack.
    fn handle_tcp(&mut self, view: &wire::Ipv4View<'_>) -> bool {
        let tcp = view.payload;
        // Only the guest address is served: there is no outbound NAT for
        // arbitrary destinations, just virtual services and port forwards.
        if view.dst_ip != self.config.guest_ip || tcp.len() < 20 {
            self.stats.dropped += 1;
            return false;
        }
        let data_offset = usize::from(tcp[12] >> 4) * 4;
        if data_offset < 20 || tcp.len() < data_offset {
            self.stats.dropped += 1;
            return false;
        }
        // smoltcp silently discards bad TCP checksums; count them as dropped.
        let pseudo = wire::pseudo_header(view.src_ip, view.dst_ip, IPPROTO_TCP, tcp.len() as u16);
        if wire::checksum16_parts(&[&pseudo, tcp]) != 0 {
            self.stats.dropped += 1;
            return false;
        }

        let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
        let flags = tcp[13];
        let is_syn = (flags & TCP_SYN) != 0 && (flags & TCP_ACK) == 0;
        let Some(fwd) = self.forwards.iter().find(|f| f.guest_port == dst_port) else {
            self.stats.dropped += 1;
            return false;
        };
        // A SYN needs a free listener; without one smoltcp would drop it
        // silently, so count it as dropped instead.
        if is_syn && fwd.listeners.is_empty() {
            self.stats.dropped += 1;
            return false;
        }
        // Non-SYN segments for ports without any accepted connection (or
        // listener) are noise the guest would get no answer for; let smoltcp
        // handle them (it replies with RST for closed ports).
        // Teach smoltcp the guest's MAC first so replies do not stall on ARP.
        let announce = self.arp_announce(view.src_mac, view.src_ip);
        self.device.rx.push_back(announce);
        true
    }

    /// Drive smoltcp, relay host data and return every frame produced.
    fn pump(&mut self, now_ms: u64) -> Vec<Vec<u8>> {
        let now = Instant::from_millis(now_ms as i64);
        let mut out: Vec<Vec<u8>> = Vec::new();
        self.replenish_listeners();

        for _ in 0..MAX_PUMP_ROUNDS {
            let _ = self.iface.poll(now, &mut self.device, &mut self.sockets);
            let tx = std::mem::take(&mut self.device.tx);
            let mut injected = false;
            for frame in &tx {
                // smoltcp resolves the guest MAC lazily; answer its ARP asks
                // ourselves so the guest sees traffic from a known neighbour.
                if let Some(reply) = self.arp_reply_for(frame) {
                    self.device.rx.push_back(reply);
                    injected = true;
                }
            }
            out.extend(tx);

            let moved = self.pump_forwarders();
            self.replenish_listeners();
            if !injected && !moved {
                break;
            }
        }
        out
    }

    /// Answer an ARP request emitted by smoltcp itself for the guest address.
    /// Returns the ARP reply frame to loop back into the interface input
    /// queue.
    fn arp_reply_for(&self, frame: &[u8]) -> Option<Vec<u8>> {
        if wire::ethertype(frame) != Some(ETHERTYPE_ARP) || frame.len() < wire::ETH_HEADER_LEN + 28
        {
            return None;
        }
        let arp = &frame[wire::ETH_HEADER_LEN..wire::ETH_HEADER_LEN + 28];
        let operation = u16::from_be_bytes([arp[6], arp[7]]);
        if operation != 1 {
            return None;
        }
        let sender_mac: [u8; 6] = arp[8..14].try_into().ok()?;
        let sender_ip = Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]);
        let target_ip = Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]);
        if target_ip != self.config.guest_ip {
            return None;
        }
        let payload = wire::build_arp_payload(2, self.mac, target_ip, sender_mac, sender_ip);
        Some(wire::build_ethernet(
            sender_mac,
            self.mac,
            ETHERTYPE_ARP,
            &payload,
        ))
    }

    fn replenish_listeners(&mut self) {
        for fwd_idx in 0..self.forwards.len() {
            let guest_port = self.forwards[fwd_idx].guest_port;
            while self.forwards[fwd_idx].listeners.len() < LISTENERS_PER_FORWARD {
                match add_listener(&mut self.sockets, self.config.guest_ip, guest_port) {
                    Some(handle) => self.forwards[fwd_idx].listeners.push(handle),
                    None => break,
                }
            }
        }
    }

    /// Accept new guest connections, move bytes in both directions and
    /// recycle finished sockets. Returns true when anything changed that
    /// needs another interface poll to be flushed to the guest.
    fn pump_forwarders(&mut self) -> bool {
        let mut progressed = false;
        let guest_ip = self.config.guest_ip;

        for fwd_idx in 0..self.forwards.len() {
            // 1. Listener slots: keep idle listeners, recycle dead ones, and
            //    turn accepted ones into relays.
            let listeners = std::mem::take(&mut self.forwards[fwd_idx].listeners);
            let host_port = self.forwards[fwd_idx].host_port;
            let guest_port = self.forwards[fwd_idx].guest_port;
            let mut still_listening = Vec::with_capacity(listeners.len());
            let mut accepted: Vec<SocketHandle> = Vec::new();
            // Sockets aborted last round have emitted their RST by now;
            // re-arm them as listeners.
            for handle in std::mem::take(&mut self.forwards[fwd_idx].cooling) {
                let sock = self.sockets.get_mut::<tcp::Socket>(handle);
                sock.abort();
                if sock.listen(listen_endpoint(guest_ip, guest_port)).is_ok() {
                    still_listening.push(handle);
                }
            }
            for handle in listeners {
                let sock = self.sockets.get_mut::<tcp::Socket>(handle);
                match sock.state() {
                    tcp::State::Listen => still_listening.push(handle),
                    tcp::State::Closed | tcp::State::TimeWait => {
                        // Unused or finished slot: re-arm as a listener.
                        sock.abort();
                        if sock.listen(listen_endpoint(guest_ip, guest_port)).is_ok() {
                            still_listening.push(handle);
                        }
                        progressed = true;
                    }
                    _ => accepted.push(handle),
                }
            }
            self.forwards[fwd_idx].listeners = still_listening;

            for handle in accepted {
                progressed = true;
                match connect_host(host_port) {
                    Ok(stream) => {
                        self.stats.tcp_connections += 1;
                        self.forwards[fwd_idx]
                            .relays
                            .push(RelayConn::new(handle, stream));
                    }
                    Err(_) => {
                        // Host service unreachable: abort the guest-facing
                        // socket so smoltcp resets the connection on the next
                        // poll, then re-arm the slot as a listener.
                        self.stats.dropped += 1;
                        self.sockets.get_mut::<tcp::Socket>(handle).abort();
                        self.forwards[fwd_idx].cooling.push(handle);
                    }
                }
            }

            // 2. Relay bytes for accepted connections.
            let relays = std::mem::take(&mut self.forwards[fwd_idx].relays);
            let mut remaining = Vec::with_capacity(relays.len());
            for mut relay in relays {
                let handle = relay.socket;
                let (finished, moved) = pump_relay(&mut self.sockets, &mut relay);
                if moved {
                    progressed = true;
                }
                if finished {
                    progressed = true;
                    let sock = self.sockets.get_mut::<tcp::Socket>(handle);
                    sock.abort();
                    if sock.listen(listen_endpoint(guest_ip, guest_port)).is_ok() {
                        self.forwards[fwd_idx].listeners.push(handle);
                    }
                    // `relay.stream` is dropped here, closing the host side.
                } else {
                    remaining.push(relay);
                }
            }
            self.forwards[fwd_idx].relays = remaining;
        }
        progressed
    }
}

fn listen_endpoint(guest_ip: Ipv4Addr, guest_port: u16) -> IpListenEndpoint {
    IpListenEndpoint {
        addr: Some(smoltcp::wire::IpAddress::Ipv4(guest_ip)),
        port: guest_port,
    }
}

fn add_listener(
    sockets: &mut SocketSet<'static>,
    guest_ip: Ipv4Addr,
    guest_port: u16,
) -> Option<SocketHandle> {
    let mut socket = tcp::Socket::new(
        tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
        tcp::SocketBuffer::new(vec![0u8; TCP_BUFFER_SIZE]),
    );
    socket.set_nagle_enabled(false);
    socket.listen(listen_endpoint(guest_ip, guest_port)).ok()?;
    Some(sockets.add(socket))
}

fn connect_host(host_port: u16) -> std::io::Result<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], host_port));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250))?;
    let _ = stream.set_nodelay(true);
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Move bytes for one relay. Returns `(finished, moved)`.
fn pump_relay(sockets: &mut SocketSet<'static>, relay: &mut RelayConn) -> (bool, bool) {
    let mut moved = false;
    let sock = sockets.get_mut::<tcp::Socket>(relay.socket);

    match sock.state() {
        tcp::State::Closed | tcp::State::TimeWait | tcp::State::Listen => {
            return (true, false);
        }
        _ => {}
    }

    // Guest -> host: flush bytes already dequeued from the guest socket.
    while !relay.to_host.is_empty() && !relay.host_write_closed {
        let (front, _) = relay.to_host.as_slices();
        match relay.stream.write(front) {
            Ok(0) => {
                relay.host_write_closed = true;
                relay.to_host.clear();
                moved = true;
                break;
            }
            Ok(n) => {
                relay.to_host.drain(..n);
                moved = true;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
            Err(_) => {
                relay.host_write_closed = true;
                relay.to_host.clear();
                moved = true;
                break;
            }
        }
    }

    // Guest -> host: pull more bytes out of the smoltcp receive buffer while
    // our pending queue has room.
    let mut buf = [0u8; 4096];
    if !relay.guest_eof {
        while relay.to_host.len() < RELAY_PENDING_CAP && sock.can_recv() {
            match sock.recv_slice(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    relay.to_host.extend(&buf[..n]);
                    moved = true;
                }
                Err(_) => {
                    // No more data will arrive on the guest -> host half.
                    relay.guest_eof = true;
                    moved = true;
                    break;
                }
            }
        }
    }
    // The guest sent FIN (remote half closed) and every buffered byte has
    // been drained: no more guest -> host data will ever arrive.
    if !relay.guest_eof
        && !sock.can_recv()
        && matches!(
            sock.state(),
            tcp::State::CloseWait
                | tcp::State::Closing
                | tcp::State::LastAck
                | tcp::State::TimeWait
                | tcp::State::Closed
        )
    {
        relay.guest_eof = true;
        moved = true;
    }

    // Host -> guest: read from the host stream into our pending queue.
    if !relay.host_eof {
        while relay.to_guest.len() < RELAY_PENDING_CAP {
            match relay.stream.read(&mut buf) {
                Ok(0) => {
                    relay.host_eof = true;
                    moved = true;
                    break;
                }
                Ok(n) => {
                    relay.to_guest.extend(&buf[..n]);
                    moved = true;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => {
                    relay.host_eof = true;
                    moved = true;
                    break;
                }
            }
        }
    }

    // Host -> guest: push pending bytes into the smoltcp send buffer.
    while !relay.to_guest.is_empty() && sock.can_send() {
        let (front, _) = relay.to_guest.as_slices();
        match sock.send_slice(front) {
            Ok(0) => break,
            Ok(n) => {
                relay.to_guest.drain(..n);
                moved = true;
            }
            Err(_) => break,
        }
    }

    // Guest finished sending: forward the half-close to the host stream once
    // every byte has been written.
    if relay.guest_eof && relay.to_host.is_empty() && !relay.host_write_closed {
        relay.host_write_closed = true;
        let _ = relay.stream.shutdown(Shutdown::Write);
        moved = true;
    }

    // Host finished sending and every pending byte is in the smoltcp send
    // buffer: close our transmit half towards the guest.
    if relay.host_eof
        && relay.to_guest.is_empty()
        && !relay.close_queued
        && matches!(
            sock.state(),
            tcp::State::Established | tcp::State::CloseWait
        )
    {
        sock.close();
        relay.close_queued = true;
        moved = true;
    }

    // Guest reset the connection abruptly or it fully closed after our FIN:
    // the relay is over and the handle goes back to the listener pool.
    let finished = !sock.is_open() && relay.to_guest.is_empty() && relay.to_host.is_empty();
    (finished, moved)
}
