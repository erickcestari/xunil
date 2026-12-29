//! ARP for IPv4 over Ethernet (RFC 826).

use core::net::Ipv4Addr;

pub const PACKET_LEN: usize = 28;

/// Hardware type Ethernet, protocol type IPv4, then their address lengths.
const ETHERNET_IPV4: [u8; 6] = [0x00, 0x01, 0x08, 0x00, 6, 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Request,
    Reply,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArpPacket {
    pub operation: Operation,
    pub sender_mac: [u8; 6],
    pub sender_ip: Ipv4Addr,
    /// Meaningless in a request: it is the address being asked for.
    pub target_mac: [u8; 6],
    pub target_ip: Ipv4Addr,
}

impl ArpPacket {
    /// Returns `None` if `bytes` is too short, is not about IPv4 over Ethernet,
    /// or has an unknown operation. Bytes after the packet are padding.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let (packet, _padding) = bytes.split_first_chunk::<PACKET_LEN>()?;
        let (kind, rest) = packet.split_first_chunk::<6>()?;
        if *kind != ETHERNET_IPV4 {
            return None;
        }
        let (operation, rest) = rest.split_first_chunk::<2>()?;
        let (sender_mac, rest) = rest.split_first_chunk::<6>()?;
        let (sender_ip, rest) = rest.split_first_chunk::<4>()?;
        let (target_mac, rest) = rest.split_first_chunk::<6>()?;
        let (target_ip, _) = rest.split_first_chunk::<4>()?;
        Some(Self {
            operation: match u16::from_be_bytes(*operation) {
                1 => Operation::Request,
                2 => Operation::Reply,
                _ => return None,
            },
            sender_mac: *sender_mac,
            sender_ip: Ipv4Addr::from(*sender_ip),
            target_mac: *target_mac,
            target_ip: Ipv4Addr::from(*target_ip),
        })
    }

    pub fn to_bytes(self) -> [u8; PACKET_LEN] {
        let operation: u16 = match self.operation {
            Operation::Request => 1,
            Operation::Reply => 2,
        };
        let mut bytes = [0; PACKET_LEN];
        bytes[0..6].copy_from_slice(&ETHERNET_IPV4);
        bytes[6..8].copy_from_slice(&operation.to_be_bytes());
        bytes[8..14].copy_from_slice(&self.sender_mac);
        bytes[14..18].copy_from_slice(&self.sender_ip.octets());
        bytes[18..24].copy_from_slice(&self.target_mac);
        bytes[24..28].copy_from_slice(&self.target_ip.octets());
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY_BYTES: [u8; PACKET_LEN] = [
        0x00, 0x01, 0x08, 0x00, 0x06, 0x04, // Ethernet and IPv4
        0x00, 0x02, // reply
        0x02, 0x00, 0x00, 0x00, 0x00, 0x02, 0x0a, 0x00, 0x00, 0x02, // sender
        0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x0a, 0x00, 0x00, 0x01, // target
    ];

    const REPLY: ArpPacket = ArpPacket {
        operation: Operation::Reply,
        sender_mac: [0x02, 0, 0, 0, 0, 0x02],
        sender_ip: Ipv4Addr::new(10, 0, 0, 2),
        target_mac: [0x02, 0, 0, 0, 0, 0x01],
        target_ip: Ipv4Addr::new(10, 0, 0, 1),
    };

    #[test]
    fn parses_and_writes_the_wire_format() {
        assert_eq!(ArpPacket::parse(&REPLY_BYTES), Some(REPLY));
        assert_eq!(REPLY.to_bytes(), REPLY_BYTES);
    }

    #[test]
    fn ignores_padding() {
        let mut padded = [0; 46];
        padded[..PACKET_LEN].copy_from_slice(&REPLY_BYTES);
        assert_eq!(ArpPacket::parse(&padded), Some(REPLY));
    }

    #[test]
    fn rejects_what_it_cannot_read() {
        assert_eq!(ArpPacket::parse(&REPLY_BYTES[..PACKET_LEN - 1]), None);

        let mut not_ipv4 = REPLY_BYTES;
        not_ipv4[2] = 0x86;
        assert_eq!(ArpPacket::parse(&not_ipv4), None);

        let mut unknown_operation = REPLY_BYTES;
        unknown_operation[7] = 3;
        assert_eq!(ArpPacket::parse(&unknown_operation), None);
    }
}
