//! A key, as a terminal would describe it.

/// What the keyboard produced, with the modifiers already applied.
///
/// `Char` carries shift and caps folded into the character and Ctrl folded to
/// the control code it produces, so an editor can be written without knowing
/// that modifiers exist. Everything a character cannot express gets a name --
/// which is the whole reason this is not a `u8`, because Backspace and Left have
/// to be different from the bytes they are not.
///
/// It lives here rather than beside the decoder that produces it because both
/// shells consume it and only one of them is in the kernel. The decoder
/// re-exports it, so the two cannot drift.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    Function(u8),
}

impl Key {
    /// Pack into a `u32` so a syscall can carry one.
    ///
    /// A tag byte and a payload rather than anything clever: ring 3 has to get
    /// keys across a register, and the alternative -- encoding named keys as the
    /// escape sequences a terminal would send -- means the program parses back
    /// out what the kernel had already decoded.
    pub const fn encode(self) -> u32 {
        match self {
            Self::Char(c) => (1 << 24) | (c as u32 & 0x00ff_ffff),
            Self::Enter => 2 << 24,
            Self::Backspace => 3 << 24,
            Self::Tab => 4 << 24,
            Self::Escape => 5 << 24,
            Self::Up => 6 << 24,
            Self::Down => 7 << 24,
            Self::Left => 8 << 24,
            Self::Right => 9 << 24,
            Self::Home => 10 << 24,
            Self::End => 11 << 24,
            Self::PageUp => 12 << 24,
            Self::PageDown => 13 << 24,
            Self::Insert => 14 << 24,
            Self::Delete => 15 << 24,
            Self::Function(n) => (16 << 24) | n as u32,
        }
    }

    /// The inverse. `None` for a word this kernel did not write.
    pub const fn decode(word: u32) -> Option<Self> {
        let payload = word & 0x00ff_ffff;
        Some(match word >> 24 {
            1 => match char::from_u32(payload) {
                Some(c) => Self::Char(c),
                None => return None,
            },
            2 => Self::Enter,
            3 => Self::Backspace,
            4 => Self::Tab,
            5 => Self::Escape,
            6 => Self::Up,
            7 => Self::Down,
            8 => Self::Left,
            9 => Self::Right,
            10 => Self::Home,
            11 => Self::End,
            12 => Self::PageUp,
            13 => Self::PageDown,
            14 => Self::Insert,
            15 => Self::Delete,
            16 => Self::Function(payload as u8),
            _ => return None,
        })
    }
}
