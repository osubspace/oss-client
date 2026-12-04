//! The time the game runs on: the wall clock, unless the frame benchmark has fixed it.
//!
//! The game reads "now" in three places that decide what a frame shows: the frame
//! step in `Sandbox::update`, a replay's playback position, and the clock above the
//! radar. `--bench` (see [`crate::bench`]) drives frames at a fixed pace through
//! the very same code, and fixes this clock to that pace, so that the frame at a
//! given point in a recording is the same picture on every run and on every build.
//! That is what lets a change to the drawing code be checked pixel for pixel.
//!
//! Outside the benchmark nothing fixes it, and [`now`] is `Instant::now()`.

use std::cell::Cell;
use std::time::Instant;

thread_local! {
    static FIXED: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The current instant: the fixed one while the benchmark runs, else the wall clock.
pub(crate) fn now() -> Instant {
    FIXED.with(Cell::get).unwrap_or_else(Instant::now)
}

/// Fixes the clock at `at`, or with `None` hands it back to the wall clock.
pub(crate) fn fix(at: Option<Instant>) {
    FIXED.with(|f| f.set(at));
}

/// The local hour and minute for the clock above the radar.
///
/// Fixed at noon while the clock is fixed, so a benchmark frame does not change
/// with the time of day it was drawn at.
pub(crate) fn local_hour_minute() -> (i8, i8) {
    if FIXED.with(Cell::get).is_some() {
        return (12, 0);
    }
    let now = jiff::Zoned::now();
    (now.hour(), now.minute())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_fixed_clock_stays_put_and_is_handed_back() {
        let at = Instant::now() + Duration::from_secs(3600);
        fix(Some(at));
        assert_eq!(now(), at);
        assert_eq!(now(), at, "and does not move by itself");
        assert_eq!(local_hour_minute(), (12, 0));
        fix(None);
        assert!(now() < at, "back on the wall clock");
    }
}
