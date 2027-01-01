//! Hand-rolled Ethernet / IPv4 / ARP / UDP frame helpers.
//!
//! Only the pieces the user-mode network needs are implemented; everything
//! is plain byte slicing with explicit bounds checks so malformed guest frames
//! can never panic.

use std::net::Ipv4Addr;

pub const ETH_HEADER_LEN: usize = 14;
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;

pub const IPPROTO_ICMP: u8 = 1;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;

pub const BROADCAST_MAC: [u8; 6] = [0xff; 6];

/// Parsed view of a guest IPv4 frame (Ethernet header stripped).
pub struct Ipv4View<'a> {
    pub src_mac: [u8; 6],
    pub src_ip: Ipv4Addr,
    pub dst_ip: Ipv4Addr,
    pub proto: u8,
    /// True when the frame has the MF flag set or a non-zero fragment offset.
    pub fragment: bool,
    /// IPv4 payload, bounded by the IPv4 total length.
    pub payload: &'a [u8],
}

/// Ethernet type of `frame`, or `None` when the frame is too short.
pub fn ethertype(frame: &[u8]) -> Option<u16> {
    if frame.len() < ETH_HEADER_LEN {
        return None;
    }
    Some(u16::from_be_bytes([frame[12], frame[13]]))
}

/// Parse an Ethernet + IPv4 frame. Returns `None` for anything malformed,
/// non-IPv4, or with inconsistent lengths.
pub fn parse_ipv4(frame: &[u8]) -> Option<Ipv4View<'_>> {
    if frame.len() < ETH_HEADER_LEN + 20 || ethertype(frame) != Some(ETHERTYPE_IPV4) {
        return None;
    }
    let src_mac: [u8; 6] = frame[6..12].try_into().ok()?;
    let ip = &frame[ETH_HEADER_LEN..];
    if ip[0] >> 4 != 4 {
        return None;
    }
    let ihl = usize::from(ip[0] & 0x0f) * 4;
    if ihl < 20 || ip.len() < ihl {
        return None;
    }
    let total_len = usize::from(u16::from_be_bytes([ip[2], ip[3]]));
    if total_len < ihl || total_len > ip.len() {
        return None;
    }
    let fragment_field = u16::from_be_bytes([ip[6], ip[7]]);
    let fragment = (fragment_field & 0x2000) != 0 || (fragment_field & 0x1fff) != 0;
    Some(Ipv4View {
        src_mac,
        src_ip: Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]),
        dst_ip: Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]),
        proto: ip[9],
        fragment,
        payload: &ip[ihl..total_len],
    })
}

/// One's-complement checksum (RFC 1071) over `data`. The returned value is in
/// host byte order ready for `to_be_bytes()`.
pub fn checksum16(data: &[u8]) -> u16 {
    checksum16_parts(&[data])
}

