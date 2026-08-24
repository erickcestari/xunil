//! Scancodes in, keys out.
//!
//! # Why this is a task
//!
//! `docs/ROADMAP.md` asks for it: "the handler stays short: push the scancode
//! and get out. Decoding belongs in a task, not in an interrupt." The reason
//! holds up. An interrupt runs on whichever task's stack it landed on, with
//! `IF` clear, and every instruction it spends is an instruction during which
//! the timer cannot be delivered. Modifier bookkeeping and a table lookup are
//! more than that budget is for, and they are not urgent -- a key pressed a
//! millisecond ago is still the key that was pressed.
//!
//! It also puts the decoder's state in one place with one owner. The alternative
//! -- decoding inside `read` -- means the shift key's state belongs to whoever
//! happened to call, which is wrong the moment two things read.
//!
//! # Set 1, because the controller is made to produce it
//!
//! `drivers::ps2` sets the 8042's translate bit rather than inheriting it, so
//! whatever the keyboard is natively speaking arrives here as set 1. The
//! alternative is asking the keyboard to change sets with a command real
//! hardware is entitled to ignore, and a keyboard that ignores it answers in
//! set 2 while this reads set 1 -- which is not a failure, it is wrong letters.
//!
//! Set 1 is a byte per event: the low seven bits identify the key, the top bit
//! means release rather than press, and `0xe0` prefixes the keys that were added
//! after the original 84 and had no codes left.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::drivers::{ps2, serial};
use crate::sched;
use crate::sync::IrqSpinLock;

/// Re-exported from `xnuil-shell`, where both shells can see it.
///
/// It used to be defined here, next to the decoder that produces it. Phase 9
/// moved it, because a ring-3 shell consumes the same enum and cannot link the
/// kernel -- and two definitions of what Backspace is would drift the moment one
/// of them gained a variant.
pub use xnuil_shell::Key;

pub static DECODED: AtomicU64 = AtomicU64::new(0);
pub static KEYS_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Decoded keys, waiting for whoever calls [`read`].
///
/// Deliberately larger than the scancode ring. That one is sized for the gap
/// between an interrupt and the next scheduling round; this one is sized for the
/// gap between a person typing and a program getting round to reading, which is
/// the one that can actually be long.
static KEYS: IrqSpinLock<KeyRing> = IrqSpinLock::new(KeyRing::new());

const KEY_SLOTS: usize = 64;

struct KeyRing {
    slots: [Option<Key>; KEY_SLOTS],
    head: usize,
    len: usize,
}

impl KeyRing {
    const fn new() -> Self {
        Self {
            slots: [None; KEY_SLOTS],
            head: 0,
            len: 0,
        }
    }

    fn push(&mut self, key: Key) -> bool {
        if self.len == KEY_SLOTS {
            return false;
        }
        self.slots[(self.head + self.len) % KEY_SLOTS] = Some(key);
        self.len += 1;
        true
    }

    fn pop(&mut self) -> Option<Key> {
        if self.len == 0 {
            return None;
        }
        let key = self.slots[self.head].take();
        self.head = (self.head + 1) % KEY_SLOTS;
        self.len -= 1;
        key
    }
}

/// Wait for a key.
///
/// Blocks, in the real sense: the task is taken off the run queue and costs
/// nothing until a scancode arrives. See `sched::wait_until` for why the window
/// around that is the interesting part.
pub fn read() -> Key {
    sched::wait_until(|| KEYS.lock().pop())
}

/// How many keys are waiting to be read.
pub fn pending() -> usize {
    KEYS.lock().len
}

/// Hand a decoded key to whoever is reading.
///
/// Two producers now, and the consumer cannot tell them apart -- which is the
/// point. A key is a key whether somebody pressed it on the PS/2 keyboard or
/// sent it down the serial line, and `read` has never had to care.
pub fn push(key: Key) {
    DECODED.fetch_add(1, Ordering::Relaxed);
    if !KEYS.lock().push(key) {
        KEYS_DROPPED.fetch_add(1, Ordering::Relaxed);
    }
    sched::wake_all();
}

