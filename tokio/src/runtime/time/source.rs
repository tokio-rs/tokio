use super::MAX_SAFE_TICK;
use crate::time::{Clock, Duration, Instant};

/// A structure which handles conversion from Instants to `u64` timestamps.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TimeSource {
    start_time: Instant,
    /// The length of one tick in nanoseconds: the timer's resolution.
    tick_nanos: u64,
}

impl TimeSource {
    pub(crate) fn new(start_time: Instant, tick_nanos: u32) -> Self {
        Self {
            start_time,
            tick_nanos: u64::from(tick_nanos),
        }
    }

    /// The length of one tick in nanoseconds for a resolution of at most one
    /// second.
    pub(crate) fn tick_nanos(resolution: Duration) -> u32 {
        u32::try_from(resolution.as_nanos())
            .unwrap_or(u32::MAX)
            .max(1)
    }

    pub(crate) fn deadline_to_tick(&self, t: Instant) -> u64 {
        // Round up to the end of a tick
        self.instant_to_tick(t + Duration::from_nanos(self.tick_nanos - 1))
    }

    pub(crate) fn instant_to_tick(&self, t: Instant) -> u64 {
        // round down
        let dur: Duration = t.saturating_duration_since(self.start_time);
        let ticks = if self.tick_nanos == 1_000_000 {
            // The default: as cheap as before the resolution was configurable.
            dur.as_millis().try_into().ok()
        } else {
            // 64-bit nanoseconds hold 584 years; past that, the largest tick.
            dur.as_secs()
                .checked_mul(1_000_000_000)
                .and_then(|nanos| nanos.checked_add(u64::from(dur.subsec_nanos())))
                .map(|nanos| nanos / self.tick_nanos)
        };
        ticks.unwrap_or(MAX_SAFE_TICK).min(MAX_SAFE_TICK)
    }

    pub(crate) fn duration_until_tick(&self, tick: u64, now: Instant) -> Duration {
        self.tick_to_duration(tick)
            .saturating_sub(now.saturating_duration_since(self.start_time))
    }

    pub(crate) fn now(&self, clock: &Clock) -> u64 {
        self.instant_to_tick(clock.now())
    }

    fn tick_to_duration(&self, tick: u64) -> Duration {
        if self.tick_nanos == 1_000_000 {
            return Duration::from_millis(tick);
        }
        let nanos = u128::from(tick) * u128::from(self.tick_nanos);
        let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
        Duration::new(secs, (nanos % 1_000_000_000) as u32)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(super) fn start_time(&self) -> Instant {
        self.start_time
    }
}