/// One's-complement checksum over the concatenation of several slices (used
/// for the TCP/UDP pseudo header).
pub fn checksum16_parts(parts: &[&[u8]]) -> u16 {
    let mut sum: u32 = 0;
    let mut odd: Option<u8> = None;
    for part in parts {
        let mut chunks = part.chunks_exact(2);
        for c in &mut chunks {
            if let Some(hi) = odd.take() {
                sum += u32::from(u16::from_be_bytes([hi, c[0]]));
                odd = Some(c[1]);
            } else {
                sum += u32::from(u16::from_be_bytes([c[0], c[1]]));
            }
        }
        for &b in chunks.remainder() {
            match odd {
                Some(hi) => {
                    sum += u32::from(u16::from_be_bytes([hi, b]));
                    odd = None;
                }
                None => odd = Some(b),
            }
        }
    }
    if let Some(hi) = odd {
        sum += u32::from(u16::from_be_bytes([hi, 0]));
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// Build an Ethernet frame with the given header fields and payload.
pub fn build_ethernet(dst: [u8; 6], src: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(ETH_HEADER_LEN + payload.len());
    frame.extend_from_slice(&dst);
    frame.extend_from_slice(&src);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// Build an ARP payload (28 bytes) for the given operation.
pub fn build_arp_payload(
    operation: u16,
    sender_mac: [u8; 6],
    sender_ip: Ipv4Addr,
    target_mac: [u8; 6],
    target_ip: Ipv4Addr,
) -> Vec<u8> {
    let mut arp = Vec::with_capacity(28);
    arp.extend_from_slice(&1u16.to_be_bytes()); // hardware type Ethernet
    arp.extend_from_slice(&ETHERTYPE_IPV4.to_be_bytes()); // protocol type IPv4
    arp.push(6); // hardware address length
    arp.push(4); // protocol address length
    arp.extend_from_slice(&operation.to_be_bytes());
    arp.extend_from_slice(&sender_mac);
    arp.extend_from_slice(&sender_ip.octets());
    arp.extend_from_slice(&target_mac);
    arp.extend_from_slice(&target_ip.octets());
    arp
}

/// Build an IPv4 packet (header + payload).
pub fn build_ipv4(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, proto: u8, payload: &[u8]) -> Vec<u8> {
    let total_len = 20 + payload.len();
    let mut ip = Vec::with_capacity(total_len);
    ip.push(0x45); // version 4, IHL 5
    ip.push(0); // DSCP/ECN
    ip.extend_from_slice(&(total_len as u16).to_be_bytes());
    ip.extend_from_slice(&[0, 0]); // identification (0: no fragmentation needed)
    ip.extend_from_slice(&[0x40, 0x00]); // flags: DF
    ip.push(64); // TTL
    ip.push(proto);
    ip.extend_from_slice(&[0, 0]); // checksum placeholder
    ip.extend_from_slice(&src_ip.octets());
    ip.extend_from_slice(&dst_ip.octets());
    let csum = checksum16(&ip);
    ip[10..12].copy_from_slice(&csum.to_be_bytes());
    ip.extend_from_slice(payload);
    ip
}

/// Build a full Ethernet + IPv4 frame around `payload`.
pub fn build_ipv4_frame(
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    proto: u8,
    payload: &[u8],
) -> Vec<u8> {
    build_ethernet(
        dst_mac,
        src_mac,
        ETHERTYPE_IPV4,
        &build_ipv4(src_ip, dst_ip, proto, payload),
    )
}

/// Build an IPv4/UDP frame with a correct UDP checksum.
#[allow(clippy::too_many_arguments)]
pub fn build_udp_frame(
    dst_mac: [u8; 6],
    src_mac: [u8; 6],
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = 8 + payload.len();
    let mut udp = Vec::with_capacity(udp_len);
    udp.extend_from_slice(&src_port.to_be_bytes());
    udp.extend_from_slice(&dst_port.to_be_bytes());
    udp.extend_from_slice(&(udp_len as u16).to_be_bytes());
    udp.extend_from_slice(&[0, 0]); // checksum placeholder
    udp.extend_from_slice(payload);
    let pseudo = pseudo_header(src_ip, dst_ip, IPPROTO_UDP, udp_len as u16);
    let csum = checksum16_parts(&[&pseudo, &udp]);
    // RFC 768: a computed checksum of zero is transmitted as all ones.
    let csum = if csum == 0 { 0xffff } else { csum };
    udp[6..8].copy_from_slice(&csum.to_be_bytes());
    build_ipv4_frame(dst_mac, src_mac, src_ip, dst_ip, IPPROTO_UDP, &udp)
}

/// Parsed UDP datagram.
pub fn parse_udp(payload: &[u8]) -> Option<(u16, u16, &[u8])> {
    if payload.len() < 8 {
        return None;
    }
    let src_port = u16::from_be_bytes([payload[0], payload[1]]);
    let dst_port = u16::from_be_bytes([payload[2], payload[3]]);
    let len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
    if len < 8 || len > payload.len() {
        return None;
    }
    Some((src_port, dst_port, &payload[8..len]))
}

/// IPv4 pseudo header used by UDP/TCP checksums.
pub fn pseudo_header(src_ip: Ipv4Addr, dst_ip: Ipv4Addr, proto: u8, len: u16) -> [u8; 12] {
    let mut h = [0u8; 12];
    h[0..4].copy_from_slice(&src_ip.octets());
    h[4..8].copy_from_slice(&dst_ip.octets());
    h[8] = 0;
    h[9] = proto;
    h[10..12].copy_from_slice(&len.to_be_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Odd-length slice followed by another slice must carry the leftover byte
    /// into the next 16-bit word (regression: the carry was once added as a
    /// standalone low byte, corrupting UDP/TCP checksums on odd pseudo-header
    /// boundaries).
    #[test]
    fn checksum16_parts_carries_odd_bytes_across_slices() {
        let all = [0x12u8, 0x34, 0x56, 0x78, 0x9a];
        let split = |at: usize| checksum16_parts(&[&all[..at], &all[at..]]);
        let expected = checksum16(&all);
        for at in 0..=all.len() {
            assert_eq!(split(at), expected, "split at {at}");
        }
    }

    #[test]
    fn checksum16_parts_matches_known_values() {
        // IPv4 header of a minimal ICMP packet, checksum in place.
        let header = [
            0x45, 0x00, 0x00, 0x54, 0x00, 0x00, 0x40, 0x00, 0x40, 0x01, 0xb7, 0x55, 0xc0, 0xa8,
            0x01, 0x01, 0xc0, 0xa8, 0x01, 0x02,
        ];
        assert_eq!(checksum16(&header), 0);
        // Pseudo header + UDP with odd payload length.
        let pseudo = pseudo_header(
            Ipv4Addr::new(10, 0, 2, 15),
            Ipv4Addr::new(10, 0, 2, 2),
            IPPROTO_UDP,
            12,
        );
        let udp = [0u8, 53, 0, 68, 0, 12, 0x12, 0x34, 0x61, 0x62, 0x63, 0x64];
        assert_eq!(
            checksum16_parts(&[&pseudo, &udp]),
            checksum16(&[&pseudo[..], &udp[..]].concat())
        );
    }
}
