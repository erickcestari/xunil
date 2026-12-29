use core::net::Ipv4Addr;
use core::ops::Range;
use core::time::Duration;

use crate::buffer::Buffer;
use crate::rtt::RttEstimator;
use crate::tcp::TcpSegment;

const BUFFER_LEN: usize = 1024;

/// The most data we send in one segment. Every host accepts this much, so we
/// don't need to read the peer's maximum segment size (RFC 9293, 3.7.1).
const MAX_PAYLOAD: usize = 536;

/// How many times to send again before giving up on the peer: about 2 minutes,
/// because each wait is twice the last. RFC 1122 asks for at least 100 seconds.
const MAX_RETRIES: u8 = 6;

/// Fewer, about 1 minute, since anyone can send a SYN and take up room.
const MAX_SYN_ACK_RETRIES: u8 = 5;

/// How long to remember a connection that we closed first. RFC 9293 says 4
/// minutes, and Linux uses 1.
const TIME_WAIT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// We answered the peer's SYN, and wait for it to acknowledge ours.
    SynReceived,
    Established,
    /// The peer sent its FIN. We can still send.
    CloseWait,
    /// We sent our FIN too, and wait for the peer to acknowledge it.
    LastAck,
    /// We sent our FIN first, and it is not acknowledged. The peer can still
    /// send.
    FinWait1,
    /// The peer acknowledged our FIN, and can still send.
    FinWait2,
    /// Both sent a FIN at the same time, and ours is not acknowledged.
    Closing,
    /// Everything is done, but our last acknowledgment may be lost. We stay to
    /// repeat it.
    TimeWait,
}

/// Our side of one TCP connection.
#[derive(Clone, Debug)]
pub struct Connection {
    local_port: u16,
    peer_ip: Ipv4Addr,
    peer_port: u16,
    state: State,

    /// Sequence number of the first byte in `send_buffer`.
    send_unacknowledged: u32,
    /// Sequence number of the next byte we will send.
    send_next: u32,
    /// How many bytes after `send_unacknowledged` the peer has room for.
    send_window: u16,
    /// Bytes stay here until the peer acknowledges them.
    send_buffer: Buffer<BUFFER_LEN>,
    close_requested: bool,

    /// Sequence number of the next byte we expect.
    receive_next: u32,
    /// Bytes the application has not consumed yet.
    receive_buffer: Buffer<BUFFER_LEN>,
    ack_needed: bool,

    rtt: RttEstimator,
    /// The segment we measure the round-trip time with: the sequence number
    /// after it, and when we sent it.
    timed: Option<(u32, Duration)>,
    /// When to stop waiting for the peer.
    deadline: Option<Duration>,
    /// How many times the deadline passed since the peer last answered.
    retries: u8,
    /// The deadline passed, so the oldest segment must be sent again.
    timed_out: bool,
}

/// The next segment to send, without its data.
struct Plan {
    sequence: u32,
    syn: bool,
    /// Where the data is in `send_buffer`.
    range: Range<usize>,
    fin: bool,
}

/// What to do after a segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Send this answer now, if there is one. The rest of what there is to send
    /// comes from [`Connection::next_segment`].
    Keep(Option<TcpSegment<'static>>),
    /// The connection is over and must be forgotten.
    Close,
}

/// For the application.
impl Connection {
    /// The bytes received and not consumed yet.
    pub fn received(&self) -> &[u8] {
        self.receive_buffer.as_slice()
    }

    /// Whether nothing more can arrive until some bytes are consumed.
    pub fn is_receive_full(&self) -> bool {
        self.receive_buffer.free() == 0
    }

    /// Drops the `count` oldest received bytes, making room for more.
    pub fn consume(&mut self, count: usize) {
        let half = BUFFER_LEN / 2;
        let was_low = self.receive_buffer.free() < half;
        self.receive_buffer.remove(count);
        // The peer may have stopped sending, and has to learn there is room.
        if was_low && self.receive_buffer.free() >= half {
            self.ack_needed = true;
        }
    }

    /// How many bytes [`Self::send`] has room for.
    pub fn send_room(&self) -> usize {
        self.send_buffer.free()
    }

    /// Queues all of `bytes`, or none of them if they do not fit. Returns
    /// whether they fit.
    #[must_use]
    pub fn send(&mut self, bytes: &[u8]) -> bool {
        assert!(!self.close_requested, "cannot send: already closed");
        if bytes.len() > self.send_buffer.free() {
            return false;
        }
        self.send_buffer.push(bytes);
        true
    }

