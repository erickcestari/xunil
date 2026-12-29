/// A queue of bytes with a fixed capacity.
#[derive(Clone, Debug)]
pub struct Buffer<const CAPACITY: usize> {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl<const CAPACITY: usize> Buffer<CAPACITY> {
    pub const fn new() -> Self {
        Self {
            bytes: [0; CAPACITY],
            len: 0,
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub const fn free(&self) -> usize {
        CAPACITY - self.len
    }

    /// Adds as many of `bytes` as fit, and returns how many that was.
    pub fn push(&mut self, bytes: &[u8]) -> usize {
        let count = bytes.len().min(self.free());
        self.bytes[self.len..self.len + count].copy_from_slice(&bytes[..count]);
        self.len += count;
        count
    }

    /// Removes the `count` oldest bytes.
    pub fn remove(&mut self, count: usize) {
        assert!(
            count <= self.len,
            "cannot remove {count} bytes from a buffer that holds {}",
            self.len
        );
        self.bytes.copy_within(count..self.len, 0);
        self.len -= count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_order_and_stops_when_full() {
        let mut buffer = Buffer::<4>::new();
        assert_eq!(buffer.push(b"abc"), 3);
        buffer.remove(2);
        assert_eq!(buffer.push(b"defg"), 3);
        assert_eq!(buffer.as_slice(), b"cdef");
        assert_eq!(buffer.free(), 0);
    }
}
