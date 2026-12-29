use core::time::Duration;

const INITIAL_TIMEOUT: Duration = Duration::from_secs(1);
const MIN_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait for an acknowledgment before sending again (RFC 6298).
#[derive(Clone, Copy, Debug)]
pub struct RttEstimator {
    measured: Option<Measured>,
    timeout: Duration,
}

/// The round-trip time, averaged so that one odd sample changes little.
#[derive(Clone, Copy, Debug)]
struct Measured {
    average: Duration,
    /// How far samples usually are from the average.
    deviation: Duration,
}

impl RttEstimator {
    pub const fn new() -> Self {
        Self {
            measured: None,
            timeout: INITIAL_TIMEOUT,
        }
    }

    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Takes a new round-trip time into account, and undoes [`Self::back_off`].
    pub fn sample(&mut self, rtt: Duration) {
        let measured = match self.measured {
            None => Measured {
                average: rtt,
                deviation: rtt / 2,
            },
            Some(old) => Measured {
                average: (old.average * 7 + rtt) / 8,
                deviation: (old.deviation * 3 + old.average.abs_diff(rtt)) / 4,
            },
        };
        self.measured = Some(measured);
        self.timeout = (measured.average + measured.deviation * 4).clamp(MIN_TIMEOUT, MAX_TIMEOUT);
    }

    /// Doubles the timeout after it expires, in case the network is overloaded.
    pub fn back_off(&mut self) {
        self.timeout = (self.timeout * 2).min(MAX_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn millis(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn follows_the_samples() {
        let mut rtt = RttEstimator::new();
        assert_eq!(rtt.timeout(), millis(1000));
        rtt.sample(millis(800));
        assert_eq!(rtt.timeout(), millis(800 + 4 * 400));
        rtt.sample(millis(1600));
        // Average 900, deviation (3 * 400 + 800) / 4 = 500.
        assert_eq!(rtt.timeout(), millis(900 + 4 * 500));
    }

    #[test]
    fn stays_within_its_limits() {
        let mut rtt = RttEstimator::new();
        rtt.sample(millis(1));
        assert_eq!(rtt.timeout(), MIN_TIMEOUT);
        for _ in 0..10 {
            rtt.back_off();
        }
        assert_eq!(rtt.timeout(), MAX_TIMEOUT);
        rtt.sample(millis(1));
        assert_eq!(rtt.timeout(), MIN_TIMEOUT);
    }
}
