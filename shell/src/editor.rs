//! One line, edited in place.

use crate::host::Host;
use crate::key::Key;

/// Longest line the shell will accept.
///
/// Fixed rather than a growing buffer, and the reason is this kernel's: an
/// allocation failure is a panic, not a `Result`, and a line buffer is the one
/// thing a person can grow without limit just by leaning on a key. A full line
/// refuses the next character; it does not take the machine down.
pub const LINE_MAX: usize = 128;

/// How many previous lines Up walks back through.
const HISTORY: usize = 8;

/// A line buffer with a cursor, and the history behind it.
pub struct Editor {
    line: [u8; LINE_MAX],
    len: usize,
    /// Where the next character goes, in bytes from the start.
    cursor: usize,

    history: [[u8; LINE_MAX]; HISTORY],
    history_len: [usize; HISTORY],
    /// How many entries have ever been stored, so the ring knows where it is.
    stored: usize,
    /// How far back Up has walked. Zero means "the line being typed".
    recall: usize,
}

impl Default for Editor {
    fn default() -> Self {
        Self::new()
    }
}

impl Editor {
    pub const fn new() -> Self {
        Self {
            line: [0; LINE_MAX],
            len: 0,
            cursor: 0,
            history: [[0; LINE_MAX]; HISTORY],
            history_len: [0; HISTORY],
            stored: 0,
            recall: 0,
        }
    }

    /// The line as it stands. ASCII only, so this cannot fail in practice.
    pub fn line(&self) -> &str {
        core::str::from_utf8(&self.line[..self.len]).unwrap_or("")
    }

    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Feed one key. `Some` when Enter completed a line.
    ///
    /// The host is where the echo goes, so the editor never assumes a console
    /// and the tests can hand it a buffer.
    pub fn feed<H: Host>(&mut self, key: Key, host: &mut H) -> Option<&str> {
        match key {
            Key::Enter => {
                let _ = host.write_str("\n");
                self.remember();
                self.recall = 0;
                self.cursor = 0;
                let len = core::mem::take(&mut self.len);
                return core::str::from_utf8(&self.line[..len]).ok();
            }

            // Ctrl chords arrive as the control characters a terminal produces,
            // so they are matched here rather than as named keys. The decoder
            // folded them; nothing downstream has to know about modifiers.
            Key::Char('\x01') | Key::Home => self.move_to(0, host),
            Key::Char('\x05') | Key::End => self.move_to(self.len, host),
            Key::Char('\x02') | Key::Left => {
                if self.cursor > 0 {
                    self.move_to(self.cursor - 1, host);
                }
            }
            Key::Char('\x06') | Key::Right => {
                if self.cursor < self.len {
                    self.move_to(self.cursor + 1, host);
                }
            }
            Key::Char('\x0b') => self.kill_to_end(host),
            Key::Char('\x15') => {
                self.move_to(0, host);
                self.kill_to_end(host);
            }
            Key::Char('\x17') => self.kill_word(host),
            Key::Char('\x03') => {
                // Ctrl-C abandons the line without running it, and prints the
                // marker every shell prints so the abandonment is visible.
                let _ = host.write_str("^C\n");
                self.len = 0;
                self.cursor = 0;
                self.recall = 0;
            }

            Key::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.line
                        .copy_within(self.cursor + 1..self.len, self.cursor);
                    self.len -= 1;
                    host.backspace();
                    self.redraw_tail(host);
                }
            }
            Key::Delete => {
                if self.cursor < self.len {
                    self.line
                        .copy_within(self.cursor + 1..self.len, self.cursor);
                    self.len -= 1;
                    self.redraw_tail(host);
                }
            }

            Key::Up => self.recall_by(1, host),
            Key::Down => self.recall_by(-1, host),

            Key::Char(character) => {
                // ASCII only: the font has 95 glyphs and the decoder produces
                // nothing outside them, so anything else is a key this shell
                // has no way to show.
                if character.is_ascii() && !character.is_ascii_control() {
                    self.insert(character as u8, host);
                }
            }