    /// Whether the peer has closed its side, so that no more data will come.
    pub fn peer_closed(&self) -> bool {
        match self.state {
            State::SynReceived | State::Established | State::FinWait1 | State::FinWait2 => false,
            State::CloseWait | State::LastAck | State::Closing | State::TimeWait => true,
        }
    }

    /// Closes our side, once everything queued is sent. Data can still arrive
    /// until the peer closes too.
    pub fn close(&mut self) {
        self.close_requested = true;
    }
}

/// For the stack.
impl Connection {
    /// Starts a connection from a peer's SYN. Returns it with the SYN-ACK to
    /// send. `initial_sequence` must be hard for others to guess.
    pub(crate) fn accept(
        peer_ip: Ipv4Addr,
        syn: &TcpSegment,
        initial_sequence: u32,
        now: Duration,
    ) -> (Self, TcpSegment<'static>) {
        // Each SYN counts as one byte. Data sent along with the peer's is not
        // acknowledged, so the peer sends it again.
        let send_next = initial_sequence.wrapping_add(1);
        let connection = Self {
            local_port: syn.destination_port,
            peer_ip,
            peer_port: syn.source_port,
            state: State::SynReceived,
            send_unacknowledged: send_next,
            send_next,
            send_window: syn.window,
            send_buffer: Buffer::new(),
            close_requested: false,
            receive_next: syn.sequence.wrapping_add(1),
            receive_buffer: Buffer::new(),
            ack_needed: false,
            rtt: RttEstimator::new(),
            timed: Some((send_next, now)),
            deadline: None,
            retries: 0,
            timed_out: false,
        };
        let syn_ack = connection.syn_ack();
        (connection, syn_ack)
    }

    pub(crate) const fn peer_ip(&self) -> Ipv4Addr {
        self.peer_ip
    }

    /// Whether the handshake is done, so that the application may use it.
    pub(crate) fn is_established(&self) -> bool {
        self.state != State::SynReceived
    }

    pub(crate) fn is_in_time_wait(&self) -> bool {
        self.state == State::TimeWait
    }

    pub(crate) fn matches(&self, peer_ip: Ipv4Addr, segment: &TcpSegment) -> bool {
        self.local_port == segment.destination_port
            && self.peer_ip == peer_ip
            && self.peer_port == segment.source_port
    }

