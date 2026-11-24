//! Noticing that this machine slept.

use std::time::{Duration, Instant, SystemTime};

/// How often [`WakeDetector::woke`] is asked.
pub(crate) const WAKE_CHECK: Duration = Duration::from_secs(2);
/// A shorter gap may be a clock set right, or a busy machine.
const SHORTEST_SLEEP: Duration = Duration::from_secs(10);

/// Compares the two clocks: the monotonic one stands still while the machine sleeps (macOS and
/// Linux), the wall clock goes on.
#[derive(Debug)]
pub(crate) struct WakeDetector {
    instant: Instant,
    wall: SystemTime,
}

impl WakeDetector {
    pub(crate) fn new(instant: Instant, wall: SystemTime) -> Self {
        Self { instant, wall }
    }

    /// Whether the machine slept since the last call (or since [`Self::new`]).
    pub(crate) fn woke(&mut self, instant: Instant, wall: SystemTime) -> bool {
        let awake = instant.saturating_duration_since(self.instant);
        // A wall clock set back has gone no time.
        let passed = wall.duration_since(self.wall).unwrap_or_default();
        *self = Self::new(instant, wall);
        passed.saturating_sub(awake) >= SHORTEST_SLEEP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_sleep_shows_as_wall_time_the_monotonic_clock_did_not_count() {
        let (start, wall) = (Instant::now(), SystemTime::UNIX_EPOCH + 1000 * SECOND);
        let mut detector = WakeDetector::new(start, wall);
        assert!(!detector.woke(start + 2 * SECOND, wall + 2 * SECOND));
        assert!(!detector.woke(start + 60 * SECOND, wall + 60 * SECOND), "late, but awake");
        assert!(!detector.woke(start + 62 * SECOND, wall + 71 * SECOND), "the clock was set");
        assert!(detector.woke(start + 64 * SECOND, wall + 3600 * SECOND));
        assert!(!detector.woke(start + 66 * SECOND, wall + 3602 * SECOND), "told once");
        assert!(!detector.woke(start + 68 * SECOND, wall), "set back");
    }
}
