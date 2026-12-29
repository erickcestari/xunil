#[expect(deprecated)]
use core::hash::{Hash, Hasher, SipHasher};
use core::net::Ipv4Addr;
use core::time::Duration;

use crate::arp::{self, ArpPacket, Operation};
use crate::arp_table::{ArpTable, Lookup};
use crate::connection::{Connection, Outcome};
use crate::ethernet::{self, BROADCAST, ETHERTYPE_ARP, ETHERTYPE_IPV4, EthernetFrame};
use crate::icmp::EchoRequest;
use crate::ipv4::{self, Ipv4Config, Ipv4Packet, PROTOCOL_ICMP, PROTOCOL_TCP};
use crate::tcp::TcpSegment;
use crate::{Device, MAX_FRAME, TransmitError};

const MAX_CONNECTIONS: usize = 8;

/// Names a connection for as long as the stack lives. Never used again for
/// another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionId(u64);

/// What the application did with a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Usage {
    /// Not returned by [`Stack::accept`] yet.
    Waiting,
    Accepted,
    /// Nobody reads it anymore. It stays until TCP is done with it.
    Released,
}

#[derive(Debug)]
struct Entry {
    id: ConnectionId,
    usage: Usage,
    connection: Connection,
}

impl Entry {
    fn release(&mut self) {
        self.usage = Usage::Released;
        self.connection.close();
    }
}

/// One host on the network, with one address.
pub struct Stack {
    config: Ipv4Config,
    secret: [u64; 2],
    arp_table: ArpTable,
    listening_port: Option<u16>,
    connections: [Option<Entry>; MAX_CONNECTIONS],
    next_id: u64,
}

impl Stack {
    /// `secret` must be random. It keeps others from guessing our TCP sequence
    /// numbers and forging segments.
    pub const fn new(config: Ipv4Config, secret: [u64; 2]) -> Self {
        assert!(
            config.prefix_len <= 32,
            "an IPv4 prefix has at most 32 bits"
        );
        Self {
            config,
            secret,
            arp_table: ArpTable::new(),
            listening_port: None,
            connections: [const { None }; MAX_CONNECTIONS],
            next_id: 0,
        }
    }

    /// Accepts TCP connections on `port`, in place of any earlier port.
    pub const fn listen(&mut self, port: u16) {
        self.listening_port = Some(port);
    }

    /// Refuses new connections from now on, and releases the ones that
    /// [`Self::accept`] did not return yet.
    pub fn stop_listening(&mut self) {
        self.listening_port = None;
        for entry in self.connections.iter_mut().flatten() {
            if entry.usage == Usage::Waiting {
                entry.release();
            }
        }
    }

    /// The oldest connection that this has not returned before.
    pub fn accept(&mut self) -> Option<ConnectionId> {
        let entry = self
            .connections
            .iter_mut()
            .flatten()
            .filter(|entry| entry.usage == Usage::Waiting && entry.connection.is_established())
            .min_by_key(|entry| entry.id.0)?;
        entry.usage = Usage::Accepted;
        Some(entry.id)
    }

    /// Whether [`Self::accept`] has a connection to return.
    pub fn can_accept(&self) -> bool {
        self.connections
            .iter()
            .flatten()
            .any(|entry| entry.usage == Usage::Waiting && entry.connection.is_established())
    }

    /// `None` once the connection is over.
    pub fn connection(&mut self, id: ConnectionId) -> Option<&mut Connection> {
        self.connections
            .iter_mut()
            .flatten()
            .find(|entry| entry.id == id)
            .map(|entry| &mut entry.connection)
    }

    /// Closes a connection that the application is done with. What it queued is
    /// still sent, and what arrives is thrown away.
    pub fn release(&mut self, id: ConnectionId) {
        if let Some(entry) = self
            .connections
            .iter_mut()
            .flatten()
            .find(|entry| entry.id == id)
        {
            entry.release();
        }
    }

    /// Whether there is no connection at all, so that no timer is running.
    pub fn is_idle(&self) -> bool {
        self.connections.iter().all(Option::is_none)
    }

