//! Black-box integration tests for `aemu-net`.
//!
//! Every test hand-builds raw Ethernet frames (with valid IPv4/ICMP/UDP/TCP
//! checksums) as the guest would send them, feeds them through
//! `UserNet::process_guest_frame` and inspects the raw frames that come back.
//! Time is synthetic (`now_ms`), so tests are deterministic and fast.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener};
use std::thread;
use std::time::Duration;

use aemu_net::{DEFAULT_GUEST_MAC, PortForward, UserNet, UserNetConfig};

// ---------------------------------------------------------------------------
// Wire helpers (guest side, independent of the crate's internals)
// ---------------------------------------------------------------------------

const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];
const ETH_IPV4: u16 = 0x0800;
const ETH_ARP: u16 = 0x0806;

const TCP_FIN: u8 = 0x01;
const TCP_SYN: u8 = 0x02;
const TCP_RST: u8 = 0x04;
const TCP_PSH: u8 = 0x08;
const TCP_ACK: u8 = 0x10;

fn checksum(parts: &[&[u8]]) -> u16 {
    let mut data: Vec<u8> = Vec::new();
    for p in parts {
        data.extend_from_slice(p);
    }
    let mut sum: u32 = 0;
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
    }
    if let [b] = chunks.remainder() {
        sum += u32::from(u16::from_be_bytes([*b, 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn eth(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(14 + payload.len());
    f.extend_from_slice(&dst);
    f.extend_from_slice(&src);
    f.extend_from_slice(&ethertype.to_be_bytes());
    f.extend_from_slice(payload);
    f
}

fn ipv4(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload: &[u8]) -> Vec<u8> {
    let total = 20 + payload.len();
    let mut ip = vec![0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, proto, 0, 0];
    ip[2..4].copy_from_slice(&(total as u16).to_be_bytes());
    ip.extend_from_slice(&src.octets());
    ip.extend_from_slice(&dst.octets());
    let csum = checksum(&[&ip]);
    ip[10..12].copy_from_slice(&csum.to_be_bytes());
    ip.extend_from_slice(payload);
    ip
}

fn pseudo(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, len: u16) -> [u8; 12] {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&src.octets());
    p[4..8].copy_from_slice(&dst.octets());
    p[9] = proto;
    p[10..12].copy_from_slice(&len.to_be_bytes());
    p
}

fn udp_datagram(src: Ipv4Addr, dst: Ipv4Addr, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let len = 8 + payload.len();
    let mut u = Vec::with_capacity(len);
    u.extend_from_slice(&sport.to_be_bytes());
    u.extend_from_slice(&dport.to_be_bytes());
    u.extend_from_slice(&(len as u16).to_be_bytes());
    u.extend_from_slice(&[0, 0]);
    u.extend_from_slice(payload);
    let csum = checksum(&[&pseudo(src, dst, 17, len as u16), &u]);
    let csum = if csum == 0 { 0xffff } else { csum };
    u[6..8].copy_from_slice(&csum.to_be_bytes());
    u
}

/// Build a guest ICMP echo request frame.
fn icmp_echo_frame(
    dst_mac: [u8; 6],
    src: Ipv4Addr,
    dst: Ipv4Addr,
    id: u16,
    seq: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut icmp = vec![8, 0, 0, 0];
    icmp.extend_from_slice(&id.to_be_bytes());
    icmp.extend_from_slice(&seq.to_be_bytes());
    icmp.extend_from_slice(data);
    let csum = checksum(&[&icmp]);
    icmp[2..4].copy_from_slice(&csum.to_be_bytes());
    eth(dst_mac, GUEST_MAC, ETH_IPV4, &ipv4(src, dst, 1, &icmp))
}

/// Build a guest TCP segment frame.
#[allow(clippy::too_many_arguments)]
fn tcp_frame(
    dst_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    let mut t = Vec::with_capacity(20 + payload.len());
    t.extend_from_slice(&sport.to_be_bytes());
    t.extend_from_slice(&dport.to_be_bytes());
    t.extend_from_slice(&seq.to_be_bytes());
    t.extend_from_slice(&ack.to_be_bytes());
    t.push(0x50); // data offset 5 (20 bytes)
    t.push(flags);
    t.extend_from_slice(&64240u16.to_be_bytes()); // window
    t.extend_from_slice(&[0, 0]); // checksum
    t.extend_from_slice(&[0, 0]); // urgent pointer
    t.extend_from_slice(payload);
    let len = t.len() as u16;
    let csum = checksum(&[&pseudo(src_ip, dst_ip, 6, len), &t]);
    t[16..18].copy_from_slice(&csum.to_be_bytes());
    eth(dst_mac, GUEST_MAC, ETH_IPV4, &ipv4(src_ip, dst_ip, 6, &t))
}

// ---------------------------------------------------------------------------
// Parsers for frames emitted by the stack
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedFrame {
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    ethertype: u16,
    payload: Vec<u8>,
}

fn parse_frame(raw: &[u8]) -> ParsedFrame {
    assert!(raw.len() >= 14, "short ethernet frame: {raw:?}");
    ParsedFrame {
        dst_mac: raw[0..6].try_into().unwrap(),
        src_mac: raw[6..12].try_into().unwrap(),
        ethertype: u16::from_be_bytes([raw[12], raw[13]]),
        payload: raw[14..].to_vec(),
    }
}

#[derive(Debug, Clone)]
struct IpView {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    proto: u8,
    payload: Vec<u8>,
}

impl ParsedFrame {
    fn ip(&self) -> Option<IpView> {
        if self.ethertype != ETH_IPV4 {
            return None;
        }
        let ip = &self.payload;
        assert!(ip.len() >= 20);
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        let total = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
        assert_eq!(total, ip.len(), "IPv4 total length mismatch");
        assert_eq!(checksum(&[&ip[..ihl]]), 0, "bad IPv4 header checksum");
        Some(IpView {
            src: Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]),
            dst: Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]),
            proto: ip[9],
            payload: ip[ihl..total].to_vec(),
        })
    }
}

