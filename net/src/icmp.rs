//! ICMP echo, which is what `ping` uses (RFC 792).

use crate::checksum::checksum;

const HEADER_LEN: usize = 8;
pub const ECHO_REPLY: u8 = 0;
pub const ECHO_REQUEST: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EchoRequest<'a> {
    /// Tells one running `ping` from another.
    pub identifier: u16,
    pub sequence: u16,
    pub data: &'a [u8],
}

impl<'a> EchoRequest<'a> {
    /// Returns `None` if `bytes` is corrupted or is another ICMP message.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let (header, data) = bytes.split_first_chunk::<HEADER_LEN>()?;
        let [kind, code, _, _, id0, id1, seq0, seq1] = *header;
        if kind != ECHO_REQUEST || code != 0 || checksum(bytes) != 0 {
            return None;
        }
        Some(Self {
            identifier: u16::from_be_bytes([id0, id1]),
            sequence: u16::from_be_bytes([seq0, seq1]),
            data,
        })
    }

    pub const fn reply_len(&self) -> usize {
        HEADER_LEN + self.data.len()
    }

    /// Writes the reply, which sends everything back unchanged. `reply` must be
    /// [`Self::reply_len`] bytes long.
    pub fn write_reply(&self, reply: &mut [u8]) {
        let (header, data) = reply.split_at_mut(HEADER_LEN);
        header[0] = ECHO_REPLY;
        header[1] = 0;
        header[2..4].fill(0);
        header[4..6].copy_from_slice(&self.identifier.to_be_bytes());
        header[6..8].copy_from_slice(&self.sequence.to_be_bytes());
        data.copy_from_slice(self.data);
        let sum = checksum(reply);
        reply[2..4].copy_from_slice(&sum.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST: [u8; 10] = [8, 0, 0x7d, 0x61, 0x12, 0x34, 0x00, 0x01, b'h', b'i'];
    const REPLY: [u8; 10] = [0, 0, 0x85, 0x61, 0x12, 0x34, 0x00, 0x01, b'h', b'i'];

    #[test]
    fn replies_with_the_same_contents() {
        let request = EchoRequest::parse(&REQUEST).unwrap();
        assert_eq!(request.identifier, 0x1234);
        assert_eq!(request.sequence, 1);
        assert_eq!(request.data, b"hi");

        // Not zeroed, to check that every byte gets written.
        let mut reply = [0xff; 10];
        assert_eq!(request.reply_len(), reply.len());
        request.write_reply(&mut reply);
        assert_eq!(reply, REPLY);
    }

    #[test]
    fn rejects_what_is_not_an_intact_request() {
        assert_eq!(EchoRequest::parse(&REPLY), None);
        assert_eq!(EchoRequest::parse(&REQUEST[..7]), None);

        let mut corrupted = REQUEST;
        corrupted[9] ^= 1;
        assert_eq!(EchoRequest::parse(&corrupted), None);
    }
}
