//! A text console on the linear framebuffer the bootloader handed over.
//!
//! Fixed 8x16 cells, no attributes beyond a foreground colour, scrolling by
//! memmove. That is all Phase 0 needs, and every line of it is code the kernel
//! keeps using once real drivers arrive.

use xnuil_boot_info::FramebufferInfo;

use super::font::{self, GLYPH_HEIGHT, GLYPH_WIDTH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Color(pub u8, pub u8, pub u8);

impl Color {
    pub const BLACK: Self = Self(0x0a, 0x0a, 0x0f);
    pub const WHITE: Self = Self(0xd0, 0xd4, 0xdc);
    pub const CYAN: Self = Self(0x56, 0xc8, 0xd8);
    pub const RED: Self = Self(0xe0, 0x50, 0x50);
    pub const YELLOW: Self = Self(0xd8, 0xb0, 0x50);
}

pub struct Framebuffer {
    info: FramebufferInfo,
    /// A copy of the screen in ordinary RAM, once there is a heap to put one
    /// in. See [`attach_back_buffer`](Self::attach_back_buffer).
    back: Option<&'static mut [u32]>,
    columns: usize,
    rows: usize,
    column: usize,
    row: usize,
    foreground: Color,
    background: Color,
}

impl Framebuffer {
    /// # Safety
    /// `info.address` must be a mapped, writable address covering `info.size`
    /// bytes, and must remain so for the lifetime of the returned value.
    pub unsafe fn new(info: FramebufferInfo) -> Self {
        let columns = info.width as usize / GLYPH_WIDTH;
        let rows = info.height as usize / GLYPH_HEIGHT;
        let mut fb = Self {
            info,
            back: None,
            columns,
            rows,
            column: 0,
            row: 0,
            foreground: Color::WHITE,
            background: Color::BLACK,
        };
        fb.clear();
        fb
    }

    pub fn set_foreground(&mut self, color: Color) {
        self.foreground = color;
    }

    pub const fn dimensions(&self) -> (usize, usize) {
        (self.columns, self.rows)
    }

    /// Where the next glyph will go, as `(column, row)`.
    ///
    /// Behind the test feature: nothing the shell does needs to know where the
    /// cursor is -- the editor tracks its own position and the primitives move
    /// relative to it. What needs it is the case that checks they moved.
    ///
    /// The counterpart to [`dimensions`](Self::dimensions), which answers about
    /// the screen rather than the position. Nothing outside this file could ask
    /// until now -- both fields are private, so the cursor was not merely
    /// unexposed, it was unrepresentable.
    #[cfg(feature = "selftest")]
    pub const fn cursor(&self) -> (usize, usize) {
        (self.column, self.row)
    }

    /// Erase the cell before the cursor and leave the cursor on it.
    ///
    /// Not "draw a space", which is what `print!(" ")` would do: that advances,
    /// and a line editor needs the cursor to stay where the character was so the
    /// next one lands there.
    ///
    /// Wraps to the end of the previous row rather than stopping at column
    /// zero, because a line long enough to wrap is exactly when backspacing over
    /// the wrap point happens, and stopping there would strand the cursor while
    /// the buffer kept shrinking.
    pub fn backspace(&mut self) {
        if !self.move_left() {
            return;
        }
        // `draw_glyph` paints every pixel of the cell, background included, so
        // a space is a full erase rather than an overlay -- and it writes
        // through to the back buffer, which is the part that must not be lost.
        self.draw_glyph(b' ');
    }

    /// Step the cursor back one cell, erasing nothing.
    ///
    /// Returns whether it moved: at the top-left there is nowhere to go, and a
    /// caller about to erase needs to know it should not.
    ///
    /// Wraps to the end of the previous row rather than stopping at column
    /// zero, because a line long enough to wrap is exactly when backspacing over
    /// the wrap point happens, and stopping there would strand the cursor while
    /// the buffer kept shrinking.
    pub fn move_left(&mut self) -> bool {
        if self.column > 0 {
            self.column -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.column = self.columns - 1;
        } else {
            return false;
        }
        true
    }

    fn encode(&self, color: Color) -> u32 {
        self.info.encode(color.0, color.1, color.2)
    }

    /// How many `u32`s the screen is.
    pub const fn len(&self) -> usize {
        (self.info.stride as usize) * (self.info.height as usize)
    }

    /// The framebuffer itself.
    ///
    /// `&'static mut` from a fixed address rather than borrowed from `self`,
    /// which is the same honesty `PageTable::at` already applies to page
    /// tables: this is MMIO reached through a constant, and pretending it is
    /// owned by the struct only makes `scroll` unable to hold it and the back
    /// buffer at the same time.
    fn front(&self) -> &'static mut [u32] {
        unsafe { core::slice::from_raw_parts_mut(self.info.address as *mut u32, self.len()) }
    }

    /// What is on screen right now, for priming a back buffer from.
    pub fn front_snapshot(&self) -> &'static [u32] {
        self.front()
    }

    /// Give the console somewhere in RAM to keep a copy of the screen.
    ///
    /// `storage` arrives already holding what is on screen. It has to: this is
    /// called once the heap exists, which is forty lines into the boot report,
    /// and a buffer that started blank would have the first `scroll` blit
    /// background over everything printed so far. Nothing would fault; the
    /// output would simply vanish the first time it exceeded one screen, which
    /// is exactly when nobody is watching.
    ///
    /// The storage is leaked rather than owned, and that is deliberate. The
    /// fault reporter calls `console::disable_framebuffer` when it discovers it
    /// faulted while reporting a fault -- which includes faulting inside the
    /// allocator, with the heap lock held. Dropping a `Vec` there would take
    /// that lock again and hang, and a hang on the panic path is silence.
    pub fn attach_back_buffer(&mut self, storage: &'static mut [u32]) {
        debug_assert_eq!(storage.len(), self.len());
        self.back = Some(storage);
    }

    /// Does the RAM copy still agree with the screen?
    ///
    /// `None` when there is no back buffer. This is the only way to check the
    /// write-through actually writes through: every path that touches pixels
    /// has to touch both, and one that forgets shows up as a screen that
    /// slowly diverges from what the kernel thinks it drew -- invisible until
    /// the next scroll blits the stale copy over the real thing.
    pub fn back_buffer_agrees(&self) -> Option<bool> {
        let back = self.back.as_deref()?;
        Some(back == self.front_snapshot())
    }

    pub fn clear(&mut self) {
        let background = self.encode(self.background);
        if let Some(back) = self.back.as_deref_mut() {
            back.fill(background);
        }
        self.front().fill(background);
        self.column = 0;
        self.row = 0;
    }

    /// Move the screen up one line.
    ///
    /// With a back buffer this is a copy within RAM and then one sequential
    /// write out. Without one it is a `copy_within` *on the framebuffer*, which
    /// reads every pixel back over the bus -- and on real hardware the
    /// framebuffer is a PCIe BAR, where reads are the expensive direction.
    fn scroll(&mut self) {
        let stride = self.info.stride as usize;
        let line = stride * GLYPH_HEIGHT;
        let used = stride * self.rows * GLYPH_HEIGHT;
        let background = self.encode(self.background);

        // `front()` is taken before the back buffer is borrowed: it does not
        // come from `self`, so the two do not alias as far as anything but the
        // borrow checker is concerned.
        let pixels = self.front();
        match self.back.as_deref_mut() {
            Some(back) => {
                back.copy_within(line..used, 0);
                back[used - line..used].fill(background);
                // Only the rows that hold text. The remainder below the last
                // full row never changes, so blitting it would be bus traffic
                // for nothing.
                pixels[..used].copy_from_slice(&back[..used]);
            }
            None => {
                pixels.copy_within(line..used, 0);
                pixels[used - line..used].fill(background);
            }
        }

        self.row = self.rows - 1;
    }

    fn newline(&mut self) {
        self.column = 0;
        self.row += 1;
        if self.row >= self.rows {
            self.scroll();
        }
    }

    fn draw_glyph(&mut self, ch: u8) {
        let rows = font::glyph(ch);
        let stride = self.info.stride as usize;
        let x = self.column * GLYPH_WIDTH;
        let y = self.row * GLYPH_HEIGHT;
        let foreground = self.encode(self.foreground);
        let background = self.encode(self.background);

        // Write-through: the glyph lands in RAM *and* on screen, so everything
        // printed is visible immediately. Keeping the back buffer authoritative
        // and flushing later would be fewer stores and would lose whatever had
        // not been flushed when the machine died -- and this console is the
        // debugger.
        let pixels = self.front();
        let mut back = self.back.as_deref_mut();
        for (dy, bits) in rows.iter().enumerate() {
            let start = (y + dy) * stride + x;
            for dx in 0..GLYPH_WIDTH {
                // Bit 7 is the leftmost pixel.
                let lit = bits & (0x80 >> dx) != 0;
                let colour = if lit { foreground } else { background };
                pixels[start + dx] = colour;
                if let Some(back) = back.as_deref_mut() {
                    back[start + dx] = colour;
                }
            }
        }
    }

    pub fn write_byte(&mut self, byte: u8) {
        match byte {
            b'\n' => self.newline(),
            b'\r' => self.column = 0,
            // Until phase 9 this fell into the catch-all below, drew the
            // replacement box glyph, and moved the cursor *forward* -- while the
            // same byte on the serial half of the console reached a terminal
            // that did the right thing. One console disagreeing with itself
            // about one byte is a thing to fix rather than to route around.
            0x08 => self.backspace(),
            b'\t' => {
                let next = (self.column + 8) & !7;
                while self.column < next.min(self.columns) {
                    self.draw_glyph(b' ');
                    self.column += 1;
                }
                if self.column >= self.columns {
                    self.newline();
                }
            }
            byte => {
                if self.column >= self.columns {
                    self.newline();
                }
                self.draw_glyph(byte);
                self.column += 1;
            }
        }
    }

    pub fn write_str(&mut self, s: &str) {
        for byte in s.bytes() {
            self.write_byte(byte);
        }
    }
}
