//! The TCP segment format (RFC 9293, section 3.1).

use core::net::Ipv4Addr;

use crate::checksum::tcp_checksum;

/// Length of the headers we send, which have no options.
const HEADER_LEN: usize = 20;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpSegment<'a> {
    pub source_port: u16,
    pub destination_port: u16,
    /// Number of the first byte of `payload`, or of the SYN if there is one.
    pub sequence: u32,
    /// The next byte the sender expects. `None` if the ACK flag is not set.
    pub acknowledgment: Option<u32>,
    /// Opens the connection.
    pub syn: bool,
    /// The sender has no more data.
    pub fin: bool,
    /// Aborts the connection.
    pub rst: bool,
    /// Asks the receiver to give the data to the program without waiting.
    pub psh: bool,
    /// How many more bytes the sender can receive.
    pub window: u16,
    pub payload: &'a [u8],
}

impl<'a> TcpSegment<'a> {
    /// Returns `None` if the segment is malformed or corrupted. The addresses
    /// are the ones in the IPv4 header, because the checksum covers them.
    /// Options are skipped.
    pub fn parse(bytes: &'a [u8], source: Ipv4Addr, destination: Ipv4Addr) -> Option<Self> {
        let fixed = bytes.first_chunk::<HEADER_LEN>()?;
        // Counted in 4-byte words, because options can make the header longer.
        let header_len = usize::from(fixed[12] >> 4) * 4;
        if header_len < HEADER_LEN || tcp_checksum(source, destination, bytes) != 0 {
            return None;
        }
        let payload = bytes.get(header_len..)?;
        let flags = fixed[13];
        let acknowledgment = u32::from_be_bytes([fixed[8], fixed[9], fixed[10], fixed[11]]);
        Some(Self {
            source_port: u16::from_be_bytes([fixed[0], fixed[1]]),
            destination_port: u16::from_be_bytes([fixed[2], fixed[3]]),
            sequence: u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]),
            acknowledgment: (flags & ACK != 0).then_some(acknowledgment),
            syn: flags & SYN != 0,
            fin: flags & FIN != 0,
            rst: flags & RST != 0,
            psh: flags & PSH != 0,
            window: u16::from_be_bytes([fixed[14], fixed[15]]),
            payload,
        })
    }

    /// The sequence number right after this segment. SYN and FIN count as one
    /// byte each, so that they can be acknowledged too.
    pub fn sequence_end(&self) -> u32 {
        // A payload came from or goes into one IPv4 packet, so it fits in a u32.
        self.sequence
            .wrapping_add(self.payload.len() as u32)
            .wrapping_add(u32::from(self.syn))
            .wrapping_add(u32::from(self.fin))
    }

    /// The reset that refuses this segment, with the numbers its sender expects
    /// (RFC 9293, 3.10.7.1). `None` if this is a reset too: answering those
    /// could make two hosts reset each other forever.
    pub fn reset(&self) -> Option<TcpSegment<'static>> {
        if self.rst {
            return None;
        }
        let (sequence, acknowledgment) = match self.acknowledgment {
            Some(expected) => (expected, None),
            None => (0, Some(self.sequence_end())),
        };
        Some(TcpSegment {
            source_port: self.destination_port,
            destination_port: self.source_port,
            sequence,
            acknowledgment,
            syn: false,
            fin: false,
            rst: true,
            psh: false,
            window: 0,
            payload: &[],
        })
    }

    pub const fn wire_len(&self) -> usize {
        HEADER_LEN + self.payload.len()
    }

    /// Writes the segment. `bytes` must be [`Self::wire_len`] bytes long.
    pub fn write(&self, bytes: &mut [u8], source: Ipv4Addr, destination: Ipv4Addr) {
        let mut flags = 0;
        for (set, flag) in [
            (self.acknowledgment.is_some(), ACK),
            (self.syn, SYN),
            (self.fin, FIN),
            (self.rst, RST),
            (self.psh, PSH),
        ] {
            if set {
                flags |= flag;
            }
        }
        let (header, payload) = bytes.split_at_mut(HEADER_LEN);
        header.fill(0);
        header[0..2].copy_from_slice(&self.source_port.to_be_bytes());
        header[2..4].copy_from_slice(&self.destination_port.to_be_bytes());
        header[4..8].copy_from_slice(&self.sequence.to_be_bytes());
        header[8..12].copy_from_slice(&self.acknowledgment.unwrap_or(0).to_be_bytes());
        header[12] = ((HEADER_LEN / 4) as u8) << 4;
        header[13] = flags;
        header[14..16].copy_from_slice(&self.window.to_be_bytes());
        payload.copy_from_slice(self.payload);
        let sum = tcp_checksum(source, destination, bytes);
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
    const DESTINATION: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);

    const SEGMENT: TcpSegment = TcpSegment {
        source_port: 40000,
        destination_port: 7777,
        sequence: 0x0102_0304,
        acknowledgment: Some(0x0a0b_0c0d),
        syn: false,
        fin: false,
        rst: false,
        psh: true,
        window: 502,
        payload: b"ping\n",
    };

    const BYTES: [u8; 25] = [
        0x9c, 0x40, 0x1e, 0x61, // ports
        0x01, 0x02, 0x03, 0x04, // sequence
        0x0a, 0x0b, 0x0c, 0x0d, // acknowledgment
        0x50, 0x18, 0x01, 0xf6, // header length, flags, window
        0xdc, 0x3e, 0x00, 0x00, // checksum, urgent pointer
        b'p', b'i', b'n', b'g', b'\n',
    ];

    fn parse(bytes: &[u8]) -> Option<TcpSegment<'_>> {
        TcpSegment::parse(bytes, SOURCE, DESTINATION)
    }

    fn fix_checksum(bytes: &mut [u8]) {
        bytes[16..18].fill(0);
        let sum = tcp_checksum(SOURCE, DESTINATION, bytes);
        bytes[16..18].copy_from_slice(&sum.to_be_bytes());
    }

    #[test]
    fn parses_and_writes_the_wire_format() {
        assert_eq!(parse(&BYTES), Some(SEGMENT));

        // Not zeroed, to check that every byte gets written.
        let mut bytes = [0xff; 25];
        assert_eq!(SEGMENT.wire_len(), bytes.len());
        SEGMENT.write(&mut bytes, SOURCE, DESTINATION);
        assert_eq!(bytes, BYTES);
    }

    #[test]
    fn reads_each_flag_from_its_own_bit() {
        let none = TcpSegment {
            acknowledgment: None,
            psh: false,
            ..SEGMENT
        };
        for (flags, expected) in [
            (0x01, TcpSegment { fin: true, ..none }),
            (0x02, TcpSegment { syn: true, ..none }),
            (0x04, TcpSegment { rst: true, ..none }),
        ] {
            let mut bytes = BYTES;
            bytes[13] = flags;
            fix_checksum(&mut bytes);
            assert_eq!(parse(&bytes), Some(expected));
        }
    }

    #[test]
    fn skips_options() {
        let mut bytes = [0; 25];
        bytes[..20].copy_from_slice(&BYTES[..20]);
        bytes[12] = 0x60;
        bytes[20..24].copy_from_slice(&[2, 4, 0x05, 0xb4]); // maximum segment size
        bytes[24] = b'x';
        fix_checksum(&mut bytes);
        assert_eq!(parse(&bytes).unwrap().payload, b"x");
    }

    #[test]
    fn rejects_bad_header_lengths() {
        assert_eq!(parse(&BYTES[..19]), None);
        for header_len in [0x40, 0x70] {
            let mut bytes = BYTES;
            bytes[12] = header_len;
            fix_checksum(&mut bytes);
            assert_eq!(parse(&bytes), None);
        }
    }

    #[test]
    fn rejects_corruption_and_the_wrong_address() {
        let mut corrupted = BYTES;
        corrupted[24] ^= 1;
        assert_eq!(parse(&corrupted), None);

        let other = Ipv4Addr::new(10, 0, 0, 3);
        assert_eq!(TcpSegment::parse(&BYTES, SOURCE, other), None);
    }

    #[test]
    fn sequence_numbers_count_syn_and_fin_and_wrap() {
        assert_eq!(SEGMENT.sequence_end(), 0x0102_0309);
        let last = TcpSegment {
            sequence: u32::MAX,
            syn: true,
            fin: true,
            payload: b"",
            ..SEGMENT
        };
        assert_eq!(last.sequence_end(), 1);
    }
}
