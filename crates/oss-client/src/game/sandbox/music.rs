//! The flag game's music: `victoryl` looping while one team holds every flag, and
//! `victory`, the bell, when the game is won.
//!
//! Read from SubSpace 1.35's client. Once a frame, in an arena that carries flags
//! (`Flag:CarryFlags` not zero) and drops them (`Flag:FlagDropDelay` not zero), it
//! counts every flag, lying on the map or carried, and looks at who has each. When
//! all of them belong to one team -- no flag lying neutral, every carrier on the
//! team that owns the lying ones -- and there is at least one, and the arena's
//! `Misc:VictoryMusic` is on, the loop starts and is given two minutes. When the two
//! minutes are up it stops, and the next look starts it again from the beginning
//! if the team still holds them all. As soon as any flag is neutral or another
//! team's, the loop stops. The server takes no part in it.
//!
//! The bell is the win itself: S2C `0x14` plays `victory` and stops the loop, with
//! or without `Misc:VictoryMusic`.

use super::Sandbox;
use crate::audio::MUSIC_CHANNEL;

/// How long the loop is given each time it starts (hundredths): SubSpace 1.35's
/// 12000.
const LOOP_FOR: i32 = 12_000;

/// The most a single frame takes off the two minutes, in hundredths: SubSpace 1.35
/// clamps a frame's time to half a second.
const MOST_PER_FRAME: u32 = 50;

/// What a frame does to the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    /// Start it from the beginning.
    Start,
    /// Stop it.
    Stop,
}

/// One frame of the loop. `left` is what remains of its two minutes (hundredths;
/// zero or less is not playing), `elapsed` the hundredths this frame advanced, and
/// `holds_all` the look at the flags: `None` where the rule does not apply (an
/// arena without carried flags, without `Flag:FlagDropDelay`, or without
/// `Misc:VictoryMusic`), else whether one team holds every flag. Returns what
/// remains and the change to make, if any.
pub(super) fn step(left: i32, elapsed: u32, holds_all: Option<bool>) -> (i32, Option<Change>) {
    let mut left = left;
    let mut change = None;
    // The two minutes run down first, then the flags are looked at.
    if left > 0 {
        left = left.saturating_sub(elapsed.min(MOST_PER_FRAME) as i32);
        if left <= 0 {
            change = Some(Change::Stop);
        }
    }
    match holds_all {
        None => {}
        Some(true) => {
            if left <= 0 {
                left = LOOP_FOR;
                change = Some(Change::Start);
            }
        }
        Some(false) => {
            if left > 0 {
                change = Some(Change::Stop);
            }
            left = 0;
        }
    }
    (left, change)
}

impl Sandbox {
    /// Moves the flag game's loop on by `ticks` hundredths, starting or stopping it.
    pub(super) fn step_victory_music(&mut self, ticks: u32) {
        let holds_all = self.net.as_ref().and_then(|net| {
            let cs = net.session.settings()?;
            if cs.carry_flags() == 0 || cs.flag_drop_delay() == 0 || cs.victory_music() == 0 {
                return None;
            }
            let carriers = net
                .session
                .players()
                .map(|p| (p.freq as u16, p.flags.max(0) as u32));
            Some(self.flags.one_team_holds_all(carriers))
        });
        let (left, change) = step(self.victory_music_left, ticks, holds_all);
        self.victory_music_left = left;
        match change {
            Some(Change::Start) => {
                // Cleared first: setting a loop to the sound it already plays keeps
                // its place, and a start after the two minutes ran out (in the same
                // frame) must begin the sound again.
                self.set_music(None);
                self.set_music(Some("victoryl"));
            }
            Some(Change::Stop) => self.set_music(None),
            None => {}
        }
    }

    /// The flag game was won: the bell, and the loop stops.
    pub(super) fn flag_game_won(&mut self) {
        self.stop_victory_music();
        self.sound("victory", 1.0, None);
    }

    /// Stops the loop at once (the game won, or the arena left).
    pub(super) fn stop_victory_music(&mut self) {
        if self.victory_music_left > 0 {
            self.set_music(None);
        }
        self.victory_music_left = 0;
    }

    fn set_music(&mut self, name: Option<&str>) {
        if let Some(a) = self.audio.as_mut() {
            a.set_loop(MUSIC_CHANNEL, name, 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, LOOP_FOR, step};

    #[test]
    fn holding_every_flag_starts_the_loop_once() {
        assert_eq!(step(0, 1, Some(true)), (LOOP_FOR, Some(Change::Start)));
        // Already playing: it just runs on.
        assert_eq!(step(LOOP_FOR, 7, Some(true)), (LOOP_FOR - 7, None));
    }

    #[test]
    fn losing_a_flag_stops_it_and_holding_them_again_starts_it_afresh() {
        assert_eq!(step(5000, 1, Some(false)), (0, Some(Change::Stop)));
        // Not playing and not held: nothing to do.
        assert_eq!(step(0, 1, Some(false)), (0, None));
        assert_eq!(step(0, 1, Some(true)), (LOOP_FOR, Some(Change::Start)));
    }

    #[test]
    fn after_two_minutes_it_starts_again_from_the_beginning() {
        let mut left = 0;
        let mut starts = 0;
        // Five minutes of frames of a hundredth, the team holding every flag.
        for _ in 0..30_000 {
            let (l, change) = step(left, 1, Some(true));
            if change == Some(Change::Start) {
                starts += 1;
            }
            left = l;
        }
        assert_eq!(starts, 3, "at 0, 2 and 4 minutes");
    }

    #[test]
    fn where_the_rule_does_not_apply_the_two_minutes_still_run_out() {
        assert_eq!(step(0, 1, None), (0, None));
        assert_eq!(step(30, 10, None), (20, None));
        assert_eq!(step(5, 10, None), (-5, Some(Change::Stop)));
    }

    #[test]
    fn a_long_frame_takes_off_at_most_half_a_second() {
        assert_eq!(step(LOOP_FOR, 4000, Some(true)), (LOOP_FOR - 50, None));
    }
}