    /// Handles a segment that [`Self::matches`] (RFC 9293, 3.10.7.4).
    pub(crate) fn handle(&mut self, segment: &TcpSegment, now: Duration) -> Outcome {
        // The same SYN again means that our SYN-ACK was lost.
        let is_first_syn = segment.syn && segment.sequence.wrapping_add(1) == self.receive_next;
        if self.state == State::SynReceived && is_first_syn {
            self.timed = None;
            return Outcome::Keep(Some(self.syn_ack()));
        }
        if segment.rst {
            // Only an exact number counts, so that others cannot guess one that
            // closes the connection (RFC 5961).
            return if segment.sequence == self.receive_next {
                Outcome::Close
            } else {
                Outcome::Keep(None)
            };
        }
        // How far the segment is from what we expect, before or after it.
        let distance = segment
            .sequence
            .wrapping_sub(self.receive_next)
            .cast_signed()
            .unsigned_abs();
        if segment.syn || distance > BUFFER_LEN as u32 {
            self.ack_needed = true;
            return Outcome::Keep(None);
        }
        let Some(acknowledgment) = segment.acknowledgment else {
            return Outcome::Keep(None);
        };

        // The acknowledgment counts even if the data is repeated or comes after
        // a gap. Otherwise we would send again what the peer already has.
        if self.state == State::SynReceived {
            if acknowledgment != self.send_next {
                return Outcome::Keep(segment.reset());
            }
            self.state = State::Established;
            self.send_window = segment.window;
            self.on_progress(now);
        } else {
            let acknowledged = acknowledgment.wrapping_sub(self.send_unacknowledged);
            if acknowledged <= self.in_flight() {
                // An old segment that acknowledges nothing new has an old window.
                let is_old = segment
                    .sequence
                    .wrapping_sub(self.receive_next)
                    .cast_signed()
                    < 0;
                if acknowledged > 0 || !is_old {
                    self.on_acknowledgment(acknowledged, segment.window, now);
                }
            } else if acknowledged.cast_signed() > 0 {
                // It acknowledges bytes we never sent.
                self.ack_needed = true;
                return Outcome::Keep(None);
            }
        }

        if self.in_flight() == 0 {
            // In these states we sent our FIN, so now it is acknowledged.
            match self.state {
                State::FinWait1 => self.state = State::FinWait2,
                State::Closing => self.state = State::TimeWait,
                State::LastAck => return Outcome::Close,
                _ => {}
            }
        }
        let Some(payload) = self.new_payload(segment) else {
            // Tell the peer where we are. After a gap, it sends the lost
            // segment and this one again.
            self.ack_needed = true;
            if self.state == State::TimeWait {
                // The peer repeats its FIN, so start the wait again.
                self.deadline = None;
            }
            return Outcome::Keep(None);
        };
        if matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) {
            self.receive(payload, segment.fin);
        }
        Outcome::Keep(None)
    }

    /// The peer has the first `acknowledged` bytes in flight, and room for
    /// `window` more.
    fn on_acknowledgment(&mut self, acknowledged: u32, window: u16, now: Duration) {
        self.retries = 0;
        if acknowledged > 0 {
            // Our FIN counts as one byte, but it is not in the buffer.
            let bytes = (acknowledged as usize).min(self.send_buffer.as_slice().len());
            self.send_buffer.remove(bytes);
            self.send_unacknowledged = self.send_unacknowledged.wrapping_add(acknowledged);
            self.on_progress(now);
        }
        if self.send_window == 0 && window > 0 && self.in_flight() > 0 {
            // The peer dropped the byte we tried its window with.
            self.timed_out = true;
        }
        self.send_window = window;
    }

    /// Something new was acknowledged, so the timer starts again.
    fn on_progress(&mut self, now: Duration) {
        self.retries = 0;
        self.deadline = None;
        self.timed_out = false;
        if let Some((end, sent_at)) = self.timed
            && self.send_unacknowledged.wrapping_sub(end).cast_signed() >= 0
        {
            self.rtt.sample(now.saturating_sub(sent_at));
            self.timed = None;
        }
    }

    /// The part of the payload that we have not received yet. `None` if the
    /// segment has nothing new, or starts after a gap.
    fn new_payload<'a>(&self, segment: &TcpSegment<'a>) -> Option<&'a [u8]> {
        let repeated = self.receive_next.wrapping_sub(segment.sequence);
        if repeated == 0 {
            return Some(segment.payload);
        }
        let len = segment.sequence_end().wrapping_sub(segment.sequence);
        // After a gap, `repeated` is negative, which is huge as a `u32`.
        if repeated >= len {
            return None;
        }
        segment.payload.get(repeated as usize..)
    }

    fn receive(&mut self, payload: &[u8], fin: bool) {
        if payload.is_empty() && !fin {
            return;
        }
        self.ack_needed = true;
        let stored = self.receive_buffer.push(payload);
        self.receive_next = self.receive_next.wrapping_add(stored as u32);
        // The FIN comes after the data, so it waits if the data did not fit.
        if fin && stored == payload.len() {
            self.receive_next = self.receive_next.wrapping_add(1);
            self.state = match self.state {
                State::FinWait1 => State::Closing,
                State::FinWait2 => State::TimeWait,
                _ => State::CloseWait,
            };
        }
    }

    /// Checks the timer. Returns whether the connection is over. Must be called
    /// often, and before [`Self::next_segment`].
    pub(crate) fn check_timer(&mut self, now: Duration) -> bool {
        if !self.needs_timer() {
            self.deadline = None;
            return false;
        }
        let deadline = *self.deadline.get_or_insert_with(|| {
            now + match self.state {
                State::TimeWait => TIME_WAIT,
                _ => self.rtt.timeout(),
            }
        });
        if now < deadline {
            return false;
        }
        let max_retries = match self.state {
            State::TimeWait => return true,
            State::SynReceived => MAX_SYN_ACK_RETRIES,
            _ => MAX_RETRIES,
        };
        if self.retries == max_retries {
            return true;
        }
        self.retries += 1;
        self.timed_out = true;
        self.rtt.back_off();
        self.deadline = Some(now + self.rtt.timeout());
        false
    }

    /// Whether we wait for the peer to acknowledge something or to make room,
    /// or for TIME-WAIT to end.
    fn needs_timer(&self) -> bool {
        match self.state {
            State::SynReceived | State::TimeWait => true,
            _ => {
                self.in_flight() > 0
                    || !self.send_buffer.as_slice().is_empty()
                    || self.fin_is_pending()
            }
        }
    }

    /// Whether we have to send a FIN that we have not sent yet.
    fn fin_is_pending(&self) -> bool {
        self.close_requested && matches!(self.state, State::Established | State::CloseWait)
    }

    fn plan(&self) -> Option<Plan> {
        let in_flight = self.in_flight() as usize;
        let queued = self.send_buffer.as_slice().len();

        if self.timed_out && self.state == State::SynReceived {
            return Some(Plan {
                sequence: self.send_next.wrapping_sub(1),
                syn: true,
                range: 0..0,
                fin: false,
            });
        }
        // Only the oldest segment, in case the network is overloaded.
        if self.timed_out && in_flight > 0 {
            let end = in_flight.min(queued).min(MAX_PAYLOAD);
            return Some(Plan {
                sequence: self.send_unacknowledged,
                syn: false,
                range: 0..end,
                // More in flight than what is queued means we sent our FIN.
                fin: in_flight > queued && end == queued,
            });
        }

        // Can be one more than what is queued, because of our FIN.
        let start = in_flight.min(queued);
        let mut room = usize::from(self.send_window).saturating_sub(in_flight);
        if self.timed_out {
            // The segment that said there is room again may be lost. One byte
            // too many makes the peer repeat it.
            room = room.max(1);
        }
        let len = (queued - start).min(room).min(MAX_PAYLOAD);
        let fin = self.fin_is_pending() && start + len == queued;
        if len == 0 && !fin && !self.ack_needed {
            return None;
        }
        Some(Plan {
            sequence: self.send_next,
            syn: false,
            range: start..start + len,
            fin,
        })
    }

    pub(crate) fn has_segment(&self) -> bool {
        self.plan().is_some()
    }

    /// The next segment to send, or `None` if there is nothing to send now.
    /// It counts as sent from here on.
    pub(crate) fn next_segment(&mut self, now: Duration) -> Option<TcpSegment<'_>> {
        let plan = self.plan()?;
        let header = TcpSegment {
            sequence: plan.sequence,
            syn: plan.syn,
            fin: plan.fin,
            psh: !plan.range.is_empty(),
            ..self.ack()
        };
        self.ack_needed = false;
        self.timed_out = false;

        let len = plan.range.len() as u32 + u32::from(plan.fin);
        if plan.syn || plan.sequence != self.send_next {
            // Its acknowledgment could be for the first copy or for this one,
            // so it does not tell the round-trip time.
            self.timed = None;
        } else if len > 0 {
            self.send_next = self.send_next.wrapping_add(len);
            self.timed.get_or_insert((self.send_next, now));
            if plan.fin {
                self.state = match self.state {
                    State::CloseWait => State::LastAck,
                    _ => State::FinWait1,
                };
            }
        }
        Some(TcpSegment {
            payload: &self.send_buffer.as_slice()[plan.range],
            ..header
        })
    }

    /// How much we sent that is not acknowledged yet. Our FIN counts as one.
    const fn in_flight(&self) -> u32 {
        self.send_next.wrapping_sub(self.send_unacknowledged)
    }

    fn syn_ack(&self) -> TcpSegment<'static> {
        TcpSegment {
            sequence: self.send_next.wrapping_sub(1),
            syn: true,
            ..self.ack()
        }
    }

    fn ack(&self) -> TcpSegment<'static> {
        TcpSegment {
            source_port: self.local_port,
            destination_port: self.peer_port,
            sequence: self.send_next,
            acknowledgment: Some(self.receive_next),
            syn: false,
            fin: false,
            rst: false,
            psh: false,
            window: self.receive_buffer.free() as u16,
            payload: &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    const PEER_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);

    const NOW: Duration = Duration::ZERO;

    const SYN: TcpSegment = TcpSegment {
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

    /// The peer's answer to our SYN-ACK.
    const ACK: TcpSegment = TcpSegment {
        sequence: 1001,
        acknowledgment: Some(5001),
        syn: false,
        ..SYN
    };

    const HELLO: TcpSegment = TcpSegment {
        payload: b"hello",
        ..ACK
    };

    const FIN: TcpSegment = TcpSegment { fin: true, ..ACK };

    const OUR_ACK: TcpSegment = TcpSegment {
        source_port: 7777,
        destination_port: 40000,
        sequence: 5001,
        acknowledgment: Some(1001),
        syn: false,
        fin: false,
        rst: false,
        psh: false,
        window: 1024,
        payload: &[],
    };

    const OUR_SYN_ACK: TcpSegment = TcpSegment {
        sequence: 5000,
        syn: true,
        ..OUR_ACK
    };

    fn accept(syn: &TcpSegment, initial_sequence: u32) -> (Connection, TcpSegment<'static>) {
        Connection::accept(PEER_IP, syn, initial_sequence, NOW)
    }

    fn half_open() -> Connection {
        accept(&SYN, 5000).0
    }

    fn established() -> Connection {
        let mut connection = half_open();
        keep(&mut connection, &ACK);
        assert_eq!(connection.state, State::Established);
        assert_eq!(connection.next_segment(NOW), None);
        connection
    }

    /// Handles a segment that needs no immediate answer.
    fn keep(connection: &mut Connection, segment: &TcpSegment) {
        assert_eq!(connection.handle(segment, NOW), Outcome::Keep(None));
    }

    #[test]
    fn completes_the_handshake() {
        let (mut connection, answer) = accept(&SYN, 5000);
        assert_eq!(answer, OUR_SYN_ACK);
        assert!(!connection.is_established());
        keep(&mut connection, &ACK);
        assert!(connection.is_established());
    }

    #[test]
    fn repeats_a_lost_syn_ack() {
        let mut connection = half_open();
        assert_eq!(
            connection.handle(&SYN, NOW),
            Outcome::Keep(Some(OUR_SYN_ACK))
        );
        assert_eq!(connection.state, State::SynReceived);
    }

    #[test]
    fn a_wrong_acknowledgment_does_not_establish() {
        let mut connection = half_open();
        let wrong = TcpSegment {
            acknowledgment: Some(5002),
            ..ACK
        };
        assert_eq!(connection.handle(&wrong, NOW), Outcome::Keep(wrong.reset()));
        let missing = TcpSegment {
            acknowledgment: None,
            ..ACK
        };
        keep(&mut connection, &missing);
        assert_eq!(connection.state, State::SynReceived);
    }

    #[test]
    fn only_an_exact_reset_closes() {
        let reset = TcpSegment { rst: true, ..ACK };
        let guess = TcpSegment {
            sequence: 1002,
            ..reset
        };
        for mut connection in [half_open(), established()] {
            keep(&mut connection, &guess);
            assert_eq!(connection.handle(&reset, NOW), Outcome::Close);
        }
    }

    #[test]
    fn receives_data_and_acknowledges_it() {
        let mut connection = established();
        keep(&mut connection, &HELLO);
        assert_eq!(connection.received(), b"hello");
        let ack = TcpSegment {
            acknowledgment: Some(1006),
            window: 1019,
            ..OUR_ACK
        };
        assert_eq!(connection.next_segment(NOW), Some(ack));
        assert_eq!(connection.next_segment(NOW), None);

        connection.consume(2);
        assert_eq!(connection.received(), b"llo");
    }

    #[test]
    fn acknowledges_repeated_data_without_storing_it_twice() {
        let mut connection = established();
        keep(&mut connection, &HELLO);
        connection.next_segment(NOW);
        keep(&mut connection, &HELLO);
        assert_eq!(connection.received(), b"hello");
        assert_eq!(
            connection.next_segment(NOW).unwrap().acknowledgment,
            Some(1006)
        );

        let overlapping = TcpSegment {
            sequence: 1004,
            payload: b"lo world",
            ..ACK
        };
        keep(&mut connection, &overlapping);
        assert_eq!(connection.received(), b"hello world");
    }

    #[test]
    fn answers_an_out_of_place_segment_with_where_we_are() {
        let keepalive = TcpSegment {
            sequence: 1000,
            ..ACK
        };
        let after_a_gap = TcpSegment {
            sequence: 1002,
            ..HELLO
        };
        for segment in [keepalive, after_a_gap, SYN] {
            let mut connection = established();
            keep(&mut connection, &segment);
            assert_eq!(connection.next_segment(NOW), Some(OUR_ACK));
            assert_eq!(connection.received(), b"");
        }
    }

    #[test]
    fn an_acknowledgment_counts_even_if_the_data_does_not() {
        let hello = |sequence, window| TcpSegment {
            sequence,
            acknowledgment: Some(5006),
            window,
            ..HELLO
        };
        // Sent again, and after a gap.
        for sequence in [1001, 1011] {
            let mut connection = established();
            keep(&mut connection, &HELLO);
            assert!(connection.send(b"world"));
            connection.next_segment(NOW);
            keep(&mut connection, &hello(sequence, 400));
            assert_eq!(connection.in_flight(), 0);
            assert_eq!(connection.send_window, 400);
            assert_eq!(connection.received(), b"hello");

            keep(&mut connection, &hello(1001, 0));
            assert_eq!(connection.send_window, 400, "used an old window");
        }
    }

    #[test]
    fn ignores_an_acknowledgment_far_from_the_window() {
        let mut connection = established();
        assert!(connection.send(b"world"));
        connection.next_segment(NOW);
        let forged = TcpSegment {
            sequence: 1001 + 5000,
            acknowledgment: Some(5006),
            ..ACK
        };
        keep(&mut connection, &forged);
        assert_eq!(connection.in_flight(), 5);
    }

    #[test]
    fn a_full_buffer_stops_the_peer_until_there_is_room() {
        let mut connection = established();
        let too_much = TcpSegment {
            payload: &[b'x'; 1100],
            fin: true,
            ..ACK
        };
        keep(&mut connection, &too_much);
        assert!(!connection.peer_closed(), "the FIN comes after lost data");
        let full = TcpSegment {
            acknowledgment: Some(1001 + 1024),
            window: 0,
            ..OUR_ACK
        };
        assert_eq!(connection.next_segment(NOW), Some(full));

        connection.consume(100);
        assert_eq!(connection.next_segment(NOW), None);
        connection.consume(500);
        let reopened = TcpSegment {
            window: 600,
            ..full
        };
        assert_eq!(connection.next_segment(NOW), Some(reopened));
    }

    #[test]
    fn an_answer_carries_the_acknowledgment() {
        let mut connection = established();
        keep(&mut connection, &HELLO);
        connection.consume(5);
        assert!(connection.send(b"world"));
        let world = TcpSegment {
            acknowledgment: Some(1006),
            psh: true,
            payload: b"world",
            ..OUR_ACK
        };
        assert_eq!(connection.next_segment(NOW), Some(world));
        assert_eq!(connection.next_segment(NOW), None);
    }

    #[test]
    fn sends_no_more_than_a_segment_or_the_window_holds() {
        let mut connection = established();
        let window = |acknowledgment, window| TcpSegment {
            acknowledgment: Some(acknowledgment),
            window,
            ..ACK
        };
        keep(&mut connection, &window(5001, 600));
        assert!(connection.send(&[b'x'; 1000]));
        assert_eq!(connection.next_segment(NOW).unwrap().payload.len(), 536);
        assert_eq!(connection.next_segment(NOW).unwrap().payload.len(), 64);
        assert_eq!(connection.next_segment(NOW), None);

        keep(&mut connection, &window(5001 + 536, 600));
        let rest = connection.next_segment(NOW).unwrap();
        assert_eq!(rest.sequence, 5001 + 600);
        assert_eq!(rest.payload.len(), 400);
    }

    #[test]
    fn keeps_sent_bytes_until_they_are_acknowledged() {
        let mut connection = established();
        assert!(connection.send(&[b'x'; 1000]));
        assert!(!connection.send(&[b'x'; 25]), "24 bytes are free");
        connection.next_segment(NOW);
        assert_eq!(connection.send_buffer.free(), 24);

        let ack = TcpSegment {
            acknowledgment: Some(5001 + 100),
            ..ACK
        };
        keep(&mut connection, &ack);
        assert_eq!(connection.send_buffer.free(), 124);
        // An older one, arriving late, changes nothing.
        keep(&mut connection, &ACK);
        assert_eq!(connection.send_buffer.free(), 124);
    }

    #[test]
    fn rejects_an_acknowledgment_of_bytes_never_sent() {
        let mut connection = established();
        let wrong = TcpSegment {
            acknowledgment: Some(5002),
            ..HELLO
        };
        keep(&mut connection, &wrong);
        assert_eq!(connection.received(), b"");
        assert_eq!(connection.next_segment(NOW), Some(OUR_ACK));
    }

    #[test]
    fn closes_after_sending_what_is_queued() {
        let mut connection = established();
        keep(&mut connection, &TcpSegment { fin: true, ..HELLO });
        assert_eq!(connection.received(), b"hello");
        assert!(connection.peer_closed());

        assert!(connection.send(&[b'x'; 501]));
        assert!(connection.send(b"yz"));
        connection.close();
        // The window has room for 502 of the 503 bytes.
        let first = connection.next_segment(NOW).unwrap();
        assert_eq!(first.acknowledgment, Some(1007));
        assert_eq!((first.payload.len(), first.fin), (502, false));
        assert_eq!(connection.next_segment(NOW), None);

        let ack = |acknowledgment| TcpSegment {
            sequence: 1007,
            acknowledgment: Some(acknowledgment),
            ..ACK
        };
        keep(&mut connection, &ack(5503));
        let last = connection.next_segment(NOW).unwrap();
        assert_eq!((last.payload, last.fin), (&b"z"[..], true));
        assert_eq!(connection.next_segment(NOW), None);

        keep(&mut connection, &ack(5504));
        assert_eq!(connection.handle(&ack(5505), NOW), Outcome::Close);
    }

    #[test]
    fn acknowledges_a_repeated_fin() {
        let mut connection = established();
        for _ in 0..2 {
            keep(&mut connection, &FIN);
            let ack = connection.next_segment(NOW).unwrap();
            assert_eq!(ack.acknowledgment, Some(1002));
        }
    }

    #[test]
    fn sequence_numbers_wrap() {
        let syn = TcpSegment {
            sequence: u32::MAX - 2,
            ..SYN
        };
        let hello = TcpSegment {
            sequence: u32::MAX - 1,
            acknowledgment: Some(u32::MAX - 1),
            ..HELLO
        };
        let (mut connection, answer) = accept(&syn, u32::MAX - 2);
        assert_eq!(answer.acknowledgment, Some(u32::MAX - 1));
        keep(&mut connection, &hello);
        assert!(connection.send(b"world"));
        let world = connection.next_segment(NOW).unwrap();
        assert_eq!(world.sequence, u32::MAX - 1);
        assert_eq!(world.acknowledgment, Some(3));

        let ack = TcpSegment {
            sequence: 3,
            acknowledgment: Some(3),
            ..ACK
        };
        keep(&mut connection, &ack);
        assert_eq!(connection.in_flight(), 0);
        assert_eq!(connection.send_buffer.as_slice(), b"");
    }

    const fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// Runs the timer for `seconds`, 10 times a second. Returns when segments
    /// were sent, in seconds, and when the connection gave up, if it did.
    fn run(connection: &mut Connection, seconds: u64) -> (Vec<u64>, Option<u64>) {
        let mut sent = Vec::new();
        for tick in 0..=seconds * 10 {
            let now = at(tick * 100);
            if connection.check_timer(now) {
                return (sent, Some(tick / 10));
            }
            while connection.next_segment(now).is_some() {
                sent.push(tick / 10);
            }
        }
        (sent, None)
    }

    #[test]
    fn sends_again_with_longer_waits_and_then_gives_up() {
        let mut connection = established();
        assert!(connection.send(b"world"));
        let (sent, gave_up) = run(&mut connection, 200);
        assert_eq!(sent, [0, 1, 3, 7, 15, 31, 63]);
        assert_eq!(gave_up, Some(123));

        let (sent, gave_up) = run(&mut half_open(), 200);
        assert_eq!(sent, [1, 3, 7, 15, 31]);
        assert_eq!(gave_up, Some(63));
    }

    #[test]
    fn an_idle_connection_needs_no_timer() {
        assert_eq!(run(&mut established(), 1000), (Vec::new(), None));
    }

    /// Lets the timer expire once, and returns what is sent then.
    fn after_timeout(connection: &mut Connection) -> TcpSegment<'_> {
        assert!(!connection.check_timer(at(0)));
        assert!(!connection.check_timer(at(999)));
        assert!(!connection.has_segment(), "sent something too early");
        assert!(!connection.check_timer(at(1000)));
        connection.next_segment(at(1000)).expect("sent nothing")
    }

    #[test]
    fn repeats_the_syn_ack_if_nobody_answers() {
        assert_eq!(after_timeout(&mut half_open()), OUR_SYN_ACK);
    }

    #[test]
    fn sends_only_the_oldest_segment_again() {
        let mut connection = established();
        keep(
            &mut connection,
            &TcpSegment {
                window: 1024,
                ..ACK
            },
        );
        assert!(connection.send(&[b'x'; 1000]));
        while connection.next_segment(NOW).is_some() {}
        let again = after_timeout(&mut connection);
        assert_eq!((again.sequence, again.payload.len()), (5001, 536));
        assert_eq!(connection.next_segment(at(1000)), None);
        assert_eq!(connection.send_next, 6001);
    }

    #[test]
    fn repeats_a_lost_fin() {
        let mut connection = established();
        keep(&mut connection, &FIN);
        assert!(connection.send(b"world"));
        connection.close();
        let first = connection.next_segment(NOW).unwrap();
        let first = (first.sequence, first.payload.len(), first.fin);
        assert_eq!(first, (5001, 5, true));
        let again = after_timeout(&mut connection);
        assert_eq!((again.sequence, again.payload.len(), again.fin), first);

        // Now only the data arrives.
        let ack = TcpSegment {
            sequence: 1002,
            acknowledgment: Some(5006),
            ..ACK
        };
        keep(&mut connection, &ack);
        assert!(!connection.check_timer(at(1100)));
        assert!(!connection.check_timer(at(5000)));
        let fin = connection.next_segment(at(5000)).unwrap();
        assert_eq!((fin.sequence, fin.payload.len(), fin.fin), (5006, 0, true));
    }

    #[test]
    fn measures_the_round_trip_only_with_segments_sent_once() {
        let ack = TcpSegment {
            acknowledgment: Some(5006),
            ..ACK
        };
        let mut connection = established();
        assert!(connection.send(b"world"));
        connection.next_segment(at(0));
        connection.handle(&ack, at(2000));
        // The handshake took 0, so the average is 250 and the deviation 500.
        assert_eq!(connection.rtt.timeout(), at(250 + 4 * 500));

        let mut connection = established();
        assert!(connection.send(b"world"));
        connection.next_segment(at(0));
        after_timeout(&mut connection);
        connection.handle(&ack, at(1800));
        assert_eq!(connection.rtt.timeout(), at(2000), "only backed off");
    }

    #[test]
    fn tries_a_closed_window_until_it_opens() {
        let window = |acknowledgment, window| TcpSegment {
            acknowledgment: Some(acknowledgment),
            window,
            ..ACK
        };
        let mut connection = established();
        keep(&mut connection, &window(5001, 0));
        assert!(connection.send(b"world"));
        assert_eq!(connection.next_segment(NOW), None);
        assert_eq!(after_timeout(&mut connection).payload, b"w");

        // The peer keeps answering that it has no room, so we never give up.
        for second in 2..1000 {
            keep(&mut connection, &window(5001, 0));
            assert!(!connection.check_timer(at(second * 1000)));
            if let Some(segment) = connection.next_segment(at(second * 1000)) {
                assert_eq!(segment.payload, b"w");
            }
        }
        keep(&mut connection, &window(5001, 100));
        assert_eq!(connection.next_segment(NOW).unwrap().payload, b"w");
        assert_eq!(connection.next_segment(NOW).unwrap().payload, b"orld");
    }

    /// We closed first, and sent our FIN.
    fn closed_first() -> Connection {
        let mut connection = established();
        connection.close();
        let fin = connection.next_segment(NOW).unwrap();
        assert_eq!((fin.sequence, fin.fin), (5001, true));
        assert_eq!(connection.state, State::FinWait1);
        connection
    }

    #[test]
    fn closing_first_still_receives_and_then_waits() {
        let mut connection = closed_first();
        let ack = TcpSegment {
            acknowledgment: Some(5002),
            ..ACK
        };
        keep(&mut connection, &ack);
        assert_eq!(connection.state, State::FinWait2);
        let last_words = TcpSegment {
            fin: true,
            payload: b"bye",
            ..ack
        };
        keep(&mut connection, &last_words);
        assert_eq!(connection.received(), b"bye");
        assert!(connection.is_in_time_wait());
        let answer = connection.next_segment(NOW).unwrap();
        assert_eq!(answer.acknowledgment, Some(1005));

        // The peer did not get that, and repeats its FIN 40 seconds later.
        assert!(!connection.check_timer(at(0)));
        keep(&mut connection, &last_words);
        assert!(!connection.check_timer(at(40_000)));
        let answer = connection.next_segment(at(40_000)).unwrap();
        assert_eq!(answer.acknowledgment, Some(1005));
        assert!(!connection.check_timer(at(99_999)));
        assert!(connection.check_timer(at(100_000)));
    }

    #[test]
    fn both_can_close_at_the_same_time() {
        let mut connection = closed_first();
        keep(&mut connection, &FIN);
        assert_eq!(connection.state, State::Closing);
        let ack = TcpSegment {
            sequence: 1002,
            acknowledgment: Some(5002),
            ..ACK
        };
        keep(&mut connection, &ack);
        assert!(connection.is_in_time_wait());
    }
}
