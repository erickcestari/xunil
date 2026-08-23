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

    fn encode(&self, color: Color) -> u32 {
        self.info.encode(color.0, color.1, color.2)
    }

    fn pixels(&mut self) -> &mut [u32] {
        // The framebuffer is 32 bpp and the bootloader guarantees a linear
        // mapping, so a u32 slice is the natural view of it.
        let len = (self.info.stride as usize) * (self.info.height as usize);
        unsafe { core::slice::from_raw_parts_mut(self.info.address as *mut u32, len) }
    }

    pub fn clear(&mut self) {
        let background = self.encode(self.background);
        self.pixels().fill(background);
        self.column = 0;
        self.row = 0;
    }

    fn scroll(&mut self) {
        let stride = self.info.stride as usize;
        let line = stride * GLYPH_HEIGHT;
        let used = stride * self.rows * GLYPH_HEIGHT;
        let background = self.encode(self.background);

        let pixels = self.pixels();
        pixels.copy_within(line..used, 0);
        pixels[used - line..used].fill(background);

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

        let pixels = self.pixels();
        for (dy, bits) in rows.iter().enumerate() {
            let start = (y + dy) * stride + x;
            for dx in 0..GLYPH_WIDTH {
                // Bit 7 is the leftmost pixel.
                let lit = bits & (0x80 >> dx) != 0;
                pixels[start + dx] = if lit { foreground } else { background };
            }
        }
    }

    pub fn write_byte(&mut self, byte: u8) {
        match byte {
            b'\n' => self.newline(),
            b'\r' => self.column = 0,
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
