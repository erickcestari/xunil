//! Runs the network stack on the card. Programs reach it through
//! [`crate::socket`].

use alloc::boxed::Box;
use core::net::Ipv4Addr;
use core::time::Duration;

use xnuil_net::{Device, EthernetFrame, Ipv4Config, MAX_FRAME, Stack};

use crate::arch::x86_64::cpu;
use crate::drivers::e1000;
use crate::sync::IrqSpinLock;
use crate::{println, sched, time};

/// What QEMU's network expects its first machine to use. There is no DHCP.
const CONFIG: Ipv4Config = Ipv4Config {
    ip: Ipv4Addr::new(10, 0, 2, 15),
    prefix_len: 24,
    gateway: Ipv4Addr::new(10, 0, 2, 2),
};

/// How often to check the timers of the connections, while there are any.
const TIMER_PERIOD: Duration = Duration::from_millis(10);

/// Always locked before the card.
static STACK: IrqSpinLock<Option<Box<Stack>>> = IrqSpinLock::new(None);

/// Sets up the stack. Until then, [`with`] returns `None`.
#[inline(never)]
pub fn init() {
    let secret = match (cpu::random(), cpu::random()) {
        (Some(low), Some(high)) => [low, high],
        _ => {
            println!("network: no random numbers in this cpu, so tcp connections can be forged");
            [cpu::rdtsc(), 0]
        }
    };
    *STACK.lock() = Some(Box::new(Stack::new(CONFIG, secret)));
}

/// Runs `f` with the stack, and sends what it queued.
pub fn with<R>(f: impl FnOnce(&mut Stack) -> R) -> Option<R> {
    let mut guard = STACK.lock();
    let stack = guard.as_mut()?;
    let result = f(stack);
    // A failed send is like a frame lost on the way: TCP sends it again.
    e1000::with(|card| {
        let _ = stack.send_pending(time::uptime(), card);
    });
    Some(result)
}

/// The network task. Sleeps until frames arrive or a timer may have ended.
#[cfg_attr(
    feature = "selftest",
    expect(dead_code, reason = "the suite reads the card")
)]
pub extern "C" fn network(_: u64) {
    let mut buf = [0; MAX_FRAME];
    loop {
        while handle_frame(&mut buf) {}
        // Also sends the acknowledgments of those frames.
        let is_idle = with(|stack| stack.is_idle()).unwrap_or(true);
        // Whoever waits for a socket checks it again.
        sched::wake_all();

        let deadline = if is_idle {
            Duration::MAX
        } else {
            time::uptime() + TIMER_PERIOD
        };
        sched::wait_until_deadline(deadline, || e1000::take_frames_waiting().then_some(()));
    }
}

/// Handles one frame. Returns whether there was one. The locks are held for one
/// frame at a time, because interrupts are off meanwhile.
fn handle_frame(buf: &mut [u8; MAX_FRAME]) -> bool {
    let Some(len) = e1000::with(|card| card.receive(buf)).flatten() else {
        return false;
    };
    if let Some(frame) = EthernetFrame::parse(&buf[..len])
        && let Some(stack) = STACK.lock().as_mut()
    {
        e1000::with(|card| {
            // As in `with`. What is not TCP is asked again by the peer.
            let _ = stack.handle(&frame, time::uptime(), card);
        });
    }
    true
}