/// What a terminal sends, turned into the same keys a keyboard produces.
///
/// A terminal speaks bytes and escape sequences where the 8042 speaks scancodes,
/// so this is a second decoder rather than a second caller of the first one.
/// What they have in common is the enum they produce, which is why `Key` moved
/// into the shared crate in phase 9.
///
/// Three states, because that is how many an ANSI sequence needs: an ordinary
/// byte, one that followed `ESC`, and one that followed `ESC [`. Anything
/// unrecognised drops back to the start rather than being echoed, since a
/// half-understood escape printed literally is worse than a keystroke lost.
#[derive(Default)]
pub struct Terminal {
    state: TerminalState,
    /// Digits gathered between `[` and the final byte, for `ESC [ 3 ~`.
    parameter: u8,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TerminalState {
    #[default]
    Ground,
    Escape,
    Bracket,
}

impl Terminal {
    pub const fn new() -> Self {
        Self {
            state: TerminalState::Ground,
            parameter: 0,
        }
    }

    /// Feed one byte. `Some` when it completed a key.
    pub fn feed(&mut self, byte: u8) -> Option<Key> {
        match self.state {
            TerminalState::Ground => self.ground(byte),
            TerminalState::Escape => {
                self.state = TerminalState::Ground;
                match byte {
                    b'[' | b'O' => {
                        // `O` rather than `[` is what a terminal in application
                        // mode sends for the arrows and Home/End. Same keys.
                        self.state = TerminalState::Bracket;
                        self.parameter = 0;
                        None
                    }
                    // `ESC` then anything else is Alt-that, which nothing here
                    // does anything with. The Escape is what was meant.
                    _ => Some(Key::Escape),
                }
            }
            TerminalState::Bracket => {
                if byte.is_ascii_digit() {
                    self.parameter = self.parameter.saturating_mul(10) + (byte - b'0');
                    return None;
                }
                self.state = TerminalState::Ground;
                match byte {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    b'~' => match self.parameter {
                        1 | 7 => Some(Key::Home),
                        2 => Some(Key::Insert),
                        3 => Some(Key::Delete),
                        4 | 8 => Some(Key::End),
                        5 => Some(Key::PageUp),
                        6 => Some(Key::PageDown),
                        _ => None,
                    },
                    _ => None,
                }
            }
        }
    }

    fn ground(&mut self, byte: u8) -> Option<Key> {
        Some(match byte {
            0x1b => {
                self.state = TerminalState::Escape;
                return None;
            }
            // Both, because which one a terminal sends for the Backspace key is
            // a setting rather than a standard, and getting it wrong means the
            // key does nothing.
            0x08 | 0x7f => Key::Backspace,
            b'\r' | b'\n' => Key::Enter,
            b'\t' => Key::Tab,
            // Everything else passes through as a character, control codes
            // included -- which is exactly what the editor wants: it matches on
            // `Char('\x01')` for Ctrl-A and the rest, so the chords need no
            // mapping at all.
            byte => Key::Char(byte as char),
        })
    }
}

/// The serial decoder task.
pub extern "C" fn terminal(_: u64) {
    let mut state = Terminal::new();
    loop {
        let byte = sched::wait_until(serial::take_byte);
        if let Some(key) = state.feed(byte) {
            push(key);
        }
    }
}

/// The decoder task: sleep, decode what arrived, sleep again.
pub extern "C" fn decoder(_: u64) {
    let mut state = Decoder::new();
    loop {
        let scancode = sched::wait_until(ps2::take_scancode);
        if let Some(key) = state.feed(scancode) {
            push(key);
        }
    }
}

/// Everything the decoder remembers between bytes.
pub struct Decoder {
    /// The previous byte was `0xe0`, so this one names an extended key.
    extended: bool,
    shift: bool,
    ctrl: bool,
    alt: bool,
    caps: bool,
}

/// Set 1: the top bit distinguishes release from press.
const BREAK: u8 = 0x80;
const EXTENDED_PREFIX: u8 = 0xe0;

impl Decoder {
    pub const fn new() -> Self {
        Self {
            extended: false,
            shift: false,
            ctrl: false,
            alt: false,
            caps: false,
        }
    }

    /// Feed one scancode. `Some` when it completed a key press.
    ///
    /// Releases return `None` even though they update state, which is the whole
    /// of modifier tracking: shift going down is not a key, and shift coming
    /// back up is not a key either, but both change what the next one means.
    pub fn feed(&mut self, code: u8) -> Option<Key> {
        if code == EXTENDED_PREFIX {
            self.extended = true;
            return None;
        }

        let extended = core::mem::take(&mut self.extended);
        let pressed = code & BREAK == 0;
        let code = code & !BREAK;

        // Modifiers first: they are the codes whose release matters.
        match (extended, code) {
            (_, 0x2a) | (_, 0x36) => {
                self.shift = pressed;
                return None;
            }
            (_, 0x1d) => {
                self.ctrl = pressed;
                return None;
            }
            (_, 0x38) => {
                self.alt = pressed;
                return None;
            }
            // Caps lock is a latch rather than a level: it toggles on the press
            // and ignores the release, which is why it cannot share the code
            // above however similar it looks.
            (_, 0x3a) => {
                if pressed {
                    self.caps = !self.caps;
                }
                return None;
            }
            _ => {}
        }

        if !pressed {
            return None;
        }
        if extended {
            return self.extended_key(code);
        }
        self.plain_key(code)
    }