#[derive(Debug, Clone)]
struct UdpView {
    sport: u16,
    dport: u16,
    payload: Vec<u8>,
}

fn parse_udp(ip: &IpView) -> UdpView {
    assert_eq!(ip.proto, 17);
    let u = &ip.payload;
    assert!(u.len() >= 8);
    let len = usize::from(u16::from_be_bytes([u[4], u[5]]));
    assert_eq!(len, u.len(), "UDP length mismatch");
    assert_ne!(u[6] | u[7], 0, "UDP checksum must be set");
    let csum = checksum(&[&pseudo(ip.src, ip.dst, 17, len as u16), u]);
    assert_eq!(csum, 0, "bad UDP checksum");
    UdpView {
        sport: u16::from_be_bytes([u[0], u[1]]),
        dport: u16::from_be_bytes([u[2], u[3]]),
        payload: u[8..len].to_vec(),
    }
}

#[derive(Debug, Clone)]
struct TcpView {
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: Vec<u8>,
}

fn parse_tcp(ip: &IpView) -> TcpView {
    assert_eq!(ip.proto, 6);
    let t = &ip.payload;
    assert!(t.len() >= 20);
    let csum = checksum(&[&pseudo(ip.src, ip.dst, 6, t.len() as u16), t]);
    assert_eq!(csum, 0, "bad TCP checksum");
    let data_offset = usize::from(t[12] >> 4) * 4;
    TcpView {
        sport: u16::from_be_bytes([t[0], t[1]]),
        dport: u16::from_be_bytes([t[2], t[3]]),
        seq: u32::from_be_bytes(t[4..8].try_into().unwrap()),
        ack: u32::from_be_bytes(t[8..12].try_into().unwrap()),
        flags: t[13],
        payload: t[data_offset..].to_vec(),
    }
}

