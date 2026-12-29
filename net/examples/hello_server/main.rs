//! Runs the network stack on Linux, over a TAP device. The first argument, if
//! any, is how many frames out of 100 to lose on purpose.

mod hello;
mod link;
mod tap;

use std::env;
use std::fs::File;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

use link::Link;
use tap::Tap;
use xnuil_net::{Device, EthernetFrame, Ipv4Config, MAX_FRAME, Stack};

const INTERFACE: &str = "tap0";
/// The `02` first byte marks it as locally administered.
const MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x02];
/// The gateway is Linux's side of the TAP interface, as `just tap-up` sets it.
const CONFIG: Ipv4Config = Ipv4Config {
    ip: Ipv4Addr::new(10, 0, 0, 2),
    prefix_len: 24,
    gateway: Ipv4Addr::new(10, 0, 0, 1),
};
const PORT: u16 = 7777;

fn main() -> ExitCode {
    let loss_percent = match env::args().nth(1).as_deref().unwrap_or("0").parse() {
        Ok(percent @ 0..=100) => percent,
        _ => {
            eprintln!("the first argument must be a percentage of frames to lose, from 0 to 100");
            return ExitCode::FAILURE;
        }
    };
    let tap = match Tap::open(INTERFACE, MAC) {
        Ok(tap) => tap,
        Err(error) => {
            eprintln!("cannot attach to {INTERFACE}: {error} (did you run `just tap-up`?)");
            return ExitCode::FAILURE;
        }
    };
    println!("attached to {INTERFACE}, losing {loss_percent}% of the frames");
    let start = Instant::now();
    let mut device = Link::new(tap, loss_percent, start);

    let secret = random_secret().expect("cannot read a random secret from /dev/urandom");
    let mut stack = Stack::new(CONFIG, secret);
    stack.listen(PORT);
    println!("listening on {}:{PORT}", CONFIG.ip);

    let mut buf = [0; MAX_FRAME];
    loop {
        let received = device.receive(&mut buf);
        if let Some(frame) = received.and_then(|len| EthernetFrame::parse(&buf[..len]))
            && let Err(error) = stack.handle(&frame, start.elapsed(), &mut device)
        {
            println!("could not send the answer to that frame: {error:?}");
        }
        for connection in stack.connections() {
            hello::serve(connection);
        }
        if let Err(error) = stack.send_pending(start.elapsed(), &mut device) {
            println!("could not send TCP data: {error:?}");
        }
        if received.is_none() {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn random_secret() -> io::Result<[u64; 2]> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let secret = u128::from_ne_bytes(bytes);
    Ok([secret as u64, (secret >> 64) as u64])
}