    fn extended_key(&self, code: u8) -> Option<Key> {
        Some(match code {
            0x48 => Key::Up,
            0x50 => Key::Down,
            0x4b => Key::Left,
            0x4d => Key::Right,
            0x47 => Key::Home,
            0x4f => Key::End,
            0x49 => Key::PageUp,
            0x51 => Key::PageDown,
            0x52 => Key::Insert,
            0x53 => Key::Delete,
            // The keypad's Enter and the right Alt/Ctrl share codes with keys
            // already handled above; `0x1c` here is the numeric-pad Enter.
            0x1c => Key::Enter,
            _ => return None,
        })
    }

    fn plain_key(&self, code: u8) -> Option<Key> {
        match code {
            0x1c => return Some(Key::Enter),
            0x0e => return Some(Key::Backspace),
            0x0f => return Some(Key::Tab),
            0x01 => return Some(Key::Escape),
            0x3b..=0x44 => return Some(Key::Function(code - 0x3b + 1)),
            0x57 => return Some(Key::Function(11)),
            0x58 => return Some(Key::Function(12)),
            _ => {}
        }

        let base = *UNSHIFTED.get(code as usize)?;
        if base == '\0' {
            return None;
        }

        // Caps lock affects letters and nothing else, which is why it is not
        // simply another shift. Shift *inverts* it rather than overriding it, so
        // shift with caps on gives lowercase, as every terminal does.
        let shifted = if base.is_ascii_alphabetic() {
            self.shift != self.caps
        } else {
            self.shift
        };

        let character = if shifted {
            *SHIFTED.get(code as usize)?
        } else {
            base
        };

        if self.ctrl {
            // Ctrl-A is 1, Ctrl-Z is 26, and the handful below and above that
            // range are what a terminal produces for the same chords.
            return match character.to_ascii_uppercase() {
                letter @ 'A'..='Z' => Some(Key::Char((letter as u8 - b'A' + 1) as char)),
                '[' => Some(Key::Char('\x1b')),
                '\\' => Some(Key::Char('\x1c')),
                ']' => Some(Key::Char('\x1d')),
                _ => None,
            };
        }

        // Alt is tracked so a shell can see it and currently changes nothing;
        // reporting the unmodified character is better than swallowing it.
        let _ = self.alt;
        Some(Key::Char(character))
    }
}

/// Scancode set 1, unshifted, indexed by code. `\0` means "not a character".
///
/// A table rather than a match because it is data: 128 entries, half of them
/// holes, and the shifted table has to line up with it index for index. Two
/// matches that must agree are two things to get out of step.
static UNSHIFTED: [char; 0x40] = [
    '\0', '\0', '1', '2', '3', '4', '5', '6', // 0x00
    '7', '8', '9', '0', '-', '=', '\0', '\0', // 0x08
    'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', // 0x10
    'o', 'p', '[', ']', '\0', '\0', 'a', 's', // 0x18
    'd', 'f', 'g', 'h', 'j', 'k', 'l', ';', // 0x20
    '\'', '`', '\0', '\\', 'z', 'x', 'c', 'v', // 0x28
    'b', 'n', 'm', ',', '.', '/', '\0', '*', // 0x30
    '\0', ' ', '\0', '\0', '\0', '\0', '\0', '\0', // 0x38
];

static SHIFTED: [char; 0x40] = [
    '\0', '\0', '!', '@', '#', '$', '%', '^', // 0x00
    '&', '*', '(', ')', '_', '+', '\0', '\0', // 0x08
    'Q', 'W', 'E', 'R', 'T', 'Y', 'U', 'I', // 0x10
    'O', 'P', '{', '}', '\0', '\0', 'A', 'S', // 0x18
    'D', 'F', 'G', 'H', 'J', 'K', 'L', ':', // 0x20
    '"', '~', '\0', '|', 'Z', 'X', 'C', 'V', // 0x28
    'B', 'N', 'M', '<', '>', '?', '\0', '*', // 0x30
    '\0', ' ', '\0', '\0', '\0', '\0', '\0', '\0', // 0x38
];

const _: () = assert!(UNSHIFTED.len() == SHIFTED.len());
