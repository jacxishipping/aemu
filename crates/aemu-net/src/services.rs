//! Hand-rolled application services the smoltcp stack does not provide on its
//! own: a tiny DHCPv4 server and a DNS stub that answers NXDOMAIN.

use std::net::Ipv4Addr;

use crate::UserNetConfig;

/// DHCP magic cookie (99.130.83.99).
const DHCP_MAGIC_COOKIE: [u8; 4] = [0x63, 0x82, 0x53, 0x63];
/// Fixed DHCP header size before the magic cookie.
const DHCP_HEADER_LEN: usize = 236;
/// Lease time handed out to the guest (seconds).
pub const DHCP_LEASE_SECS: u32 = 3600;

const DHCP_OP_REQUEST: u8 = 1;
const DHCP_OP_REPLY: u8 = 2;
const DHCP_MSG_OFFER: u8 = 2;
const DHCP_MSG_ACK: u8 = 5;
const DHCP_MSG_NAK: u8 = 6;

/// A DHCP reply ready to be wrapped in UDP/Ethernet.
pub struct DhcpReply {
    /// Ethernet destination MAC (broadcast when `broadcast` is set).
    pub client_mac: [u8; 6],
    /// Destination IPv4 for unicast replies.
    pub client_ip: Ipv4Addr,
    /// True when the reply must be broadcast.
    pub broadcast: bool,
    /// DHCP payload for UDP 67 -> 68.
    pub message: Vec<u8>,
}

/// Turn a DHCP Discover/Request into an Offer/Ack/Nak.
///
/// Returns `None` for malformed datagrams or message types we do not answer
/// (e.g. Release, Decline, Inform), which the caller counts as dropped.
pub fn dhcp_reply(config: &UserNetConfig, payload: &[u8]) -> Option<DhcpReply> {
    if payload.len() < DHCP_HEADER_LEN + 4 + 1 {
        return None;
    }
    if payload[0] != DHCP_OP_REQUEST || payload[1] != 1 || payload[2] != 6 {
        return None;
    }
    if payload[DHCP_HEADER_LEN..DHCP_HEADER_LEN + 4] != DHCP_MAGIC_COOKIE {
        return None;
    }
    let client_mac = parse_mac(&payload[28..34])?;
    let xid = &payload[4..8];
    let flags = [payload[10], payload[11]];
    let ciaddr = Ipv4Addr::new(payload[12], payload[13], payload[14], payload[15]);
    let giaddr = &payload[24..28];
    let chaddr = &payload[28..44];

    let options = &payload[DHCP_HEADER_LEN + 4..];
    let msg_type = option_value(options, 53)?.first().copied()?;
    let requested_ip = option_value(options, 50)
        .filter(|v| v.len() == 4)
        .map(|v| Ipv4Addr::new(v[0], v[1], v[2], v[3]));
    let server_id = option_value(options, 54)
        .filter(|v| v.len() == 4)
        .map(|v| Ipv4Addr::new(v[0], v[1], v[2], v[3]));

    let broadcast_flag = (u16::from_be_bytes(flags) & 0x8000) != 0;

    match msg_type {
        1 => {
            // Discover -> Offer.
            let options = dhcp_options(config, DHCP_MSG_OFFER)?;
            let message = build_reply(xid, flags, ciaddr, giaddr, chaddr, config, &options);
            Some(DhcpReply {
                client_mac,
                client_ip: config.guest_ip,
                broadcast: broadcast_flag,
                message,
            })
        }
        3 => {
            // Request -> Ack only when the client accepts our address and
            // names us as the server; otherwise Nak.
            let wants_us = server_id.is_none_or(|sid| sid == config.gateway_ip);
            let wants_ip = requested_ip.is_none_or(|ip| ip == config.guest_ip);
            let accepted = wants_us && wants_ip;
            let msg_type = if accepted { DHCP_MSG_ACK } else { DHCP_MSG_NAK };
            let options = dhcp_options(config, msg_type)?;
            let message = build_reply(xid, flags, ciaddr, giaddr, chaddr, config, &options);
            Some(DhcpReply {
                client_mac,
                client_ip: if accepted { config.guest_ip } else { ciaddr },
                broadcast: !accepted || broadcast_flag || ciaddr == Ipv4Addr::UNSPECIFIED,
                message,
            })
        }
        _ => None,
    }
}

fn parse_mac(bytes: &[u8]) -> Option<[u8; 6]> {
    bytes.get(..6)?.try_into().ok()
}

/// Find the first occurrence of option `code` (TLV walk until End/ Pad-skip).
fn option_value(options: &[u8], code: u8) -> Option<&[u8]> {
    let mut i = 0;
    while i < options.len() {
        let c = options[i];
        if c == 255 {
            break;
        }
        if c == 0 {
            i += 1;
            continue;
        }
        let len = usize::from(*options.get(i + 1)?);
        let value = options.get(i + 2..i + 2 + len)?;
        if c == code {
            return Some(value);
        }
        i += 2 + len;
    }
    None
}

