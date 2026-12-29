pub const HEADER_LEN: usize = 14;
pub const BROADCAST: [u8; 6] = [0xff; 6];
pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;

/// A received Ethernet II frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EthernetFrame<'a> {
    pub destination: [u8; 6],
    pub source: [u8; 6],
    pub ethertype: u16,
    /// May end in padding: Ethernet pads short frames to a minimum size.
    pub payload: &'a [u8],
}

impl<'a> EthernetFrame<'a> {
    /// Returns `None` if `bytes` is too short to hold the header.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, payload) = bytes.split_first_chunk::<HEADER_LEN>()?;
        let [d0, d1, d2, d3, d4, d5, s0, s1, s2, s3, s4, s5, t0, t1] = *header;
        Some(Self {
            destination: [d0, d1, d2, d3, d4, d5],
            source: [s0, s1, s2, s3, s4, s5],
            ethertype: u16::from_be_bytes([t0, t1]),
            payload,
        })
    }
}

/// The header that goes before a payload being sent.
pub fn header(destination: [u8; 6], source: [u8; 6], ethertype: u16) -> [u8; HEADER_LEN] {
    let mut bytes = [0; HEADER_LEN];
    bytes[0..6].copy_from_slice(&destination);
    bytes[6..12].copy_from_slice(&source);
    bytes[12..14].copy_from_slice(&ethertype.to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ARP request: who has 10.0.0.2, tell 10.0.0.1.
    const ARP_REQUEST: [u8; 42] = [
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // destination
        0x02, 0x00, 0x00, 0x00, 0x00, 0x01, // source
        0x08, 0x06, // ethertype
        0x00, 0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x01, // ARP starts here
        0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x0a, 0x00, 0x00, 0x01, //
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x02,
    ];

    #[test]
    fn splits_a_frame_into_its_fields() {
        let frame = EthernetFrame::parse(&ARP_REQUEST).unwrap();
        assert_eq!(frame.destination, [0xff; 6]);
        assert_eq!(frame.source, [0x02, 0, 0, 0, 0, 0x01]);
        assert_eq!(frame.ethertype, 0x0806);
        assert_eq!(frame.payload, &ARP_REQUEST[14..]);
    }

    #[test]
    fn writes_the_header_it_parses() {
        let bytes = header([0xff; 6], [0x02, 0, 0, 0, 0, 0x01], 0x0806);
        assert_eq!(bytes, ARP_REQUEST[..HEADER_LEN]);
    }

    #[test]
    fn rejects_a_frame_shorter_than_the_header() {
        assert_eq!(EthernetFrame::parse(&[]), None);
        assert_eq!(EthernetFrame::parse(&ARP_REQUEST[..13]), None);
    }

    #[test]
    fn accepts_a_header_with_no_payload() {
        let frame = EthernetFrame::parse(&ARP_REQUEST[..14]).unwrap();
        assert!(frame.payload.is_empty());
    }
}
