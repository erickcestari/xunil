//! One line that describes a frame, for logs.

use core::fmt;

use crate::EthernetFrame;
use crate::arp::{ArpPacket, Operation};
use crate::ethernet::{ETHERTYPE_ARP, ETHERTYPE_IPV4};
use crate::icmp::{ECHO_REPLY, ECHO_REQUEST};
use crate::ipv4::{Ipv4Packet, PROTOCOL_ICMP, PROTOCOL_TCP};
use crate::tcp::TcpSegment;

const ETHERTYPE_IPV6: u16 = 0x86dd;

/// How much of the data to show.
const MAX_SHOWN: usize = 32;

impl fmt::Display for EthernetFrame<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ethertype {
            ETHERTYPE_ARP => match ArpPacket::parse(self.payload) {
                Some(packet) => write_arp(f, &packet),
                None => write!(f, "ARP   invalid"),
            },
            ETHERTYPE_IPV4 => match Ipv4Packet::parse(self.payload) {
                Some(packet) => write_ipv4(f, &packet),
                None => write!(f, "IPv4  invalid, or a fragment"),
            },
            other => {
                match other {
                    ETHERTYPE_IPV6 => write!(f, "IPv6 ")?,
                    _ => write!(f, "type {other:#06x}")?,
                }
                let (source, destination) = (Mac(self.source), Mac(self.destination));
                let len = self.payload.len();
                write!(f, " {source} > {destination}  {len} bytes, not supported")
            }
        }
    }
}

fn write_arp(f: &mut fmt::Formatter<'_>, packet: &ArpPacket) -> fmt::Result {
    let (ip, mac) = (packet.sender_ip, Mac(packet.sender_mac));
    match packet.operation {
        Operation::Request => write!(f, "ARP   who has {}? tell {ip} at {mac}", packet.target_ip),
        Operation::Reply => write!(f, "ARP   {ip} is at {mac}"),
    }
}

fn write_ipv4(f: &mut fmt::Formatter<'_>, packet: &Ipv4Packet) -> fmt::Result {
    let (source, destination) = (packet.source, packet.destination);
    match packet.protocol {
        PROTOCOL_TCP => match TcpSegment::parse(packet.payload, source, destination) {
            Some(segment) => {
                let (from, to) = (segment.source_port, segment.destination_port);
                write!(f, "TCP   {source}:{from} > {destination}:{to} ")?;
                write_tcp(f, &segment)
            }
            None => write!(f, "TCP   {source} > {destination}  invalid"),
        },
        PROTOCOL_ICMP => {
            write!(f, "ICMP  {source} > {destination}  ")?;
            write_icmp(f, packet.payload)
        }
        other => {
            let len = packet.payload.len();
            write!(
                f,
                "IPv4  {source} > {destination}  protocol {other}, {len} bytes"
            )
        }
    }
}

fn write_icmp(f: &mut fmt::Formatter<'_>, message: &[u8]) -> fmt::Result {
    let [kind, code, _, _, id0, id1, seq0, seq1, data @ ..] = message else {
        return write!(f, "invalid");
    };
    let name = match (*kind, *code) {
        (ECHO_REQUEST, 0) => "ping",
        (ECHO_REPLY, 0) => "ping reply",
        _ => return write!(f, "type {kind}, code {code}"),
    };
    let id = u16::from_be_bytes([*id0, *id1]);
    let sequence = u16::from_be_bytes([*seq0, *seq1]);
    write!(f, "{name} id={id} seq={sequence} len={}", data.len())
}

fn write_tcp(f: &mut fmt::Formatter<'_>, segment: &TcpSegment) -> fmt::Result {
    for (set, name) in [
        (segment.syn, "SYN"),
        (segment.fin, "FIN"),
        (segment.rst, "RST"),
        (segment.psh, "PSH"),
        (segment.acknowledgment.is_some(), "ACK"),
    ] {
        if set {
            write!(f, " {name}")?;
        }
    }
    write!(f, "  seq={}", segment.sequence)?;
    if let Some(acknowledgment) = segment.acknowledgment {
        write!(f, " ack={acknowledgment}")?;
    }
    write!(f, " win={}", segment.window)?;

    let data = segment.payload;
    if !data.is_empty() {
        let shown = &data[..data.len().min(MAX_SHOWN)];
        write!(f, " len={} \"{}\"", data.len(), shown.escape_ascii())?;
        if shown.len() < data.len() {
            write!(f, "...")?;
        }
    }
    Ok(())
}

struct Mac([u8; 6]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

#[cfg(test)]
mod tests {
    use core::net::Ipv4Addr;
    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;
    use crate::ipv4;

    const SOURCE: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
    const DESTINATION: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);

    fn describe(ethertype: u16, payload: &[u8]) -> String {
        EthernetFrame {
            destination: [0x02, 0, 0, 0, 0, 0x02],
            source: [0x02, 0, 0, 0, 0, 0x01],
            ethertype,
            payload,
        }
        .to_string()
    }

    fn describe_ipv4(protocol: u8, payload: &[u8]) -> String {
        let mut packet: Vec<u8> =
            ipv4::header(SOURCE, DESTINATION, protocol, payload.len()).to_vec();
        packet.extend(payload);
        describe(ETHERTYPE_IPV4, &packet)
    }

    #[test]
    fn describes_a_segment_with_data() {
        let segment = TcpSegment {
            source_port: 40000,
            destination_port: 7777,
            sequence: 1001,
            acknowledgment: Some(5001),
            syn: false,
            fin: false,
            rst: false,
            psh: true,
            window: 502,
            payload: b"hello\n",
        };
        let mut bytes = [0; 26];
        segment.write(&mut bytes, SOURCE, DESTINATION);
        assert_eq!(
            describe_ipv4(PROTOCOL_TCP, &bytes),
            "TCP   10.0.0.1:40000 > 10.0.0.2:7777  PSH ACK  \
             seq=1001 ack=5001 win=502 len=6 \"hello\\n\""
        );
        bytes[25] ^= 1;
        assert_eq!(
            describe_ipv4(PROTOCOL_TCP, &bytes),
            "TCP   10.0.0.1 > 10.0.0.2  invalid"
        );
    }

    #[test]
    fn describes_a_ping() {
        assert_eq!(
            describe_ipv4(PROTOCOL_ICMP, &[8, 0, 0, 0, 0, 7, 0, 1, b'h', b'i']),
            "ICMP  10.0.0.1 > 10.0.0.2  ping id=7 seq=1 len=2"
        );
    }

    #[test]
    fn describes_what_it_cannot_read() {
        assert_eq!(describe(ETHERTYPE_ARP, &[]), "ARP   invalid");
        assert_eq!(
            describe(ETHERTYPE_IPV6, &[0; 40]),
            "IPv6  02:00:00:00:00:01 > 02:00:00:00:00:02  40 bytes, not supported"
        );
    }
}
