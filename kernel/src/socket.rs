//! Sockets: what a task holds to use the network.
//!
//! A socket is a number, and only the task that opened it can use it. Nothing
//! here blocks except [`select`], so one task can serve many peers.

use crate::network;
use crate::sched;
use crate::sync::IrqSpinLock;
use crate::task::TaskId;
use xnuil_net::ConnectionId;

/// A set of sockets is a `u16` with one bit for each.
const MAX_SOCKETS: usize = 16;

/// The most one [`send`] takes. A socket is ready to write when it has room for
/// this much.
pub const MAX_SEND: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// There is no network card.
    NoNetwork,
    /// The task has no socket with this number, or not of this kind.
    BadSocket,
    /// There is nothing to read or no room to write now. [`select`] waits.
    WouldBlock,
    /// The connection is over.
    Disconnected,
    /// Someone is listening already, or there is no free socket.
    Busy,
    /// More than [`MAX_SEND`] bytes.
    TooLong,
}

#[derive(Clone, Copy)]
enum Kind {
    Listener,
    Connection(ConnectionId),
}

#[derive(Clone, Copy)]
struct Socket {
    owner: TaskId,
    kind: Kind,
}

type Table = [Option<Socket>; MAX_SOCKETS];

/// Always locked before the network.
static SOCKETS: IrqSpinLock<Table> = IrqSpinLock::new([None; MAX_SOCKETS]);

/// Which sockets are ready, or which to ask about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Set {
    pub read: u16,
    pub write: u16,
}

/// Accepts connections on `port`. The stack has only one listening port.
pub fn listen(port: u16) -> Result<usize, Error> {
    let mut sockets = SOCKETS.lock();
    let is_taken = |socket: &Socket| matches!(socket.kind, Kind::Listener);
    if sockets.iter().flatten().any(is_taken) {
        return Err(Error::Busy);
    }
    let free = free_number(&sockets)?;
    network::with(|stack| stack.listen(port)).ok_or(Error::NoNetwork)?;
    sockets[free] = Some(Socket {
        owner: sched::current_id(),
        kind: Kind::Listener,
    });
    Ok(free)
}

/// A new socket for the next connection.
pub fn accept(listener: usize) -> Result<usize, Error> {
    let mut sockets = SOCKETS.lock();
    let Kind::Listener = find(&sockets, listener)? else {
        return Err(Error::BadSocket);
    };
    let free = free_number(&sockets)?;
    let id = network::with(|stack| stack.accept())
        .ok_or(Error::NoNetwork)?
        .ok_or(Error::WouldBlock)?;
    sockets[free] = Some(Socket {
        owner: sched::current_id(),
        kind: Kind::Connection(id),
    });
    Ok(free)
}

/// Reads up to `buf.len()` bytes. 0 means that the peer closed its side.
pub fn receive(socket: usize, buf: &mut [u8]) -> Result<usize, Error> {
    with_connection(socket, |connection| {
        let received = connection.received();
        if received.is_empty() && !connection.peer_closed() {
            return Err(Error::WouldBlock);
        }
        let len = received.len().min(buf.len());
        buf[..len].copy_from_slice(&received[..len]);
        connection.consume(len);
        Ok(len)
    })
}

/// Queues all of `bytes`, or none of them.
pub fn send(socket: usize, bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() > MAX_SEND {
        return Err(Error::TooLong);
    }
    with_connection(socket, |connection| {
        connection
            .send(bytes)
            .then_some(())
            .ok_or(Error::WouldBlock)
    })
}

/// Gives the number back. What a connection queued is still sent.
pub fn close(socket: usize) -> Result<(), Error> {
    let mut sockets = SOCKETS.lock();
    let kind = find(&sockets, socket)?;
    sockets[socket] = None;
    shut(kind);
    Ok(())
}

/// Closes what a task that ends left open.
pub fn close_all(owner: TaskId) {
    let mut sockets = SOCKETS.lock();
    for slot in sockets.iter_mut() {
        if let Some(socket) = slot.take_if(|socket| socket.owner == owner) {
            shut(socket.kind);
        }
    }
}

/// Waits until a socket in `wanted` is ready, and returns the ones that are. A
/// connection that is over is always ready, so that its owner finds out.
pub fn select(wanted: Set) -> Result<Set, Error> {
    if wanted == Set::default() {
        // Nothing could ever end the wait.
        return Err(Error::BadSocket);
    }
    sched::wait_until(|| match ready(wanted) {
        Ok(set) if set == Set::default() => None,
        result => Some(result),
    })
}

fn ready(wanted: Set) -> Result<Set, Error> {
    let sockets = SOCKETS.lock();
    let mut ready = Set::default();
    for socket in 0..MAX_SOCKETS {
        let bit = 1 << socket;
        if (wanted.read | wanted.write) & bit == 0 {
            continue;
        }
        let kind = find(&sockets, socket)?;
        let (can_read, can_write) = network::with(|stack| match kind {
            Kind::Listener => (stack.can_accept(), false),
            Kind::Connection(id) => stack.connection(id).map_or((true, true), |connection| {
                (
                    !connection.received().is_empty() || connection.peer_closed(),
                    connection.send_room() >= MAX_SEND,
                )
            }),
        })
        .ok_or(Error::NoNetwork)?;
        if can_read {
            ready.read |= wanted.read & bit;
        }
        if can_write {
            ready.write |= wanted.write & bit;
        }
    }
    Ok(ready)
}

fn with_connection<R>(
    socket: usize,
    f: impl FnOnce(&mut xnuil_net::Connection) -> Result<R, Error>,
) -> Result<R, Error> {
    let sockets = SOCKETS.lock();
    let Kind::Connection(id) = find(&sockets, socket)? else {
        return Err(Error::BadSocket);
    };
    network::with(|stack| stack.connection(id).map(f))
        .ok_or(Error::NoNetwork)?
        .ok_or(Error::Disconnected)?
}

/// The current task's socket with this number.
fn find(sockets: &Table, socket: usize) -> Result<Kind, Error> {
    match sockets.get(socket) {
        Some(Some(found)) if found.owner == sched::current_id() => Ok(found.kind),
        _ => Err(Error::BadSocket),
    }
}

fn free_number(sockets: &Table) -> Result<usize, Error> {
    sockets.iter().position(Option::is_none).ok_or(Error::Busy)
}

fn shut(kind: Kind) {
    network::with(|stack| match kind {
        Kind::Listener => stack.stop_listening(),
        Kind::Connection(id) => stack.release(id),
    });
}