            // Tab, Escape, the function keys and the paging keys have no
            // meaning here yet. Swallowed rather than echoed, because printing
            // `<Tab>` into the middle of a line is worse than doing nothing.
            _ => {}
        }
        None
    }

    fn insert<H: Host>(&mut self, byte: u8, host: &mut H) {
        if self.len == LINE_MAX {
            return;
        }
        self.line
            .copy_within(self.cursor..self.len, self.cursor + 1);
        self.line[self.cursor] = byte;
        self.len += 1;
        self.cursor += 1;

        let _ = host.write_str(as_str(&self.line[self.cursor - 1..self.len]));
        // Everything after the cursor was reprinted, so walk back over it.
        for _ in self.cursor..self.len {
            host.move_left();
        }
    }

    /// Repaint from the cursor to the end, then put the cursor back.
    ///
    /// One trailing space, because the line just got shorter and the cell the
    /// last character used to occupy still has it in.
    fn redraw_tail<H: Host>(&mut self, host: &mut H) {
        let _ = host.write_str(as_str(&self.line[self.cursor..self.len]));
        let _ = host.write_str(" ");
        for _ in self.cursor..=self.len {
            host.move_left();
        }
    }

    fn move_to<H: Host>(&mut self, target: usize, host: &mut H) {
        while self.cursor > target {
            self.cursor -= 1;
            host.move_left();
        }
        if self.cursor < target {
            let _ = host.write_str(as_str(&self.line[self.cursor..target]));
            self.cursor = target;
        }
    }

    fn kill_to_end<H: Host>(&mut self, host: &mut H) {
        if self.cursor == self.len {
            return;
        }
        self.len = self.cursor;
        self.redraw_tail(host);
    }

    fn kill_word<H: Host>(&mut self, host: &mut H) {
        let mut target = self.cursor;
        while target > 0 && self.line[target - 1].is_ascii_whitespace() {
            target -= 1;
        }
        while target > 0 && !self.line[target - 1].is_ascii_whitespace() {
            target -= 1;
        }
        let removed = self.cursor - target;
        if removed == 0 {
            return;
        }
        self.line.copy_within(self.cursor..self.len, target);
        self.len -= removed;
        for _ in 0..removed {
            self.cursor -= 1;
            host.backspace();
        }
        self.redraw_tail(host);
    }

    fn remember(&mut self) {
        if self.len == 0 {
            return;
        }
        // Not the same line twice running: pressing Enter on a repeat is common
        // and filling eight slots with one command makes Up useless.
        if self.stored > 0 {
            let last = (self.stored - 1) % HISTORY;
            if self.history_len[last] == self.len
                && self.history[last][..self.len] == self.line[..self.len]
            {
                return;
            }
        }
        let slot = self.stored % HISTORY;
        self.history[slot][..self.len].copy_from_slice(&self.line[..self.len]);
        self.history_len[slot] = self.len;
        self.stored += 1;
    }

    fn recall_by<H: Host>(&mut self, direction: i32, host: &mut H) {
        let depth = self.stored.min(HISTORY);
        let wanted = self.recall as i32 + direction;
        if wanted < 0 || wanted > depth as i32 {
            return;
        }
        self.recall = wanted as usize;

        self.move_to(0, host);
        let previous = self.len;
        if self.recall == 0 {
            self.len = 0;
        } else {
            let slot = (self.stored - self.recall) % HISTORY;
            self.len = self.history_len[slot];
            let (line, history) = (&mut self.line, &self.history[slot]);
            line[..self.len].copy_from_slice(&history[..self.len]);
        }

        let _ = host.write_str(as_str(&self.line[..self.len]));
        self.cursor = self.len;
        // Blank whatever the old line had that this one does not.
        for _ in self.len..previous {
            let _ = host.write_str(" ");
        }
        for _ in self.len..previous {
            host.move_left();
        }
    }
}

fn as_str(bytes: &[u8]) -> &str {
    core::str::from_utf8(bytes).unwrap_or("")
}