    /// The connections the application can use. An alternative to
    /// [`Self::accept`], for one that serves them all the same way.
    pub fn connections(&mut self) -> impl Iterator<Item = &mut Connection> {
        self.connections
            .iter_mut()
            .flatten()
            .map(|entry| &mut entry.connection)
            .filter(|connection| connection.is_established())
    }

    /// Sends what the connections have to send: data, acknowledgments, closes,
    /// and what was lost. Forgets the connections whose peer is gone.
    ///
    /// Call it every few milliseconds, because of the timers. Also call it after [`Self::handle`], once the application has seen
    /// the connections, so that one segment carries both the acknowledgment
    /// and the application's answer.
    ///
    /// If a MAC is unknown, this asks for it, and the connection waits for a
    /// later call.
    pub fn send_pending(
        &mut self,
        now: Duration,
        device: &mut impl Device,
    ) -> Result<(), TransmitError> {
        for slot in &mut self.connections {
            let Some(Entry {
                usage, connection, ..
            }) = slot
            else {
                continue;
            };
            if *usage == Usage::Released {
                connection.consume(connection.received().len());
            }
            if connection.check_timer(now) {
                *slot = None;
                continue;
            }
            if !connection.has_segment() {
                continue;
            }
            let peer_ip = connection.peer_ip();
            let next_hop = self.config.next_hop(peer_ip);
            let next_hop_mac = match self.arp_table.lookup(next_hop, now) {
                Lookup::Found(mac) => mac,
                Lookup::Ask => {
                    let request = ArpPacket {
                        operation: Operation::Request,
                        sender_mac: device.mac(),
                        sender_ip: self.config.ip,
                        target_mac: [0; 6],
                        target_ip: next_hop,
                    };
                    send_arp(BROADCAST, request, device)?;
                    continue;
                }
                Lookup::Wait => continue,
            };
            while let Some(segment) = connection.next_segment(now) {
                send_segment(self.config.ip, next_hop_mac, peer_ip, &segment, device)?;
            }
        }
        Ok(())
    }

    /// Handles one received frame, and sends the answer if it needs one. `now`
    /// is the time since any fixed moment.
    /// Fails only if that answer could not be sent.
    pub fn handle(
        &mut self,
        frame: &EthernetFrame,
        now: Duration,
        device: &mut impl Device,
    ) -> Result<(), TransmitError> {
        if frame.destination != device.mac() && frame.destination != BROADCAST {
            return Ok(());
        }
        match frame.ethertype {
            ETHERTYPE_ARP => self.handle_arp(frame.payload, now, device),
            ETHERTYPE_IPV4 => self.handle_ipv4(frame, now, device),
            _ => Ok(()),
        }
    }

    fn handle_arp(
        &mut self,
        payload: &[u8],
        now: Duration,
        device: &mut impl Device,
    ) -> Result<(), TransmitError> {
        let Some(packet) = ArpPacket::parse(payload) else {
            return Ok(());
        };
        self.learn_sender(&packet, now);
        if packet.operation != Operation::Request || packet.target_ip != self.config.ip {
            return Ok(());
        }
        let reply = ArpPacket {
            operation: Operation::Reply,
            sender_mac: device.mac(),
            sender_ip: self.config.ip,
            target_mac: packet.sender_mac,
            target_ip: packet.sender_ip,
        };
        send_arp(packet.sender_mac, reply, device)
    }

    /// Learns from the hosts that talk to us, and keeps up with the ones we
    /// know (RFC 826). ARP has no authentication: any host on the network can
    /// lie here.
    fn learn_sender(&mut self, packet: &ArpPacket, now: Duration) {
        let ip = packet.sender_ip;
        let is_group = packet.sender_mac[0] & 1 != 0;
        if is_group || ip == self.config.ip || !self.config.is_local(ip) {
            return;
        }
        if packet.target_ip == self.config.ip || self.arp_table.contains(ip) {
            self.arp_table.learn(ip, packet.sender_mac, now);
        }
    }

