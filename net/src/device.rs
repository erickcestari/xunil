/// Largest frame a device carries: a 14-byte Ethernet header and a 1500-byte
/// payload. The frame check sequence is not included, the hardware handles it.
pub const MAX_FRAME: usize = 1514;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransmitError {
    /// No room to queue the frame now. Trying again later may work.
    Busy,
    /// Longer than [`MAX_FRAME`].
    TooLong,
    /// The device failed, or rejected the frame.
    Failed,
}

/// Something that carries whole Ethernet frames.
pub trait Device {
    /// The address this end of the link answers to.
    fn mac(&self) -> [u8; 6];

    fn transmit(&mut self, frame: &[u8]) -> Result<(), TransmitError>;

    /// Copies the next frame into `buf` and returns its length, or `None` if
    /// none is waiting. Never blocks, because the stack also has timers to run.
    fn receive(&mut self, buf: &mut [u8; MAX_FRAME]) -> Option<usize>;
}
