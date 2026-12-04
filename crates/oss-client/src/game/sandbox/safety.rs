//! `Misc:SafetyLimit`: how long a ship may stay in a safe zone, and the yellow
//! `Safety Time Left` line that counts it down.
//!
//! Read from SubSpace 1.35's client, which keeps the count itself; the server takes
//! no part in it. The count starts at the limit when the ship enters a safe tile
//! with no count running, and goes down by the time that passes while it stays on
//! safe tiles. Leaving the safe tiles, or going to spectator mode, sets it back to
//! nothing, so the next visit starts again from the full limit. When it runs out
//! the client leaves the game by itself, with no message, exactly as quitting
//! from a safe tile does. Continuum was seen doing the same: the line in yellow
//! beside the ship, and at zero the player back at the main menu.
//!
//! The limit is in hundredths of a second (the documentation's "90000 = 15
//! mins"); none, zero or less means no limit, no line and no exit.

use oss_sim::toggle;

use super::Sandbox;
use crate::game::view::{Canvas, color};
use crate::gfx::Renderer;

/// The most a single frame takes off the count, in hundredths: SubSpace 1.35
/// clamps the time a frame advances its timers by to half a second, so a long
/// stall does not empty the count at once.
const MOST_PER_FRAME: u32 = 50;

/// One frame of the count. `left` is what remains (hundredths; zero or less is
/// no count running), `limit` the arena's `Misc:SafetyLimit`, `in_ship` false
/// for a spectator, `on_safe` whether the ship is on a safe tile, `elapsed` the
/// hundredths this frame advanced. Returns what remains and whether it ran out
/// in this very frame.
pub(super) fn step(
    left: i32,
    limit: i32,
    in_ship: bool,
    on_safe: bool,
    elapsed: u32,
) -> (i32, bool) {
    if !in_ship || !on_safe {
        return (0, false);
    }
    if left <= 0 {
        // Entering: a limit of zero or less leaves it at nothing, so it never runs.
        return (limit.max(0), false);
    }
    let after = left.saturating_sub(elapsed.min(MOST_PER_FRAME) as i32);
    (after, after <= 0)
}

/// The line as SubSpace 1.35 prints it (`Safety Time Left: %d:%02.2d:%02.2d`):
/// hours, then minutes and seconds in two digits each, the hundredths dropped. A
/// count that has run out, or none, shows nothing.
pub(super) fn text(left: i32) -> Option<String> {
    if left <= 0 {
        return None;
    }
    let hours = left / 360_000;
    let minutes = left % 360_000 / 6000;
    let seconds = left % 6000 / 100;
    Some(format!(
        "Safety Time Left: {hours}:{minutes:02}:{seconds:02}"
    ))
}

/// Where the line starts (top left, game pixels): SubSpace 1.35 puts it at the
/// middle of the screen across, 48 pixels above the middle down -- which, with
/// your ship drawn in the middle, is just above and to the right of it.
pub(super) fn place(view_w: f32, view_h: f32) -> (f32, f32) {
    ((view_w / 2.0).floor(), (view_h / 2.0).floor() - 48.0)
}

impl Sandbox {
    /// Moves the count on by `ticks` hundredths; when it runs out, leaves the game.
    pub(super) fn step_safety(&mut self, ticks: u32) {
        let limit = self
            .net
            .as_ref()
            .and_then(|n| n.session.settings())
            .map_or(0, |cs| cs.safety_limit());
        let in_ship = !self.spectating && !self.arena_change;
        let on_safe = self.me().is_on(toggle::SAFETY);
        let (left, expired) = step(self.safety_left, limit, in_ship, on_safe, ticks);
        self.safety_left = left;
        if expired {
            // Straight out, not through the menu's Q: that one waits for half your
            // energy, and SubSpace 1.35 lets a ship on a safe tile go at once.
            log::info!("Misc:SafetyLimit ran out: leaving the game");
            self.leave = true;
        }
    }

    /// Draws the count, while one is running.
    pub(in crate::game) fn draw_safety(&self, c: &Canvas, r: &mut Renderer) {
        if let Some(line) = text(self.safety_left) {
            let (x, y) = place(c.view_w, c.view_h);
            c.text(r, x, y, color::YELLOW, &line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{place, step, text};

    /// An invented limit: 12.34 seconds.
    const LIMIT: i32 = 1234;

    #[test]
    fn entering_a_safe_tile_starts_the_count_at_the_limit() {
        assert_eq!(step(0, LIMIT, true, true, 1), (LIMIT, false));
        // Then it goes down by the time that passes.
        assert_eq!(step(LIMIT, LIMIT, true, true, 7), (LIMIT - 7, false));
    }

    #[test]
    fn leaving_the_safe_tiles_resets_it_and_the_next_visit_starts_full() {
        let (left, _) = step(LIMIT, LIMIT, true, true, 40);
        assert_eq!(left, LIMIT - 40);
        assert_eq!(step(left, LIMIT, true, false, 1), (0, false));
        assert_eq!(step(0, LIMIT, true, true, 1), (LIMIT, false));
    }

    #[test]
    fn a_spectator_has_no_count() {
        assert_eq!(step(LIMIT - 5, LIMIT, false, true, 1), (0, false));
        assert_eq!(step(0, LIMIT, false, true, 1), (0, false));
    }

    #[test]
    fn no_limit_never_shows_and_never_runs_out() {
        for limit in [0, -1, -777] {
            let mut left = 0;
            for _ in 0..1000 {
                let (l, expired) = step(left, limit, true, true, 50);
                assert!(!expired);
                left = l;
            }
            assert_eq!(left, 0);
            assert_eq!(text(left), None);
        }
    }

    #[test]
    fn it_runs_out_on_the_frame_it_reaches_zero() {
        assert_eq!(step(3, LIMIT, true, true, 2), (1, false));
        assert_eq!(step(1, LIMIT, true, true, 1), (0, true));
        assert_eq!(step(4, LIMIT, true, true, 9), (-5, true));
    }

    #[test]
    fn a_long_frame_takes_off_at_most_half_a_second() {
        assert_eq!(step(500, LIMIT, true, true, 4000), (450, false));
    }

    #[test]
    fn the_line_reads_like_subspace() {
        assert_eq!(text(0), None);
        assert_eq!(text(-3), None);
        // The hundredths are dropped, so the last second reads 0:00:00.
        assert_eq!(text(99).as_deref(), Some("Safety Time Left: 0:00:00"));
        assert_eq!(text(100).as_deref(), Some("Safety Time Left: 0:00:01"));
        assert_eq!(text(LIMIT).as_deref(), Some("Safety Time Left: 0:00:12"));
        // 1 h 2 min 3.45 s.
        assert_eq!(text(372_345).as_deref(), Some("Safety Time Left: 1:02:03"));
        // Hours are not padded and not capped.
        assert_eq!(
            text(12 * 360_000 + 59 * 6000 + 5900).as_deref(),
            Some("Safety Time Left: 12:59:59")
        );
    }

    #[test]
    fn the_line_starts_at_the_middle_across_and_48_above_the_middle() {
        assert_eq!(place(640.0, 480.0), (320.0, 192.0));
        assert_eq!(place(1001.0, 777.0), (500.0, 340.0));
    }
}