    fn handle_ipv4(
        &mut self,
        frame: &EthernetFrame,
        now: Duration,
        device: &mut impl Device,
    ) -> Result<(), TransmitError> {
        let Some(packet) = Ipv4Packet::parse(frame.payload) else {
            return Ok(());
        };
        if packet.destination != self.config.ip {
            return Ok(());
        }
        // An answer goes to one host, so the source has to be one.
        if packet.source.is_unspecified()
            || packet.source.is_multicast()
            || packet.source.is_broadcast()
        {
            return Ok(());
        }
        match packet.protocol {
            PROTOCOL_ICMP => {
                let Some(request) = EchoRequest::parse(packet.payload) else {
                    return Ok(());
                };
                send_ipv4(
                    self.config.ip,
                    frame.source,
                    packet.source,
                    PROTOCOL_ICMP,
                    request.reply_len(),
                    |payload| request.write_reply(payload),
                    device,
                )
            }
            PROTOCOL_TCP => self.handle_tcp(frame.source, &packet, now, device),
            _ => Ok(()),
        }
    }

    fn handle_tcp(
        &mut self,
        source_mac: [u8; 6],
        packet: &Ipv4Packet,
        now: Duration,
        device: &mut impl Device,
    ) -> Result<(), TransmitError> {
        let Some(segment) = TcpSegment::parse(packet.payload, packet.source, packet.destination)
        else {
            return Ok(());
        };
        match self.answer_segment(packet.source, &segment, now) {
            Some(answer) => {
                send_segment(self.config.ip, source_mac, packet.source, &answer, device)
            }
            None => Ok(()),
        }
    }

    fn answer_segment(
        &mut self,
        peer_ip: Ipv4Addr,
        segment: &TcpSegment,
        now: Duration,
    ) -> Option<TcpSegment<'static>> {
        for slot in &mut self.connections {
            if let Some(Entry { connection, .. }) = slot
                && connection.matches(peer_ip, segment)
            {
                return match connection.handle(segment, now) {
                    Outcome::Keep(answer) => answer,
                    Outcome::Close => {
                        *slot = None;
                        None
                    }
                };
            }
        }

        let opens = segment.syn && !segment.fin && !segment.rst && segment.acknowledgment.is_none();
        if !opens || self.listening_port != Some(segment.destination_port) {
            return segment.reset();
        }
        let initial_sequence = self.initial_sequence(peer_ip, segment, now);
        // A free slot, or else one that only waits in TIME-WAIT. With neither,
        // stay quiet: the peer tries again by itself.
        let slot = self
            .connections
            .iter_mut()
            .filter(|slot| {
                slot.as_ref()
                    .is_none_or(|entry| entry.connection.is_in_time_wait())
            })
            .min_by_key(|slot| slot.is_some())?;
        let (connection, syn_ack) = Connection::accept(peer_ip, segment, initial_sequence, now);
        *slot = Some(Entry {
            id: ConnectionId(self.next_id),
            usage: Usage::Waiting,
            connection,
        });
        self.next_id += 1;
        Some(syn_ack)
    }

    /// Different for each peer and impossible to guess without the secret. It
    /// grows with time, so that a reused port does not repeat old numbers
    /// (RFC 6528).
    fn initial_sequence(&self, peer_ip: Ipv4Addr, syn: &TcpSegment, now: Duration) -> u32 {
        // Deprecated in favor of a hasher in `std`, which the kernel lacks.
        #[expect(deprecated)]
        let mut hasher = SipHasher::new_with_keys(self.secret[0], self.secret[1]);
        (
            self.config.ip,
            syn.destination_port,
            peer_ip,
            syn.source_port,
        )
            .hash(&mut hasher);
        let clock = now.as_micros() / 4;
        (hasher.finish() as u32).wrapping_add(clock as u32)
    }
}

fn send_arp(
    destination_mac: [u8; 6],
    packet: ArpPacket,
    device: &mut impl Device,
) -> Result<(), TransmitError> {
    let mut frame = [0; ethernet::HEADER_LEN + arp::PACKET_LEN];
    let (header, body) = frame.split_at_mut(ethernet::HEADER_LEN);
    header.copy_from_slice(&ethernet::header(
        destination_mac,
        device.mac(),
        ETHERTYPE_ARP,
    ));
    body.copy_from_slice(&packet.to_bytes());
    device.transmit(&frame)
}

