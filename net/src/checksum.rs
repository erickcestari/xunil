use core::net::Ipv4Addr;

use crate::ipv4::PROTOCOL_TCP;

/// The checksum IPv4, ICMP and TCP use (RFC 1071): add the 16-bit words, fold
/// the carries back in, and invert.
///
/// Over data that already includes its own checksum, the result is 0 if the
/// data is intact.
pub fn checksum(bytes: &[u8]) -> u16 {
    finish(sum(bytes))
}

/// TCP's checksum also covers a "pseudo header" that is never sent, so that a
/// segment delivered to the wrong address is rejected.
pub fn tcp_checksum(source: Ipv4Addr, destination: Ipv4Addr, segment: &[u8]) -> u16 {
    let len = u16::try_from(segment.len()).expect("TCP segment is too long for an IPv4 packet");
    let [s0, s1, s2, s3] = source.octets();
    let [d0, d1, d2, d3] = destination.octets();
    let [l0, l1] = len.to_be_bytes();
    let pseudo_header = [s0, s1, s2, s3, d0, d1, d2, d3, 0, PROTOCOL_TCP, l0, l1];
    finish(sum(&pseudo_header) + sum(segment))
}

fn sum(bytes: &[u8]) -> u32 {
    let (words, last) = bytes.as_chunks::<2>();
    // Cannot overflow: a packet has at most 65535 bytes.
    let mut sum: u32 = words
        .iter()
        .map(|word| u32::from(u16::from_be_bytes(*word)))
        .sum();
    if let [byte] = last {
        // An odd byte counts as if a zero came after it.
        sum += u32::from(u16::from_be_bytes([*byte, 0]));
    }
    sum
}

fn finish(mut sum: u32) -> u16 {
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_rfc_1071_example() {
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(checksum(&bytes), !0xddf2);
    }

    #[test]
    fn pads_an_odd_length_with_a_zero() {
        assert_eq!(checksum(&[0x12, 0x34, 0x56]), !(0x1234 + 0x5600));
    }

    #[test]
    fn is_zero_over_data_that_includes_it() {
        let bytes = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7, 0x22, 0x0d];
        assert_eq!(checksum(&bytes), 0);
    }
}
