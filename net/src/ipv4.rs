//! IPv4 (RFC 791), without fragmentation.

use core::net::Ipv4Addr;

use crate::checksum::checksum;

/// Length of the headers we send, which have no options.
pub const HEADER_LEN: usize = 20;
pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_TCP: u8 = 6;

const TIME_TO_LIVE: u8 = 64;
const DONT_FRAGMENT: u16 = 0x4000;
/// The "more fragments" flag and the fragment offset. Both are 0 in a packet
/// that is not a fragment.
const FRAGMENT_BITS: u16 = 0x3fff;

/// Our address, and how to reach the others.
#[derive(Clone, Copy, Debug)]
pub struct Ipv4Config {
    pub ip: Ipv4Addr,
    /// How many leading bits the addresses on our network share: 24 for a /24.
    pub prefix_len: u8,
    /// The router that carries packets to other networks.
    pub gateway: Ipv4Addr,
}

impl Ipv4Config {
    /// Whether `ip` is on our network, so that we can reach it directly.
    pub fn is_local(&self, ip: Ipv4Addr) -> bool {
        let host_bits = 32 - u32::from(self.prefix_len);
        let mask = u32::MAX.checked_shl(host_bits).unwrap_or(0);
        self.ip.to_bits() & mask == ip.to_bits() & mask
    }

    /// The host to hand a packet for `destination` to.
    pub fn next_hop(&self, destination: Ipv4Addr) -> Ipv4Addr {
        if self.is_local(destination) {
            destination
        } else {
            self.gateway
        }
    }
}

/// A received packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ipv4Packet<'a> {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub protocol: u8,
    pub payload: &'a [u8],
}

impl<'a> Ipv4Packet<'a> {
    /// Returns `None` if the packet is malformed, corrupted or a fragment.
    /// Options are skipped.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let fixed = bytes.first_chunk::<HEADER_LEN>()?;
        let version = fixed[0] >> 4;
        // Counted in 4-byte words, because options can make the header longer.
        let header_len = usize::from(fixed[0] & 0x0f) * 4;
        let total_len = usize::from(u16::from_be_bytes([fixed[2], fixed[3]]));
        let fragment = u16::from_be_bytes([fixed[6], fixed[7]]) & FRAGMENT_BITS;
        if version != 4 || header_len < HEADER_LEN || fragment != 0 {
            return None;
        }
        // Cutting at the total length drops the Ethernet padding.
        let (header, payload) = bytes.get(..total_len)?.split_at_checked(header_len)?;
        if checksum(header) != 0 {
            return None;
        }
        Some(Self {
            source: Ipv4Addr::new(fixed[12], fixed[13], fixed[14], fixed[15]),
            destination: Ipv4Addr::new(fixed[16], fixed[17], fixed[18], fixed[19]),
            protocol: fixed[9],
            payload,
        })
    }
}