fn send_segment(
    source: Ipv4Addr,
    destination_mac: [u8; 6],
    destination: Ipv4Addr,
    segment: &TcpSegment,
    device: &mut impl Device,
) -> Result<(), TransmitError> {
    send_ipv4(
        source,
        destination_mac,
        destination,
        PROTOCOL_TCP,
        segment.wire_len(),
        |payload| segment.write(payload, source, destination),
        device,
    )
}

/// Sends one packet. `write` fills in its payload, `payload_len` bytes long.
fn send_ipv4(
    source: Ipv4Addr,
    destination_mac: [u8; 6],
    destination: Ipv4Addr,
    protocol: u8,
    payload_len: usize,
    write: impl FnOnce(&mut [u8]),
    device: &mut impl Device,
) -> Result<(), TransmitError> {
    let mut buf = [0; MAX_FRAME];
    let frame = buf
        .get_mut(..ethernet::HEADER_LEN + ipv4::HEADER_LEN + payload_len)
        .ok_or(TransmitError::TooLong)?;
    let (ethernet_header, packet) = frame.split_at_mut(ethernet::HEADER_LEN);
    let (ipv4_header, payload) = packet.split_at_mut(ipv4::HEADER_LEN);
    ethernet_header.copy_from_slice(&ethernet::header(
        destination_mac,
        device.mac(),
        ETHERTYPE_IPV4,
    ));
    ipv4_header.copy_from_slice(&ipv4::header(source, destination, protocol, payload_len));
    write(payload);
    device.transmit(frame)
}
#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    const OUR_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
    const OUR_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
    const PEER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

    const CONFIG: Ipv4Config = Ipv4Config {
        ip: OUR_IP,
        prefix_len: 24,
        gateway: Ipv4Addr::new(10, 0, 0, 254),
    };

    const REQUEST: ArpPacket = ArpPacket {
        operation: Operation::Request,
        sender_mac: PEER_MAC,
        sender_ip: PEER_IP,
        target_mac: [0; 6],
        target_ip: OUR_IP,
    };

    const PING: [u8; 10] = [8, 0, 0x7d, 0x61, 0x12, 0x34, 0x00, 0x01, b'h', b'i'];
    const PONG: [u8; 10] = [0, 0, 0x85, 0x61, 0x12, 0x34, 0x00, 0x01, b'h', b'i'];

    const CONNECT: TcpSegment = TcpSegment {
        source_port: 40000,
        destination_port: 7777,
        sequence: 1000,
        acknowledgment: None,
        syn: true,
        fin: false,
        rst: false,
        psh: false,
        window: 502,
        payload: &[],
    };

    /// Remembers the last frame sent.
    struct FakeDevice {
        sent: Option<Vec<u8>>,
    }

    impl Device for FakeDevice {
        fn mac(&self) -> [u8; 6] {
            OUR_MAC
        }

        fn transmit(&mut self, frame: &[u8]) -> Result<(), TransmitError> {
            self.sent = Some(frame.to_vec());
            Ok(())
        }

        fn receive(&mut self, _: &mut [u8; MAX_FRAME]) -> Option<usize> {
            None
        }
    }

    /// A stack that already knows the peer's MAC.
    fn stack() -> Stack {
        let mut stack = Stack::new(CONFIG, [1, 2]);
        stack.arp_table.learn(PEER_IP, PEER_MAC, Duration::ZERO);
        stack
    }

    fn answer_to(destination: [u8; 6], packet: ArpPacket) -> Option<Vec<u8>> {
        let frame = EthernetFrame {
            destination,
            source: PEER_MAC,
            ethertype: ETHERTYPE_ARP,
            payload: &packet.to_bytes(),
        };
        answer_to_frame(&mut stack(), &frame)
    }

    fn answer_to_ping(source: Ipv4Addr, destination: Ipv4Addr) -> Option<Vec<u8>> {
        answer_to_ipv4(&mut stack(), source, destination, PROTOCOL_ICMP, &PING)
    }

    /// Checks the addressing of the answer and returns its payload.
    fn answer_to_segment(stack: &mut Stack, segment: TcpSegment) -> Option<Vec<u8>> {
        let mut bytes = std::vec![0; segment.wire_len()];
        segment.write(&mut bytes, PEER_IP, OUR_IP);
        let sent = answer_to_ipv4(stack, PEER_IP, OUR_IP, PROTOCOL_TCP, &bytes)?;
        let frame = EthernetFrame::parse(&sent).unwrap();
        assert_eq!(frame.destination, PEER_MAC);
        let packet = Ipv4Packet::parse(frame.payload).unwrap();
        assert_eq!(packet.source, OUR_IP);
        assert_eq!(packet.destination, PEER_IP);
        assert_eq!(packet.protocol, PROTOCOL_TCP);
        Some(packet.payload.to_vec())
    }

    fn answer_to_ipv4(
        stack: &mut Stack,
        source: Ipv4Addr,
        destination: Ipv4Addr,
        protocol: u8,
        payload: &[u8],
    ) -> Option<Vec<u8>> {
        let mut packet = ipv4::header(source, destination, protocol, payload.len()).to_vec();
        packet.extend(payload);
        let frame = EthernetFrame {
            destination: OUR_MAC,
            source: PEER_MAC,
            ethertype: ETHERTYPE_IPV4,
            payload: &packet,
        };
        answer_to_frame(stack, &frame)
    }

    fn answer_to_frame(stack: &mut Stack, frame: &EthernetFrame) -> Option<Vec<u8>> {
        let mut device = FakeDevice { sent: None };
        stack.handle(frame, Duration::ZERO, &mut device).unwrap();
        stack.send_pending(Duration::ZERO, &mut device).unwrap();
        device.sent
    }

    #[test]
    fn answers_a_request_for_our_address() {
        for destination in [BROADCAST, OUR_MAC] {
            let sent = answer_to(destination, REQUEST).expect("no reply was sent");
            let frame = EthernetFrame::parse(&sent).unwrap();
            assert_eq!(frame.destination, PEER_MAC);
            assert_eq!(frame.source, OUR_MAC);
            assert_eq!(frame.ethertype, ETHERTYPE_ARP);
            assert_eq!(
                ArpPacket::parse(frame.payload),
                Some(ArpPacket {
                    operation: Operation::Reply,
                    sender_mac: OUR_MAC,
                    sender_ip: OUR_IP,
                    target_mac: PEER_MAC,
                    target_ip: PEER_IP,
                })
            );
        }
    }

    #[test]
    fn stays_quiet_when_the_request_is_not_for_us() {
        let other_ip = ArpPacket {
            target_ip: Ipv4Addr::new(10, 0, 0, 3),
            ..REQUEST
        };
        assert_eq!(answer_to(BROADCAST, other_ip), None);
        assert_eq!(answer_to([0x02, 0, 0, 0, 0, 0x03], REQUEST), None);
    }

    #[test]
    fn does_not_answer_a_reply() {
        let reply = ArpPacket {
            operation: Operation::Reply,
            ..REQUEST
        };
        assert_eq!(answer_to(OUR_MAC, reply), None);
    }

    #[test]
    fn answers_a_ping() {
        let sent = answer_to_ping(PEER_IP, OUR_IP).expect("no reply was sent");
        let frame = EthernetFrame::parse(&sent).unwrap();
        assert_eq!(frame.destination, PEER_MAC);
        assert_eq!(frame.source, OUR_MAC);
        assert_eq!(frame.ethertype, ETHERTYPE_IPV4);
        assert_eq!(
            Ipv4Packet::parse(frame.payload),
            Some(Ipv4Packet {
                source: OUR_IP,
                destination: PEER_IP,
                protocol: PROTOCOL_ICMP,
                payload: &PONG,
            })
        );
    }

    #[test]
    fn ignores_a_ping_it_should_not_answer() {
        assert_eq!(answer_to_ping(PEER_IP, Ipv4Addr::new(10, 0, 0, 3)), None);
        assert_eq!(answer_to_ping(Ipv4Addr::BROADCAST, OUR_IP), None);
    }

    #[test]
    fn refuses_a_connection() {
        let refusal = TcpSegment {
            source_port: 7777,
            destination_port: 40000,
            sequence: 0,
            acknowledgment: Some(1001),
            syn: false,
            rst: true,
            window: 0,
            ..CONNECT
        };
        let sent = answer_to_segment(&mut stack(), CONNECT).expect("no reset was sent");
        assert_eq!(TcpSegment::parse(&sent, OUR_IP, PEER_IP), Some(refusal));

        let data = TcpSegment {
            acknowledgment: Some(5000),
            syn: false,
            payload: b"ping",
            ..CONNECT
        };
        let sent = answer_to_segment(&mut stack(), data).expect("no reset was sent");
        assert_eq!(
            TcpSegment::parse(&sent, OUR_IP, PEER_IP),
            Some(TcpSegment {
                sequence: 5000,
                acknowledgment: None,
                ..refusal
            })
        );
    }

    #[test]
    fn does_not_answer_a_reset() {
        let reset = TcpSegment {
            syn: false,
            rst: true,
            ..CONNECT
        };
        assert_eq!(answer_to_segment(&mut stack(), reset), None);
    }

    /// Connects from `source_port` and returns the peer's last segment, to
    /// build the next ones from.
    fn connect(stack: &mut Stack, source_port: u16) -> TcpSegment<'static> {
        let syn = TcpSegment {
            source_port,
            ..CONNECT
        };
        let sent = answer_to_segment(stack, syn).expect("no SYN-ACK was sent");
        let syn_ack = TcpSegment::parse(&sent, OUR_IP, PEER_IP).unwrap();
        assert!(syn_ack.syn);
        assert_eq!(syn_ack.acknowledgment, Some(1001));
        let ack = TcpSegment {
            sequence: 1001,
            acknowledgment: Some(syn_ack.sequence_end()),
            syn: false,
            ..syn
        };
        assert_eq!(answer_to_segment(stack, ack), None);
        ack
    }

    #[test]
    fn accepts_connections_only_on_the_listening_port() {
        let mut stack = stack();
        stack.listen(7777);
        connect(&mut stack, 40000);

        let other_port = TcpSegment {
            destination_port: 7778,
            ..CONNECT
        };
        let sent = answer_to_segment(&mut stack, other_port).expect("no reset was sent");
        assert!(TcpSegment::parse(&sent, OUR_IP, PEER_IP).unwrap().rst);
    }

    #[test]
    fn each_connection_is_accepted_once() {
        let mut stack = stack();
        stack.listen(7777);
        assert_eq!(stack.accept(), None);
        connect(&mut stack, 40000);
        connect(&mut stack, 40001);

        assert!(stack.can_accept());
        let first = stack.accept().unwrap();
        let second = stack.accept().unwrap();
        assert_ne!(first, second);
        assert!(!stack.can_accept());
        assert_eq!(stack.accept(), None);
        assert!(stack.connection(first).unwrap().send(b"world"));
        assert_eq!(stack.connection(second).unwrap().send_room(), 1024);
    }

    #[test]
    fn a_connection_nobody_accepted_is_closed_with_the_listener() {
        let mut stack = stack();
        stack.listen(7777);
        connect(&mut stack, 40000);
        stack.stop_listening();
        assert_eq!(stack.accept(), None);

        let sent = send_pending(&mut stack).expect("no FIN was sent");
        let segment = &sent[ethernet::HEADER_LEN + ipv4::HEADER_LEN..];
        assert!(TcpSegment::parse(segment, OUR_IP, PEER_IP).unwrap().fin);
        let syn = TcpSegment {
            source_port: 40001,
            ..CONNECT
        };
        let sent = answer_to_segment(&mut stack, syn).expect("no reset was sent");
        assert!(TcpSegment::parse(&sent, OUR_IP, PEER_IP).unwrap().rst);
    }

    #[test]
    fn a_released_connection_throws_away_what_arrives() {
        let mut stack = stack();
        stack.listen(7777);
        let ack = connect(&mut stack, 40000);
        let id = stack.accept().unwrap();
        let data = TcpSegment {
            psh: true,
            payload: b"hello",
            ..ack
        };
        answer_to_segment(&mut stack, data);
        assert_eq!(stack.connection(id).unwrap().received(), b"hello");

        stack.release(id);
        send_pending(&mut stack);
        assert_eq!(stack.connection(id).unwrap().received(), b"");
    }

    #[test]
    fn a_closed_connection_makes_room_for_another() {
        let mut stack = stack();
        stack.listen(7777);
        let first = connect(&mut stack, 40000);
        for port in 1..MAX_CONNECTIONS as u16 {
            connect(&mut stack, 40000 + port);
        }
        let one_more = TcpSegment {
            source_port: 50000,
            ..CONNECT
        };
        assert_eq!(answer_to_segment(&mut stack, one_more), None);

        let reset = TcpSegment { rst: true, ..first };
        assert_eq!(answer_to_segment(&mut stack, reset), None);
        connect(&mut stack, 50000);
    }

    #[test]
    fn initial_sequences_depend_on_the_peer_the_secret_and_the_time() {
        let base = stack().initial_sequence(PEER_IP, &CONNECT, Duration::ZERO);
        let later = stack().initial_sequence(PEER_IP, &CONNECT, Duration::from_secs(1));
        assert_eq!(later.wrapping_sub(base), 250_000);

        let other_port = TcpSegment {
            source_port: 40001,
            ..CONNECT
        };
        let other_peer = stack().initial_sequence(PEER_IP, &other_port, Duration::ZERO);
        assert_ne!(other_peer, base);
        let other_secret = Stack::new(CONFIG, [1, 3]);
        assert_ne!(
            other_secret.initial_sequence(PEER_IP, &CONNECT, Duration::ZERO),
            base
        );
    }

    #[test]
    fn data_reaches_the_application_and_its_answer_goes_out() {
        let mut stack = stack();
        stack.listen(7777);
        assert!(answer_to_segment(&mut stack, CONNECT).is_some());
        assert_eq!(stack.connections().count(), 0, "still in the handshake");

        let ack = connect(&mut stack, 40001);
        let hello = TcpSegment {
            payload: b"hello",
            ..ack
        };
        answer_to_segment(&mut stack, hello).expect("no acknowledgment was sent");
        let connection = stack.connections().next().unwrap();
        assert_eq!(connection.received(), b"hello");
        assert!(connection.send(b"world"));

        let mut device = FakeDevice { sent: None };
        stack.send_pending(Duration::ZERO, &mut device).unwrap();
        let sent = device.sent.expect("no data was sent");
        let packet = Ipv4Packet::parse(EthernetFrame::parse(&sent).unwrap().payload).unwrap();
        let segment = TcpSegment::parse(packet.payload, OUR_IP, PEER_IP).unwrap();
        assert_eq!(segment.destination_port, 40001);
        assert_eq!(segment.payload, b"world");
    }

    /// Whom the stack asks for, if `sent` is an ARP request.
    fn asked_for(sent: Option<Vec<u8>>) -> Option<Ipv4Addr> {
        let sent = sent?;
        let frame = EthernetFrame::parse(&sent).unwrap();
        let packet = ArpPacket::parse(frame.payload)?;
        assert_eq!(frame.destination, BROADCAST);
        assert_eq!(packet.operation, Operation::Request);
        assert_eq!((packet.sender_mac, packet.sender_ip), (OUR_MAC, OUR_IP));
        Some(packet.target_ip)
    }

    fn send_pending(stack: &mut Stack) -> Option<Vec<u8>> {
        let mut device = FakeDevice { sent: None };
        stack.send_pending(Duration::ZERO, &mut device).unwrap();
        device.sent
    }

    #[test]
    fn data_waits_until_the_mac_is_known() {
        let mut stack = Stack::new(CONFIG, [1, 2]);
        stack.listen(7777);
        connect(&mut stack, 40000);
        assert_eq!(send_pending(&mut stack), None, "asked with nothing to send");

        assert!(stack.connections().next().unwrap().send(b"world"));
        assert_eq!(asked_for(send_pending(&mut stack)), Some(PEER_IP));
        assert_eq!(send_pending(&mut stack), None, "asked twice in a row");

        let mac = [0x02, 0, 0, 0, 0, 0x07];
        let reply = ArpPacket {
            operation: Operation::Reply,
            sender_mac: mac,
            target_mac: OUR_MAC,
            ..REQUEST
        };
        let frame = EthernetFrame {
            destination: OUR_MAC,
            source: mac,
            ethertype: ETHERTYPE_ARP,
            payload: &reply.to_bytes(),
        };
        let sent = answer_to_frame(&mut stack, &frame).expect("the data was not sent");
        assert!(sent.ends_with(b"world"));
        assert_eq!(EthernetFrame::parse(&sent).unwrap().destination, mac);
    }

    #[test]
    fn a_peer_on_another_network_is_reached_through_the_gateway() {
        let far = Ipv4Addr::new(192, 168, 9, 1);
        let mut stack = stack();
        let (mut connection, syn_ack) = Connection::accept(far, &CONNECT, 5000, Duration::ZERO);
        let ack = TcpSegment {
            sequence: 1001,
            acknowledgment: Some(syn_ack.sequence_end()),
            syn: false,
            ..CONNECT
        };
        assert_eq!(connection.handle(&ack, Duration::ZERO), Outcome::Keep(None));
        assert!(connection.send(b"world"));
        stack.connections[0] = Some(Entry {
            id: ConnectionId(0),
            usage: Usage::Waiting,
            connection,
        });
        assert_eq!(asked_for(send_pending(&mut stack)), Some(CONFIG.gateway));
    }

    #[test]
    fn learns_only_from_believable_senders() {
        let learned = |packet: ArpPacket| {
            let mut stack = Stack::new(CONFIG, [1, 2]);
            stack.learn_sender(&packet, Duration::ZERO);
            stack.arp_table.contains(packet.sender_ip)
        };
        assert!(learned(REQUEST));
        let other = Ipv4Addr::new(10, 0, 0, 3);
        for packet in [
            ArpPacket {
                target_ip: other,
                ..REQUEST
            },
            ArpPacket {
                sender_mac: BROADCAST,
                ..REQUEST
            },
            ArpPacket {
                sender_ip: OUR_IP,
                ..REQUEST
            },
            ArpPacket {
                sender_ip: Ipv4Addr::UNSPECIFIED,
                ..REQUEST
            },
            ArpPacket {
                sender_ip: Ipv4Addr::new(192, 168, 9, 1),
                ..REQUEST
            },
        ] {
            assert!(!learned(packet), "learned from {packet:?}");
        }
    }

    #[test]
    fn a_peer_that_disappears_does_not_keep_its_slot() {
        let mut stack = stack();
        stack.listen(7777);
        for port in 0..MAX_CONNECTIONS as u16 {
            let syn = TcpSegment {
                source_port: 40000 + port,
                ..CONNECT
            };
            assert!(answer_to_segment(&mut stack, syn).is_some());
        }
        let mut device = FakeDevice { sent: None };
        for second in 0..70 {
            let now = Duration::from_secs(second);
            stack.send_pending(now, &mut device).unwrap();
        }
        assert!(stack.connections.iter().all(Option::is_none));
    }

    #[test]
    fn a_new_connection_can_replace_one_in_time_wait() {
        let mut stack = stack();
        stack.listen(7777);
        for port in 0..MAX_CONNECTIONS as u16 {
            let ack = connect(&mut stack, 40000 + port);
            if port == 3 {
                stack.connections().last().unwrap().close();
                assert!(send_pending(&mut stack).is_some());
                let fin = TcpSegment {
                    acknowledgment: ack.acknowledgment.map(|number| number.wrapping_add(1)),
                    fin: true,
                    ..ack
                };
                assert!(answer_to_segment(&mut stack, fin).is_some());
            }
        }
        connect(&mut stack, 50000);
        let one_more = TcpSegment {
            source_port: 50001,
            ..CONNECT
        };
        assert_eq!(answer_to_segment(&mut stack, one_more), None);
    }
}