fn tcp_frames(frames: &[Vec<u8>]) -> Vec<TcpView> {
    frames
        .iter()
        .filter_map(|f| {
            let pf = parse_frame(f);
            let ip = pf.ip()?;
            if ip.proto != 6 {
                return None;
            }
            Some(parse_tcp(&ip))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Guest-side ARP / DHCP / DNS builders
// ---------------------------------------------------------------------------

fn arp_request(sender_mac: [u8; 6], sender_ip: Ipv4Addr, target_ip: Ipv4Addr) -> Vec<u8> {
    let mut arp = Vec::with_capacity(28);
    arp.extend_from_slice(&1u16.to_be_bytes());
    arp.extend_from_slice(&ETH_IPV4.to_be_bytes());
    arp.push(6);
    arp.push(4);
    arp.extend_from_slice(&1u16.to_be_bytes()); // request
    arp.extend_from_slice(&sender_mac);
    arp.extend_from_slice(&sender_ip.octets());
    arp.extend_from_slice(&[0u8; 6]);
    arp.extend_from_slice(&target_ip.octets());
    eth(BROADCAST_MAC, sender_mac, ETH_ARP, &arp)
}

fn dhcp_message(xid: u32, msg_type: u8, flags: u16, ciaddr: Ipv4Addr, extra: &[u8]) -> Vec<u8> {
    let mut m = vec![0u8; 236];
    m[0] = 1; // request
    m[1] = 1; // ethernet
    m[2] = 6; // hlen
    m[3] = 0;
    m[4..8].copy_from_slice(&xid.to_be_bytes());
    m[10..12].copy_from_slice(&flags.to_be_bytes());
    m[12..16].copy_from_slice(&ciaddr.octets());
    m[28..34].copy_from_slice(&GUEST_MAC);
    m.extend_from_slice(&[0x63, 0x82, 0x53, 0x63]);
    m.extend_from_slice(&[53, 1, msg_type]);
    m.extend_from_slice(extra);
    m.push(255);
    m
}

fn dhcp_frame(payload: &[u8], dst_mac: [u8; 6], src_ip: Ipv4Addr, dst_ip: Ipv4Addr) -> Vec<u8> {
    let udp = udp_datagram(src_ip, dst_ip, 68, 67, payload);
    eth(
        dst_mac,
        GUEST_MAC,
        ETH_IPV4,
        &ipv4(src_ip, dst_ip, 17, &udp),
    )
}

fn dhcp_options(msg: &[u8]) -> (Vec<(u8, Vec<u8>)>, bool) {
    assert!(msg.len() >= 240, "DHCP message too short");
    assert_eq!(
        &msg[236..240],
        &[0x63, 0x82, 0x53, 0x63],
        "bad magic cookie"
    );
    let mut out = Vec::new();
    let mut i = 240;
    let mut ended = false;
    while i < msg.len() {
        let code = msg[i];
        if code == 255 {
            ended = true;
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        let len = usize::from(msg[i + 1]);
        out.push((code, msg[i + 2..i + 2 + len].to_vec()));
        i += 2 + len;
    }
    (out, ended)
}

fn opt(opts: &[(u8, Vec<u8>)], code: u8) -> Option<&Vec<u8>> {
    opts.iter().find(|(c, _)| *c == code).map(|(_, v)| v)
}

fn dns_query_payload(id: u16, name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    p.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
    p.extend_from_slice(&[0; 6]); // AN/NS/AR counts
    for label in name.split('.') {
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&1u16.to_be_bytes()); // QTYPE A
    p.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    p
}

// ---------------------------------------------------------------------------
// Config / basic API
// ---------------------------------------------------------------------------

#[test]
fn default_config_values() {
    let cfg = UserNetConfig::default();
    assert_eq!(cfg.guest_ip, Ipv4Addr::new(10, 0, 2, 15));
    assert_eq!(cfg.gateway_ip, Ipv4Addr::new(10, 0, 2, 2));
    assert_eq!(cfg.dns_ip, Ipv4Addr::new(10, 0, 2, 3));
    assert_eq!(cfg.prefix_len, 24);
    assert_eq!(cfg.mtu, 1500);
    assert!(cfg.forwards.is_empty());

    let mut net = UserNet::new(UserNetConfig::default());
    assert_eq!(net.mac(), DEFAULT_GUEST_MAC);
    assert_eq!(net.mac(), [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
    assert_eq!(net.stats(), aemu_net::UserNetStats::default());
    assert!(net.poll(0).is_empty());
}

#[test]
fn stats_account_frames_and_drops() {
    let mut net = UserNet::new(UserNetConfig::default());
    let out = net.process_guest_frame(
        &arp_request(
            GUEST_MAC,
            Ipv4Addr::new(10, 0, 2, 15),
            Ipv4Addr::new(10, 0, 2, 2),
        ),
        0,
    );
    assert_eq!(out.len(), 1);
    assert_eq!(net.stats().rx_frames, 1);
    assert_eq!(net.stats().tx_frames, 1);
    assert_eq!(net.stats().dropped, 0);

    // Garbage frames are dropped and produce no output.
    assert!(net.process_guest_frame(&[], 10).is_empty());
    assert!(net.process_guest_frame(&[0u8; 20], 20).is_empty());
    let mut bogus = eth(GUEST_MAC, GUEST_MAC, 0x86dd, &[0u8; 40]);
    assert!(net.process_guest_frame(&bogus, 30).is_empty());
    bogus.truncate(13);
    assert!(net.process_guest_frame(&bogus, 40).is_empty());
    let stats = net.stats();
    assert_eq!(stats.rx_frames, 5);
    assert_eq!(stats.tx_frames, 1);
    assert_eq!(stats.dropped, 4);
    assert_eq!(stats.tcp_connections, 0);
}

// ---------------------------------------------------------------------------
// ARP
// ---------------------------------------------------------------------------

#[test]
fn arp_answered_for_gateway_dns_and_guest() {
    let guest_ip = Ipv4Addr::new(10, 0, 2, 15);
    for target in [
        Ipv4Addr::new(10, 0, 2, 2),
        Ipv4Addr::new(10, 0, 2, 3),
        Ipv4Addr::new(10, 0, 2, 15),
    ] {
        let mut net = UserNet::new(UserNetConfig::default());
        let req = arp_request(GUEST_MAC, guest_ip, target);
        let out = net.process_guest_frame(&req, 0);
        assert_eq!(out.len(), 1, "expected one ARP reply for {target}");
        let pf = parse_frame(&out[0]);
        assert_eq!(pf.ethertype, ETH_ARP);
        assert_eq!(pf.dst_mac, GUEST_MAC);
        assert_eq!(pf.src_mac, DEFAULT_GUEST_MAC);
        let arp = &pf.payload;
        assert_eq!(arp.len(), 28);
        assert_eq!(u16::from_be_bytes([arp[0], arp[1]]), 1);
        assert_eq!(u16::from_be_bytes([arp[2], arp[3]]), 0x0800);
        assert_eq!(arp[4], 6);
        assert_eq!(arp[5], 4);
        assert_eq!(u16::from_be_bytes([arp[6], arp[7]]), 2, "reply opcode");
        assert_eq!(&arp[8..14], &DEFAULT_GUEST_MAC);
        assert_eq!(Ipv4Addr::new(arp[14], arp[15], arp[16], arp[17]), target);
        assert_eq!(&arp[18..24], &GUEST_MAC);
        assert_eq!(Ipv4Addr::new(arp[24], arp[25], arp[26], arp[27]), guest_ip);
    }
}

#[test]
fn arp_for_unknown_address_is_ignored() {
    let mut net = UserNet::new(UserNetConfig::default());
    let req = arp_request(
        GUEST_MAC,
        Ipv4Addr::new(10, 0, 2, 15),
        Ipv4Addr::new(10, 0, 2, 99),
    );
    let out = net.process_guest_frame(&req, 0);
    assert!(out.iter().all(|f| parse_frame(f).ethertype != ETH_ARP));
    assert!(out.is_empty());
}

// ---------------------------------------------------------------------------
// DHCP
// ---------------------------------------------------------------------------

#[test]
fn dhcp_discover_offer_then_request_ack() {
    let mut net = UserNet::new(UserNetConfig::default());
    let xid = 0xdead_beefu32;

    // Discover: broadcast from 0.0.0.0 to 255.255.255.255 with the broadcast flag.
    let discover = dhcp_message(xid, 1, 0x8000, Ipv4Addr::UNSPECIFIED, &[]);
    let frame = dhcp_frame(
        &discover,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    let out = net.process_guest_frame(&frame, 0);
    assert_eq!(out.len(), 1, "expected one DHCP Offer");
    let pf = parse_frame(&out[0]);
    assert_eq!(
        pf.dst_mac, BROADCAST_MAC,
        "broadcast flag -> broadcast reply"
    );
    assert_eq!(pf.src_mac, DEFAULT_GUEST_MAC);
    let ip = pf.ip().unwrap();
    assert_eq!(ip.src, Ipv4Addr::new(10, 0, 2, 2));
    assert_eq!(ip.dst, Ipv4Addr::BROADCAST);
    let udp = parse_udp(&ip);
    assert_eq!(udp.sport, 67);
    assert_eq!(udp.dport, 68);
    let msg = &udp.payload;
    assert_eq!(msg[0], 2, "BOOTREPLY");
    assert_eq!(msg[1], 1);
    assert_eq!(msg[2], 6);
    assert_eq!(&msg[4..8], &xid.to_be_bytes());
    assert_eq!(&msg[10..12], &0x8000u16.to_be_bytes(), "flags echoed");
    assert_eq!(
        Ipv4Addr::new(msg[12], msg[13], msg[14], msg[15]),
        Ipv4Addr::UNSPECIFIED
    );
    assert_eq!(
        Ipv4Addr::new(msg[16], msg[17], msg[18], msg[19]),
        Ipv4Addr::new(10, 0, 2, 15)
    );
    assert_eq!(
        Ipv4Addr::new(msg[20], msg[21], msg[22], msg[23]),
        Ipv4Addr::new(10, 0, 2, 2)
    );
    assert_eq!(&msg[28..34], &GUEST_MAC, "chaddr echoed");
    let (opts, ended) = dhcp_options(msg);
    assert!(ended, "options must end with 255");
    assert_eq!(opt(&opts, 53), Some(&vec![2u8]), "Offer");
    assert_eq!(
        opt(&opts, 54),
        Some(&vec![10, 0, 2, 2]),
        "server identifier"
    );
    assert_eq!(
        opt(&opts, 51),
        Some(&3600u32.to_be_bytes().to_vec()),
        "lease 3600"
    );
    assert_eq!(opt(&opts, 1), Some(&vec![255, 255, 255, 0]), "subnet mask");
    assert_eq!(opt(&opts, 3), Some(&vec![10, 0, 2, 2]), "router");
    assert_eq!(opt(&opts, 6), Some(&vec![10, 0, 2, 3]), "dns");
    assert_eq!(
        opt(&opts, 28),
        Some(&vec![10, 0, 2, 255]),
        "broadcast address"
    );

    // Request for the offered address, naming us as server id.
    let request = dhcp_message(
        xid,
        3,
        0x8000,
        Ipv4Addr::UNSPECIFIED,
        &[50, 4, 10, 0, 2, 15, 54, 4, 10, 0, 2, 2],
    );
    let frame = dhcp_frame(
        &request,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    let out = net.process_guest_frame(&frame, 10);
    assert_eq!(out.len(), 1, "expected one DHCP Ack");
    let pf = parse_frame(&out[0]);
    assert_eq!(pf.dst_mac, BROADCAST_MAC);
    let ip = pf.ip().unwrap();
    let udp = parse_udp(&ip);
    assert_eq!((udp.sport, udp.dport), (67, 68));
    let msg = &udp.payload;
    assert_eq!(msg[0], 2);
    assert_eq!(&msg[4..8], &xid.to_be_bytes());
    assert_eq!(
        Ipv4Addr::new(msg[16], msg[17], msg[18], msg[19]),
        Ipv4Addr::new(10, 0, 2, 15)
    );
    let (opts, ended) = dhcp_options(msg);
    assert!(ended);
    assert_eq!(opt(&opts, 53), Some(&vec![5u8]), "Ack");
    assert_eq!(opt(&opts, 54), Some(&vec![10, 0, 2, 2]));
    assert_eq!(opt(&opts, 51), Some(&3600u32.to_be_bytes().to_vec()));
    assert_eq!(opt(&opts, 3), Some(&vec![10, 0, 2, 2]));
    assert_eq!(opt(&opts, 6), Some(&vec![10, 0, 2, 3]));

    assert_eq!(net.stats().dropped, 0);
}

#[test]
fn dhcp_offer_is_unicast_when_broadcast_bit_clear() {
    let mut net = UserNet::new(UserNetConfig::default());
    let discover = dhcp_message(0x0102_0304, 1, 0x0000, Ipv4Addr::UNSPECIFIED, &[]);
    let frame = dhcp_frame(
        &discover,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    let out = net.process_guest_frame(&frame, 0);
    assert_eq!(out.len(), 1);
    let pf = parse_frame(&out[0]);
    assert_eq!(
        pf.dst_mac, GUEST_MAC,
        "no broadcast flag -> unicast to client MAC"
    );
    let ip = pf.ip().unwrap();
    assert_eq!(
        ip.dst,
        Ipv4Addr::new(10, 0, 2, 15),
        "unicast to offered yiaddr"
    );
}

#[test]
fn dhcp_request_for_other_address_gets_nak() {
    let mut net = UserNet::new(UserNetConfig::default());
    let request = dhcp_message(
        0x1122_3344,
        3,
        0x8000,
        Ipv4Addr::UNSPECIFIED,
        &[50, 4, 10, 0, 2, 77],
    );
    let frame = dhcp_frame(
        &request,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    let out = net.process_guest_frame(&frame, 0);
    assert_eq!(out.len(), 1);
    let pf = parse_frame(&out[0]);
    assert_eq!(pf.dst_mac, BROADCAST_MAC);
    let ip = pf.ip().unwrap();
    let udp = parse_udp(&ip);
    let (opts, ended) = dhcp_options(&udp.payload);
    assert!(ended);
    assert_eq!(opt(&opts, 53), Some(&vec![6u8]), "Nak");
    assert_eq!(opt(&opts, 54), Some(&vec![10, 0, 2, 2]));
}

#[test]
fn dhcp_nak_when_request_names_another_server() {
    let mut net = UserNet::new(UserNetConfig::default());
    let request = dhcp_message(7, 3, 0x8000, Ipv4Addr::UNSPECIFIED, &[54, 4, 10, 0, 2, 9]);
    let frame = dhcp_frame(
        &request,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    let out = net.process_guest_frame(&frame, 0);
    let udp = parse_udp(&parse_frame(&out[0]).ip().unwrap());
    let (opts, _) = dhcp_options(&udp.payload);
    assert_eq!(opt(&opts, 53), Some(&vec![6u8]));
}

#[test]
fn dhcp_malformed_or_other_message_types_are_dropped() {
    let mut net = UserNet::new(UserNetConfig::default());
    // Release (type 7) is not answered.
    let release = dhcp_message(9, 7, 0x8000, Ipv4Addr::new(10, 0, 2, 15), &[]);
    let frame = dhcp_frame(
        &release,
        BROADCAST_MAC,
        Ipv4Addr::new(10, 0, 2, 15),
        Ipv4Addr::BROADCAST,
    );
    assert!(net.process_guest_frame(&frame, 0).is_empty());
    // Bad magic cookie.
    let mut bad = dhcp_message(9, 1, 0x8000, Ipv4Addr::UNSPECIFIED, &[]);
    bad[236] = 0;
    let frame = dhcp_frame(
        &bad,
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    assert!(net.process_guest_frame(&frame, 0).is_empty());
    // Truncated.
    let frame = dhcp_frame(
        &bad[..100],
        BROADCAST_MAC,
        Ipv4Addr::UNSPECIFIED,
        Ipv4Addr::BROADCAST,
    );
    assert!(net.process_guest_frame(&frame, 0).is_empty());
    assert_eq!(net.stats().dropped, 3);
}

// ---------------------------------------------------------------------------
// ICMP
// ---------------------------------------------------------------------------

#[test]
fn icmp_echo_request_to_gateway_gets_reply() {
    let mut net = UserNet::new(UserNetConfig::default());
    let guest_ip = Ipv4Addr::new(10, 0, 2, 15);
    for target in [Ipv4Addr::new(10, 0, 2, 2), Ipv4Addr::new(10, 0, 2, 3)] {
        let frame = icmp_echo_frame(
            DEFAULT_GUEST_MAC,
            guest_ip,
            target,
            0x1234,
            7,
            b"hello-icmp",
        );
        let out = net.process_guest_frame(&frame, 0);
        assert_eq!(out.len(), 1);
        let pf = parse_frame(&out[0]);
        assert_eq!(pf.dst_mac, GUEST_MAC);
        assert_eq!(pf.src_mac, DEFAULT_GUEST_MAC);
        let ip = pf.ip().unwrap();
        assert_eq!(ip.proto, 1);
        assert_eq!(ip.src, target, "reply source is the pinged address");
        assert_eq!(ip.dst, guest_ip);
        let icmp = &ip.payload;
        assert_eq!(icmp[0], 0, "echo reply type");
        assert_eq!(icmp[1], 0);
        assert_eq!(checksum(&[icmp]), 0, "bad ICMP checksum");
        assert_eq!(&icmp[4..6], &0x1234u16.to_be_bytes());
        assert_eq!(&icmp[6..8], &7u16.to_be_bytes());
        assert_eq!(&icmp[8..], b"hello-icmp");
    }
}

// ---------------------------------------------------------------------------
// DNS stub
// ---------------------------------------------------------------------------

#[test]
fn dns_query_to_resolver_gets_nxdomain() {
    let mut net = UserNet::new(UserNetConfig::default());
    let guest_ip = Ipv4Addr::new(10, 0, 2, 15);
    let dns_ip = Ipv4Addr::new(10, 0, 2, 3);
    let query = dns_query_payload(0xabcd, "example.com");
    let datagram = udp_datagram(guest_ip, dns_ip, 5353, 53, &query);
    let frame = eth(
        DEFAULT_GUEST_MAC,
        GUEST_MAC,
        ETH_IPV4,
        &ipv4(guest_ip, dns_ip, 17, &datagram),
    );
    let out = net.process_guest_frame(&frame, 0);
    assert_eq!(out.len(), 1);
    let pf = parse_frame(&out[0]);
    assert_eq!(pf.dst_mac, GUEST_MAC);
    let ip = pf.ip().unwrap();
    assert_eq!(ip.src, dns_ip);
    assert_eq!(ip.dst, guest_ip);
    let udp = parse_udp(&ip);
    assert_eq!(udp.sport, 53);
    assert_eq!(udp.dport, 5353);
    let r = &udp.payload;
    assert_eq!(&r[0..2], &0xabcdu16.to_be_bytes(), "id echoed");
    assert_eq!(r[2] & 0x80, 0x80, "QR response bit");
    assert_eq!(r[3] & 0x0f, 3, "RCODE NXDOMAIN");
    assert_eq!(u16::from_be_bytes([r[4], r[5]]), 1, "question echoed");
    assert_eq!(u16::from_be_bytes([r[6], r[7]]), 0, "no answers");
    assert_eq!(&r[12..], &query[12..], "question section identical");
}

// ---------------------------------------------------------------------------
// TCP port forward
// ---------------------------------------------------------------------------

/// Guest-side TCP endpoint state for talking to a forwarded port.
struct GuestTcp {
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    sport: u16,
    dport: u16,
    seq: u32,
    ack: u32,
    out: Vec<u8>,
    saw_fin: bool,
    saw_rst: bool,
}

impl GuestTcp {
    fn new(port: u16) -> Self {
        let ip = Ipv4Addr::new(10, 0, 2, 15);
        GuestTcp {
            src_ip: ip,
            dst_ip: ip,
            sport: 40000,
            dport: port,
            seq: 1000,
            ack: 0,
            out: Vec::new(),
            saw_fin: false,
            saw_rst: false,
        }
    }

    fn frame(&self, flags: u8, payload: &[u8]) -> Vec<u8> {
        tcp_frame(
            [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
            self.src_ip,
            self.dst_ip,
            self.sport,
            self.dport,
            self.seq,
            self.ack,
            flags,
            payload,
        )
    }

    /// Absorb segments addressed to this guest connection, updating ack/seq
    /// and collecting in-order payload bytes. Returns true if `out` grew.
    fn absorb(&mut self, frames: &[Vec<u8>]) -> bool {
        let before = self.out.len();
        for seg in tcp_frames(frames) {
            if seg.dport != self.sport || seg.sport != self.dport {
                continue;
            }
            if seg.flags & TCP_RST != 0 {
                self.saw_rst = true;
                continue;
            }
            if seg.flags & TCP_SYN != 0 {
                assert_eq!(seg.ack, self.seq + 1, "SYN-ACK must acknowledge our SYN");
                self.ack = seg.seq.wrapping_add(1);
                self.seq += 1;
            }
            if !seg.payload.is_empty() {
                if seg.seq == self.ack {
                    self.out.extend_from_slice(&seg.payload);
                    self.ack += seg.payload.len() as u32;
                    self.seq += seg.payload.len() as u32;
                } else if (seg.seq.wrapping_sub(self.ack) as i32) > 0 {
                    panic!("out-of-order segment: seq {} ack {}", seg.seq, self.ack);
                }
                // else duplicate retransmission: ignore.
            }
            if seg.flags & TCP_FIN != 0 && !self.saw_fin {
                self.saw_fin = true;
                self.ack += 1;
                self.seq += 1;
            }
        }
        self.out.len() > before
    }
}

fn free_local_port_with_echo_server(expected: &'static [u8]) -> (u16, thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut buf = [0u8; 256];
        // Echo every chunk until the guest closes its write half.
        let mut seen = Vec::new();
        loop {
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    s.write_all(&buf[..n]).unwrap();
                }
                Err(_) => break,
            }
        }
        s.write_all(b"bye").unwrap();
        s.flush().unwrap();
        let _ = s.shutdown(Shutdown::Write);
        let _ = expected;
        seen
    });
    (port, handle)
}

#[test]
fn tcp_forward_completes_handshake_and_round_trips_data() {
    let (host_port, server) = free_local_port_with_echo_server(b"");
    let config = UserNetConfig {
        forwards: vec![PortForward {
            host_port,
            guest_port: 8080,
        }],
        ..UserNetConfig::default()
    };
    let mut net = UserNet::new(config);
    let mut guest = GuestTcp::new(8080);
    let mut now: u64 = 0;

    // SYN -> SYN-ACK.
    let mut pending: Vec<Vec<u8>> = Vec::new();
    let frames = net.process_guest_frame(&guest.frame(TCP_SYN, &[]), now);
    now += 10;
    pending.extend(frames);
    guest.absorb(&pending);
    assert!(guest.ack != 0, "expected a SYN-ACK from the forwarded port");
    assert_eq!(guest.seq, 1001, "SYN consumed one sequence number");
    pending.clear();

    // ACK completing the handshake.
    let frames = net.process_guest_frame(&guest.frame(TCP_ACK, &[]), now);
    now += 10;
    pending.extend(frames);
    guest.absorb(&pending);
    pending.clear();

    // Send a payload and wait for the echo from the host server.
    let frames = net.process_guest_frame(&guest.frame(TCP_PSH | TCP_ACK, b"hello forward"), now);
    now += 10;
    pending.extend(frames);
    guest.absorb(&pending);
    pending.clear();
    for _ in 0..400 {
        if guest.out == b"hello forward" {
            break;
        }
        let frames = net.poll(now);
        now += 10;
        pending.extend(frames);
        guest.absorb(&pending);
        pending.clear();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        guest.out, b"hello forward",
        "payload must round-trip through the host"
    );
    assert_eq!(net.stats().tcp_connections, 1);

    // Send half-close (FIN) -> host server echoes "bye" then closes.
    let frames = net.process_guest_frame(&guest.frame(TCP_FIN | TCP_ACK, &[]), now);
    now += 10;
    pending.extend(frames);
    guest.absorb(&pending);
    for _ in 0..400 {
        if guest.saw_fin && guest.out.ends_with(b"bye") {
            break;
        }
        let frames = net.poll(now);
        now += 10;
        pending.extend(frames);
        guest.absorb(&pending);
        pending.clear();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(guest.out, b"hello forwardbye");
    assert!(
        guest.saw_fin,
        "forwarder must relay the host FIN to the guest"
    );
    // Final ACK for the server's FIN.
    let frames = net.process_guest_frame(&guest.frame(TCP_ACK, &[]), now);
    pending.extend(frames);
    guest.absorb(&pending);

    let seen_by_host = server.join().unwrap();
    assert_eq!(seen_by_host, b"hello forward");
    let stats = net.stats();
    assert_eq!(stats.tcp_connections, 1);
    assert_eq!(stats.dropped, 0);
}

#[test]
fn tcp_syn_to_forwarded_port_without_host_service_is_reset() {
    // Bind then drop a listener so the port is (almost certainly) closed.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = listener.local_addr().unwrap().port();
    drop(listener);

    let config = UserNetConfig {
        forwards: vec![PortForward {
            host_port,
            guest_port: 9090,
        }],
        ..UserNetConfig::default()
    };
    let mut net = UserNet::new(config);
    let guest = GuestTcp::new(9090);
    let mut now = 0;

    let mut frames = net.process_guest_frame(&guest.frame(TCP_SYN, &[]), now);
    now += 10;
    frames.extend(net.poll(now));
    let segs = tcp_frames(&frames);
    assert!(
        segs.iter()
            .any(|s| s.flags & TCP_SYN != 0 && s.flags & TCP_ACK != 0),
        "expected SYN-ACK"
    );
    assert!(
        segs.iter().any(|s| s.flags & TCP_RST != 0),
        "expected RST when host connect fails"
    );
    let stats = net.stats();
    assert_eq!(stats.tcp_connections, 0);
    assert!(stats.dropped >= 1);
}

#[test]
fn tcp_to_unforwarded_port_is_dropped() {
    let mut net = UserNet::new(UserNetConfig::default());
    let guest = GuestTcp::new(12345);
    let frames = net.process_guest_frame(&guest.frame(TCP_SYN, &[]), 0);
    assert!(tcp_frames(&frames).is_empty());
    assert_eq!(net.stats().dropped, 1);
}

#[test]
fn tcp_frame_with_bad_checksum_is_dropped() {
    let (host_port, server) = free_local_port_with_echo_server(b"");
    let config = UserNetConfig {
        forwards: vec![PortForward {
            host_port,
            guest_port: 8080,
        }],
        ..UserNetConfig::default()
    };
    let mut net = UserNet::new(config);
    let guest = GuestTcp::new(8080);
    let mut frame = guest.frame(TCP_SYN, &[]);
    // Corrupt the TCP checksum (last two bytes of the 20-byte TCP header).
    let tcp_len = 20;
    let tcp_end = frame.len() - frame.len() + 14 + 20 + tcp_len;
    frame[14 + 20 + 16] ^= 0xff;
    let _ = tcp_end;
    let frames = net.process_guest_frame(&frame, 0);
    assert!(tcp_frames(&frames).is_empty());
    assert_eq!(net.stats().dropped, 1);
    // The host server thread is still waiting for an accept; make a clean
    // connect so it can finish.
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", host_port)).unwrap();
    let _ = stream.write_all(b"x");
    drop(stream);
    let _ = server.join();
}