/// The header that goes before a payload being sent.
pub fn header(
    source: Ipv4Addr,
    destination: Ipv4Addr,
    protocol: u8,
    payload_len: usize,
) -> [u8; HEADER_LEN] {
    let total_len = u16::try_from(HEADER_LEN + payload_len)
        .expect("IPv4 payload is too long for the 16-bit length field");
    let mut bytes = [0; HEADER_LEN];
    bytes[0] = 4 << 4 | (HEADER_LEN / 4) as u8;
    bytes[2..4].copy_from_slice(&total_len.to_be_bytes());
    bytes[6..8].copy_from_slice(&DONT_FRAGMENT.to_be_bytes());
    bytes[8] = TIME_TO_LIVE;
    bytes[9] = protocol;
    bytes[12..16].copy_from_slice(&source.octets());
    bytes[16..20].copy_from_slice(&destination.octets());
    let sum = checksum(&bytes);
    bytes[10..12].copy_from_slice(&sum.to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: Ipv4Addr = Ipv4Addr::new(192, 168, 0, 1);
    const DESTINATION: Ipv4Addr = Ipv4Addr::new(192, 168, 0, 199);

    /// UDP, with 95 bytes of payload.
    const HEADER: [u8; HEADER_LEN] = [
        0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0xb8, 0x61, //
        0xc0, 0xa8, 0x00, 0x01, 0xc0, 0xa8, 0x00, 0xc7,
    ];

    /// `HEADER` and its payload, then 5 bytes of padding.
    fn packet() -> [u8; 120] {
        let mut bytes = [0xaa; 120];
        bytes[..HEADER_LEN].copy_from_slice(&HEADER);
        bytes
    }

    /// Changes one header byte and corrects the checksum, so that `parse` can
    /// only reject the packet for the change itself.
    fn packet_with(index: usize, value: u8) -> [u8; 120] {
        let mut bytes = packet();
        bytes[index] = value;
        bytes[10..12].fill(0);
        let sum = checksum(&bytes[..HEADER_LEN]);
        bytes[10..12].copy_from_slice(&sum.to_be_bytes());
        bytes
    }

    #[test]
    fn other_networks_are_reached_through_the_gateway() {
        let gateway = Ipv4Addr::new(10, 0, 0, 1);
        let near = Ipv4Addr::new(10, 0, 0, 200);
        let far = Ipv4Addr::new(10, 0, 1, 200);
        let next_hops = |prefix_len| {
            let config = Ipv4Config {
                ip: Ipv4Addr::new(10, 0, 0, 2),
                prefix_len,
                gateway,
            };
            [config.next_hop(near), config.next_hop(far)]
        };
        assert_eq!(next_hops(24), [near, gateway]);
        assert_eq!(next_hops(0), [near, far]);
        assert_eq!(next_hops(32), [gateway, gateway]);
    }

    #[test]
    fn writes_the_wire_format() {
        assert_eq!(header(SOURCE, DESTINATION, 17, 95), HEADER);
    }

    #[test]
    fn parses_and_drops_the_padding() {
        let bytes = packet();
        let packet = Ipv4Packet::parse(&bytes).unwrap();
        assert_eq!(packet.source, SOURCE);
        assert_eq!(packet.destination, DESTINATION);
        assert_eq!(packet.protocol, 17);
        assert_eq!(packet.payload, [0xaa; 95]);
    }

    #[test]
    fn skips_options() {
        let mut bytes = [0; 25];
        bytes[..HEADER_LEN].copy_from_slice(&HEADER);
        bytes[0] = 0x46;
        bytes[3] = 25;
        bytes[20..24].fill(0x01); // four "no operation" options
        bytes[24] = 0xaa;
        bytes[10..12].fill(0);
        let sum = checksum(&bytes[..24]);
        bytes[10..12].copy_from_slice(&sum.to_be_bytes());
        assert_eq!(Ipv4Packet::parse(&bytes).unwrap().payload, [0xaa]);
    }

    #[test]
    fn rejects_bad_lengths() {
        assert_eq!(Ipv4Packet::parse(&HEADER[..19]), None);
        assert_eq!(Ipv4Packet::parse(&HEADER), None, "payload is missing");
        assert_eq!(Ipv4Packet::parse(&packet_with(0, 0x44)), None);
        assert_eq!(Ipv4Packet::parse(&packet_with(3, 19)), None);
    }

    #[test]
    fn rejects_other_versions_and_fragments() {
        assert_eq!(Ipv4Packet::parse(&packet_with(0, 0x65)), None);
        assert_eq!(Ipv4Packet::parse(&packet_with(6, 0x20)), None);
        assert_eq!(Ipv4Packet::parse(&packet_with(7, 0x01)), None);
    }

    #[test]
    fn rejects_a_corrupted_header() {
        let mut bytes = packet();
        bytes[15] ^= 1;
        assert_eq!(Ipv4Packet::parse(&bytes), None);
    }
}