fn dhcp_options(config: &UserNetConfig, msg_type: u8) -> Option<Vec<u8>> {
    let mut o = Vec::new();
    o.extend_from_slice(&[53, 1, msg_type]);
    o.extend_from_slice(&[54, 4]);
    o.extend_from_slice(&config.gateway_ip.octets());
    if msg_type == DHCP_MSG_NAK {
        o.push(255);
        return Some(o);
    }
    o.extend_from_slice(&[51, 4]);
    o.extend_from_slice(&DHCP_LEASE_SECS.to_be_bytes());
    o.extend_from_slice(&[1, 4]);
    o.extend_from_slice(&netmask(config.prefix_len).octets());
    o.extend_from_slice(&[3, 4]);
    o.extend_from_slice(&config.gateway_ip.octets());
    o.extend_from_slice(&[6, 4]);
    o.extend_from_slice(&config.dns_ip.octets());
    o.extend_from_slice(&[28, 4]);
    o.extend_from_slice(&broadcast_addr(config).octets());
    o.extend_from_slice(&[58, 4]);
    o.extend_from_slice(&(DHCP_LEASE_SECS / 2).to_be_bytes());
    o.extend_from_slice(&[59, 4]);
    o.extend_from_slice(&(DHCP_LEASE_SECS * 7 / 8).to_be_bytes());
    o.push(255);
    Some(o)
}

/// Subnet mask for `prefix_len`, clamped to 0..=32.
pub fn netmask(prefix_len: u8) -> Ipv4Addr {
    let bits = u32::from(prefix_len.min(32));
    let mask = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits)
    };
    Ipv4Addr::from(mask)
}

fn broadcast_addr(config: &UserNetConfig) -> Ipv4Addr {
    let mask = u32::from(netmask(config.prefix_len));
    Ipv4Addr::from(u32::from(config.guest_ip) | !mask)
}

fn build_reply(
    xid: &[u8],
    flags: [u8; 2],
    ciaddr: Ipv4Addr,
    giaddr: &[u8],
    chaddr: &[u8],
    config: &UserNetConfig,
    options: &[u8],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(DHCP_HEADER_LEN + 4 + options.len());
    msg.push(DHCP_OP_REPLY);
    msg.push(1); // htype Ethernet
    msg.push(6); // hlen
    msg.push(0); // hops
    msg.extend_from_slice(xid);
    msg.extend_from_slice(&[0, 0]); // secs
    msg.extend_from_slice(&flags); // broadcast bit preserved from request
    msg.extend_from_slice(&ciaddr.octets()); // ciaddr
    msg.extend_from_slice(&config.guest_ip.octets()); // yiaddr
    msg.extend_from_slice(&config.gateway_ip.octets()); // siaddr (next server)
    msg.extend_from_slice(giaddr); // giaddr
    msg.extend_from_slice(chaddr); // chaddr (16 bytes)
    msg.resize(DHCP_HEADER_LEN, 0); // sname + file left empty
    msg.extend_from_slice(&DHCP_MAGIC_COOKIE);
    msg.extend_from_slice(options);
    msg
}

/// Answer a DNS query with NXDOMAIN. Returns `None` when `payload` is not a
/// well-formed DNS query.
pub fn dns_nxdomain(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([payload[2], payload[3]]);
    if (flags & 0x8000) != 0 {
        return None; // a response, not a query
    }
    let qdcount = u16::from_be_bytes([payload[4], payload[5]]);
    if qdcount == 0 {
        return None;
    }
    // Locate the end of the question section (names + qtype + qclass each).
    let mut offset = 12;
    for _ in 0..qdcount {
        offset = skip_dns_name(payload, offset)?;
        offset = offset.checked_add(4)?;
        if offset > payload.len() {
            return None;
        }
    }

    let mut reply = Vec::with_capacity(offset.max(12));
    reply.extend_from_slice(&payload[0..2]); // transaction id
    let opcode = flags & 0x7800;
    let rd = flags & 0x0100; // recursion desired echoed
    // QR=1, AA=0, TC=0, RD echoed, RA=1, Z=0, RCODE=3 (NXDOMAIN).
    let reply_flags = 0x8000 | opcode | rd | 0x0080 | 0x0003;
    reply.extend_from_slice(&reply_flags.to_be_bytes());
    reply.extend_from_slice(&qdcount.to_be_bytes()); // question count echoed
    reply.extend_from_slice(&[0, 0]); // answer count
    reply.extend_from_slice(&[0, 0]); // authority count
    reply.extend_from_slice(&[0, 0]); // additional count
    reply.extend_from_slice(&payload[12..offset]);
    Some(reply)
}

/// Advance past a DNS name starting at `offset` (handles compression
/// pointers and label length bytes). Returns the offset just after the name.
fn skip_dns_name(msg: &[u8], offset: usize) -> Option<usize> {
    let mut i = offset;
    let mut steps = 0;
    loop {
        let len = *msg.get(i)?;
        steps += 1;
        if steps > 128 {
            return None; // runaway pointer chain
        }
        if len == 0 {
            return Some(i + 1);
        }
        if len & 0xc0 == 0xc0 {
            // Compression pointer: two bytes and the name is over.
            msg.get(i + 1)?;
            return Some(i + 2);
        }
        if len & 0xc0 != 0 {
            return None;
        }
        i += 1 + usize::from(len);
        if i > msg.len() {
            return None;
        }
    }
}
