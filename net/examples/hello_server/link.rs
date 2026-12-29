use std::hash::{BuildHasher, RandomState};
use std::time::Instant;

use xnuil_net::{Device, EthernetFrame, MAX_FRAME, TransmitError};

/// Logs every frame that goes through a device, and can lose some of them in
/// both directions, like a bad network.
pub struct Link<D> {
    device: D,
    loss_percent: u64,
    start: Instant,
}

impl<D> Link<D> {
    /// The log shows the time since `start`.
    pub fn new(device: D, loss_percent: u64, start: Instant) -> Self {
        Self {
            device,
            loss_percent,
            start,
        }
    }

    /// Logs a frame, and returns whether to lose it.
    fn log(&self, direction: &str, bytes: &[u8]) -> bool {
        // Every `RandomState` has different keys, so this is a random number.
        let lost = RandomState::new().hash_one(()) % 100 < self.loss_percent;
        let time = self.start.elapsed().as_secs_f64();
        let note = if lost { "LOST  " } else { "" };
        match EthernetFrame::parse(bytes) {
            Some(frame) => println!("{time:9.3}  {direction:3}  {note}{frame}"),
            None => println!(
                "{time:9.3}  {direction:3}  {note}{} bytes, too short for an Ethernet header",
                bytes.len()
            ),
        }
        lost
    }
}

impl<D: Device> Device for Link<D> {
    fn mac(&self) -> [u8; 6] {
        self.device.mac()
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), TransmitError> {
        if self.log("out", frame) {
            return Ok(());
        }
        self.device.transmit(frame)
    }

    fn receive(&mut self, buf: &mut [u8; MAX_FRAME]) -> Option<usize> {
        let len = self.device.receive(buf)?;
        let lost = self.log("in", &buf[..len]);
        (!lost).then_some(len)
    }
}
