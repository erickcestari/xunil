//! The commands, and what running one does.

use crate::host::{Exit, Host, PeekError};
use crate::parse::{parse_number, split_argv};

/// What the shell should do next.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// Print another prompt.
    Continue,
    /// This shell is finished; something else owns the console now.
    Done,
}

/// One row of `help`, and the table the dispatcher matches against.
///
/// A table rather than a match with the text inlined, so `help` cannot drift
/// from what actually runs -- the commonest way for a shell's help to be wrong
/// is for it to be written twice.
pub const HELP: &[(&str, &str)] = &[
    ("help", "list the commands"),
    ("mem", "frames, heap and page tables"),
    ("ps", "tasks and what they are doing"),
    ("uptime", "how long since the clock started"),
    ("clear", "blank the screen"),
    ("echo", "print the arguments"),
    ("peek", "read eight bytes at an address"),
    ("run", "run a program from the initramfs"),
    ("ring3", "hand the console to the ring-3 shell"),
    ("shutdown", "turn the machine off"),
];

/// Run one line.
pub fn run<H: Host>(line: &str, host: &mut H) -> Outcome {
    let args = split_argv(line);
    let Some(command) = args.command() else {
        return Outcome::Continue;
    };

    match command {
        "help" => help(host),
        "mem" => mem(host),
        "ps" => ps(host),
        "uptime" => uptime(host),
        "clear" => host.clear(),
        "echo" => {
            let mut first = true;
            for word in args.rest() {
                let _ = write!(host, "{}{word}", if first { "" } else { " " });
                first = false;
            }
            let _ = host.write_str("\n");
        }
        "peek" => peek(args.arg(0), host),
        "run" => run_program(args.arg(0), host),
        "ring3" => match host.hand_over() {
            Ok(()) => return Outcome::Done,
            Err(why) => {
                let _ = writeln!(host, "ring3: {why}");
            }
        },
        "shutdown" => {
            let why = host.shutdown();
            let _ = writeln!(host, "shutdown: {why}");
        }
        other => {
            let _ = writeln!(host, "{other}: not a command. Try `help`.");
        }
    }
    Outcome::Continue
}

/// `run <name>`, which blocks until the program is gone.
///
/// Blocking here rather than teaching `Outcome` about waiting, because a `run`
/// that returned to the prompt while the program was still going is not what
/// anybody means by running it.
///
/// The no-argument path prints and returns, and that is load-bearing: the
/// self-tests walk `HELP` and run every name in it with no arguments, so a
/// `run` that blocked or fell through to "not a command" would fail a case that
/// has nothing to do with this.
fn run_program<H: Host>(argument: Option<&str>, host: &mut H) {
    let Some(name) = argument else {
        let _ = host.write_str("run: a program, please\n");
        return;
    };

    match host.spawn(name) {
        Ok(Exit::Code(0)) => {}
        Ok(Exit::Code(code)) => {
            let _ = writeln!(host, "{name}: exit {code}");
        }
        Ok(Exit::Fault) => {
            let _ = writeln!(host, "{name}: killed by a fault");
        }
        Err(why) => {
            let _ = writeln!(host, "{name}: {why}");
        }
    }
}

fn help<H: Host>(host: &mut H) {
    let _ = writeln!(host, "xsh, running in {}", host.where_am_i());
    for (name, description) in HELP {
        let _ = writeln!(host, "  {name:<8} {description}");
    }
}

fn mem<H: Host>(host: &mut H) {
    let Some(info) = host.memory() else {
        let _ = host.write_str("mem: unavailable\n");
        return;
    };
    let used = info.frames_total - info.frames_free;
    let _ = writeln!(
        host,
        "  frames    {} total, {} free, {} used ({})",
        info.frames_total,
        info.frames_free,
        used,
        Size(used * 4096),
    );
    let _ = writeln!(
        host,
        "  heap      {} of {} in use, {} live allocations",
        Size(info.heap_used),
        Size(info.heap_size),
        info.heap_live,
    );
    let _ = writeln!(
        host,
        "  tables    {} page-table frames ({})",
        info.page_tables,
        Size(info.page_tables * 4096),
    );
}

fn ps<H: Host>(host: &mut H) {
    let _ = host.write_str("  id  name      state\n");
    let mut index = 0;
    while let Some(task) = host.task(index) {
        let _ = writeln!(
            host,
            "  {:<3} {:<9} {}",
            task.id,
            task.name(),
            task.state_name(),
        );
        index += 1;
    }
}

fn uptime<H: Host>(host: &mut H) {
    let info = host.clock();
    let _ = writeln!(
        host,
        "  up {}, {} ticks from the {}",
        Elapsed(info.uptime_us),
        info.ticks,
        match info.source {
            1 => "local apic timer",
            2 => "8254 on irq0",
            _ => "nothing",
        },
    );
    // Both numbers, deliberately. They answer different questions, and a tick
    // count standing still while the clock advances is exactly what a missed
    // end-of-interrupt looks like.
}

fn peek<H: Host>(argument: Option<&str>, host: &mut H) {
    let Some(text) = argument else {
        let _ = host.write_str("peek: an address, please\n");
        return;
    };
    let Some(address) = parse_number(text) else {
        let _ = writeln!(host, "peek: {text} is not a number");
        return;
    };

    match host.peek(address) {
        Ok(value) => {
            let _ = write!(host, "  {address:#018x}: {value:#018x}  ");
            // The same eight bytes as characters, because half of what anyone
            // peeks at is a string and reading it out of hex is work a machine
            // should do.
            for shift in 0..8 {
                let byte = (value >> (shift * 8)) as u8;
                let printable = matches!(byte, 0x20..=0x7e);
                let _ = write!(host, "{}", if printable { byte as char } else { '.' });
            }
            let _ = host.write_str("\n");
        }
        Err(why) => {
            let _ = writeln!(
                host,
                "  {address:#018x}: {}",
                match why {
                    PeekError::NonCanonical => "not a canonical address",
                    PeekError::Unmapped => "nothing maps it",
                    PeekError::Refused => "not readable from here",
                }
            );
        }
    }
}

/// Bytes as `N.N unit`, formatted on demand.
///
/// The same shape as the kernel's own `human_size`, and separate from it on
/// purpose: this crate is linked into a ring-3 program that has no business
/// depending on the kernel. Duplicated formatting is not duplicated knowledge.
struct Size(u64);

impl core::fmt::Display for Size {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
        let mut unit = 0;
        let mut scale = 1u64;
        while self.0 / scale >= 1024 && unit < UNITS.len() - 1 {
            scale *= 1024;
            unit += 1;
        }
        if unit == 0 {
            return write!(f, "{} B", self.0);
        }
        let tenths = self.0 * 10 / scale;
        write!(f, "{}.{} {}", tenths / 10, tenths % 10, UNITS[unit])
    }
}

/// Microseconds as `1h 02m 03.4s`, dropping the units that are zero.
struct Elapsed(u64);

impl core::fmt::Display for Elapsed {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let tenths = self.0 / 100_000;
        let (seconds, tenths) = (tenths / 10, tenths % 10);
        let (minutes, seconds) = (seconds / 60, seconds % 60);
        let (hours, minutes) = (minutes / 60, minutes % 60);

        if hours > 0 {
            write!(f, "{hours}h {minutes:02}m {seconds:02}.{tenths}s")
        } else if minutes > 0 {
            write!(f, "{minutes}m {seconds:02}.{tenths}s")
        } else {
            write!(f, "{seconds}.{tenths}s")
        }
    }
}
