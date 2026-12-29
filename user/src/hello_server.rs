//! A TCP server on port 7777. It answers each line that says "hello" with
//! "world", and ignores the others.

#![no_std]
#![no_main]

mod sys;

const PORT: u16 = 7777;
const ANSWER: &[u8] = b"world\n";
/// Longer lines are not "hello", so only this much of a line is kept.
const LINE_MAX: usize = 32;
/// How many answers fit in one `send`.
const BATCH: usize = sys::MAX_SEND / ANSWER.len();

#[derive(Clone, Copy)]
struct Client {
    /// The line being received. `len` also counts what did not fit.
    line: [u8; LINE_MAX],
    len: usize,
    answers_owed: usize,
}

impl Client {
    const NEW: Self = Self {
        line: [0; LINE_MAX],
        len: 0,
        answers_owed: 0,
    };

    fn take(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                let line = self.line.get(..self.len).unwrap_or(&[]);
                if line.trim_ascii() == b"hello" {
                    self.answers_owed += 1;
                }
                self.len = 0;
            } else {
                if let Some(slot) = self.line.get_mut(self.len) {
                    *slot = byte;
                }
                self.len += 1;
            }
        }
    }
}

#[unsafe(no_mangle)]
#[unsafe(link_section = ".text.start")]
pub extern "C" fn _start() -> ! {
    let listener = sys::listen(PORT);
    if listener < 0 {
        sys::write(b"hello-server: cannot listen on port 7777\n");
        sys::exit(1);
    }
    serve(listener as usize)
}

fn serve(listener: usize) -> ! {
    // The place in the array is the number of the socket.
    let mut clients: [Option<Client>; sys::MAX_SOCKETS] = [None; sys::MAX_SOCKETS];
    loop {
        // A client that does not take its answers is not read either, so it can
        // only hold itself up.
        let (mut read, mut write) = (1 << listener, 0);
        for (socket, client) in clients.iter().enumerate() {
            match client {
                Some(client) if client.answers_owed > 0 => write |= 1 << socket,
                Some(_) => read |= 1 << socket,
                None => {}
            }
        }
        let Some(ready) = sys::select(read, write) else {
            sys::write(b"hello-server: cannot wait for the sockets\n");
            sys::exit(1);
        };

        for (socket, slot) in clients.iter_mut().enumerate() {
            let Some(client) = slot else { continue };
            let is_open = if ready.write & 1 << socket != 0 {
                answer(socket, client)
            } else if ready.read & 1 << socket != 0 {
                read_from(socket, client)
            } else {
                true
            };
            if !is_open {
                sys::close(socket);
                *slot = None;
            }
        }
        if ready.read & 1 << listener != 0 {
            let socket = sys::accept(listener);
            if socket >= 0 {
                clients[socket as usize] = Some(Client::NEW);
            }
        }
    }
}

/// Returns whether the connection goes on.
fn read_from(socket: usize, client: &mut Client) -> bool {
    let mut buf = [0; 256];
    let len = sys::receive(socket, &mut buf);
    if len > 0 {
        client.take(&buf[..len as usize]);
    }
    len > 0 || len == sys::WOULD_BLOCK
}

/// Returns whether the connection goes on.
fn answer(socket: usize, client: &mut Client) -> bool {
    let count = client.answers_owed.min(BATCH);
    let mut buf = [0; BATCH * ANSWER.len()];
    for (byte, &answer) in buf.iter_mut().zip(ANSWER.iter().cycle()) {
        *byte = answer;
    }
    let result = sys::send(socket, &buf[..count * ANSWER.len()]);
    if result >= 0 {
        client.answers_owed -= count;
    }
    result >= 0 || result == sys::WOULD_BLOCK
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    sys::exit(101)
}
