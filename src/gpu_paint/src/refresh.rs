//! The display's refresh, reported by the platform and by mpv.
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::Duration;

mod subscribers;
use parking_lot::Mutex;
use subscribers::Subscribers;
pub use subscribers::Subscription;

/// Nanoseconds per second, times millihertz per hertz: the numerator
/// `period` divides by a rate in millihertz.
const NANOS_PER_SECOND_MILLIHERTZ: u128 = 1_000_000_000_000;

/// Millihertz per hertz.
const MILLIHERTZ_PER_HERTZ: f64 = 1000.0;

/// A display's refresh rate, exact in millihertz — the unit
/// `wl_output.mode` reports and the finer of the two units a source uses.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefreshRate(NonZeroU64);

impl RefreshRate {
    /// `hz` in millihertz, integer round-half-up.
    ///
    /// `None` when `hz` is not finite or not greater than zero, and when the
    /// period it names is under one nanosecond.
    #[must_use]
    pub fn from_hz(hz: f64) -> Option<Self> {
        if !hz.is_finite() || hz <= 0.0 {
            return None;
        }
        // `round` is half away from zero, which is half up for a positive `hz`.
        let millihertz = (hz * MILLIHERTZ_PER_HERTZ).round() as u128;
        Self::from_millihertz_u128(millihertz)
    }

    /// `None` for a rate at or below zero.
    #[must_use]
    pub fn from_millihertz(mhz: i32) -> Option<Self> {
        Self::from_millihertz_u128(u128::try_from(mhz).ok()?)
    }

    fn from_millihertz_u128(mhz: u128) -> Option<Self> {
        if mhz > NANOS_PER_SECOND_MILLIHERTZ {
            return None;
        }
        NonZeroU64::new(u64::try_from(mhz).ok()?).map(RefreshRate)
    }

    /// This rate in exact millihertz.
    #[must_use]
    pub const fn millihertz(self) -> u64 {
        self.0.get()
    }

    /// This rate in hertz.
    #[must_use]
    pub const fn hz(self) -> f64 {
        self.0.get() as f64 / MILLIHERTZ_PER_HERTZ
    }

    /// The frame period this rate names: one second divided by the rate,
    /// integer round-half-up in nanoseconds. The only place a period is
    /// derived from a rate.
    #[must_use]
    pub fn period(self) -> Duration {
        let den = u128::from(self.0.get());
        let nanos = (NANOS_PER_SECOND_MILLIHERTZ * 2 + den) / (den * 2);
        Duration::from_nanos_u128(nanos)
    }
}

/// Where a refresh interval came from. A compositor-reported output mode
/// outranks mpv's report, so a later mpv value never overwrites one the
/// platform gave.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum RefreshSource {
    MpvDisplayFps,
    OutputMode,
}

#[derive(Clone, Copy)]
struct Reported {
    source: RefreshSource,
    rate: RefreshRate,
}

/// The refresh of the display the app is on. Clones share one display.
#[derive(Clone)]
pub struct DisplayRefresh {
    reported: Arc<Mutex<Option<Reported>>>,
    subscribers: Subscribers,
}

impl Default for DisplayRefresh {
    fn default() -> Self {
        Self {
            reported: Arc::default(),
            subscribers: Subscribers::new(),
        }
    }
}

impl DisplayRefresh {
    /// Takes `rate` as the display's refresh, unless a higher-ranked source
    /// reported one before.
    pub fn report(&self, source: RefreshSource, rate: RefreshRate) {
        let previous = {
            let mut reported = self.reported.lock();
            if reported.is_some_and(|held| held.source > source) {
                return;
            }
            reported.replace(Reported { source, rate })
        };
        if previous.map(|held| held.rate.period()) != Some(rate.period()) {
            self.subscribers.notify();
        }
    }

    /// The display's current refresh rate; `None` while no source has reported
    /// one.
    #[must_use]
    pub fn rate(&self) -> Option<RefreshRate> {
        self.reported.lock().map(|held| held.rate)
    }

    /// The time between two refreshes; `None` while no source has reported a
    /// rate.
    #[must_use]
    pub fn interval(&self) -> Option<Duration> {
        self.rate().map(RefreshRate::period)
    }

    /// Calls `on_change` after every report that changed the interval.
    pub fn subscribe(&self, on_change: impl Fn() + Send + Sync + 'static) -> Subscription {
        self.subscribers.subscribe(on_change)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sixty_hertz_and_sixty_thousand_millihertz_name_one_period() {
        assert_eq!(
            RefreshRate::from_hz(60.0).map(RefreshRate::period),
            RefreshRate::from_millihertz(60_000).map(RefreshRate::period)
        );
        assert_eq!(
            RefreshRate::from_hz(60.0).map(RefreshRate::period),
            Some(Duration::from_nanos(16_666_667))
        );
    }

    #[test]
    fn a_rate_whose_period_is_under_a_nanosecond_is_rejected() {
        assert_eq!(RefreshRate::from_hz(1e9 + 1.0), None);
        assert_eq!(RefreshRate::from_hz(0.0), None);
        assert_eq!(RefreshRate::from_hz(f64::NAN), None);
        assert_eq!(RefreshRate::from_millihertz(0), None);
        assert_eq!(RefreshRate::from_millihertz(-1), None);
    }

    #[test]
    fn output_mode_rate_is_readable_and_outranks_mpv() {
        let display = DisplayRefresh::default();
        assert_eq!(display.rate(), None);
        let Some(output) = RefreshRate::from_hz(60.002) else {
            return;
        };
        let Some(mpv) = RefreshRate::from_hz(120.0) else {
            return;
        };
        display.report(RefreshSource::OutputMode, output);
        display.report(RefreshSource::MpvDisplayFps, mpv);
        assert_eq!(display.rate(), Some(output));
        assert!((output.hz() - 60.002).abs() < f64::EPSILON);
    }
}
