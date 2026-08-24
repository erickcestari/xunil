//! Turning a line into arguments, and a word into a number.

/// Most arguments a builtin takes. Nothing here takes more than two.
pub const MAX_ARGS: usize = 8;

/// A command line, split.
pub struct Args<'a> {
    words: [&'a str; MAX_ARGS],
    count: usize,
}

impl<'a> Args<'a> {
    pub fn command(&self) -> Option<&'a str> {
        self.words[..self.count].first().copied()
    }

    pub fn arg(&self, index: usize) -> Option<&'a str> {
        self.words[..self.count].get(index + 1).copied()
    }

    pub fn rest(&self) -> &[&'a str] {
        &self.words[1..self.count.max(1)]
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Split on runs of whitespace, discarding anything past [`MAX_ARGS`].
///
/// No quoting and no escapes. A shell that grew them would want a real
/// tokeniser, and this one has nothing to quote: every builtin takes a word or
/// a number.
pub fn split_argv(line: &str) -> Args<'_> {
    let mut words = [""; MAX_ARGS];
    let mut count = 0;
    for word in line.split_ascii_whitespace() {
        if count == MAX_ARGS {
            break;
        }
        words[count] = word;
        count += 1;
    }
    Args { words, count }
}

/// Parse `0x…`, `0b…`, `0o…` or plain decimal.
///
/// `from_str_radix` does the digits; the prefix dispatch is what is ours. Also
/// accepts `_` as a separator, because an address typed by hand is long enough
/// to want one and rejecting it is a surprise rather than a safeguard.
pub fn parse_number(text: &str) -> Option<u64> {
    let text = text.trim();
    let (radix, digits) = match text.as_bytes() {
        [b'0', b'x' | b'X', rest @ ..] => (16, rest),
        [b'0', b'b' | b'B', rest @ ..] => (2, rest),
        [b'0', b'o' | b'O', rest @ ..] => (8, rest),
        rest => (10, rest),
    };
    if digits.is_empty() {
        return None;
    }

    let mut value: u64 = 0;
    let mut seen = false;
    for &byte in digits {
        if byte == b'_' {
            continue;
        }
        let digit = (byte as char).to_digit(radix)?;
        // Checked, because an address typed with one digit too many should say
        // so rather than wrap into a different address that happens to be
        // mapped.
        value = value.checked_mul(radix as u64)?.checked_add(digit as u64)?;
        seen = true;
    }
    seen.then_some(value)
}
