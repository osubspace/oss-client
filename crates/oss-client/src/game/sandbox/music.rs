//! The zone's music: `victoryl`, the flag game's loop, played while one team holds
//! every flag or when a chat message asks for it, and `victory`, the bell.
//!
//! Read from SubSpace 1.35's client. One countdown governs the loop, in hundredths:
//! each frame takes its time off it, and when it runs out the loop stops.
//!
//! The flag game: once a frame, in an arena that carries flags (`Flag:CarryFlags`
//! not zero), drops them (`Flag:FlagDropDelay` not zero) and has
//! `Misc:VictoryMusic` on, every flag, lying on the map or carried, is counted
//! with who has it. When all of them belong to one team -- no flag lying neutral,
//! every carrier on the team that owns the lying ones -- and there is at least
//! one, the loop starts with two minutes on the countdown, unless the countdown is
//! still running. When the two minutes are up the loop stops, and the next look
//! starts it again from the beginning if the team still holds them all. In any
//! frame where they are not all held the loop is stopped and the countdown
//! cleared. The server takes no part in it.
//!
//! A chat message's sound can drive it too: 100 starts the loop with eighty
//! seconds on the countdown, 101 stops it (leaving the countdown as it is), and
//! 102 plays it once (which a loop already playing ignores). 103 rings the bell.
//!
//! The bell is the win: S2C `0x14` (the flag game) and `0x24` (the speed game)
//! play `victory`, stop the loop and clear the countdown; S2C `0x23` (a periodic
//! reward) rings it and leaves the loop alone.

use super::Sandbox;
use crate::audio::MUSIC_CHANNEL;

/// What the flag game puts on the countdown (hundredths): SubSpace 1.35's 12000.
const FLAG_GAME_FOR: i32 = 12_000;

/// What chat sound 100 puts on the countdown (hundredths): SubSpace 1.35's 8000.
const CHAT_LOOP_FOR: i32 = 8_000;

/// The most a single frame takes off the countdown, in hundredths: SubSpace 1.35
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

/// One frame of the loop. `left` is what remains on the countdown (hundredths;
/// zero or less is not running), `elapsed` the hundredths this frame advanced, and
/// `holds_all` the look at the flags: `None` where the rule does not apply (an
/// arena without carried flags, without `Flag:FlagDropDelay`, or without
/// `Misc:VictoryMusic`), else whether one team holds every flag. Returns what
/// remains and the change to make, if any.
pub(super) fn step(left: i32, elapsed: u32, holds_all: Option<bool>) -> (i32, Option<Change>) {
    let mut left = left;
    let mut change = None;
    // The countdown runs down first, then the flags are looked at.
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
                left = FLAG_GAME_FOR;
                change = Some(Change::Start);
            }
        }
        Some(false) => {
            left = 0;
            change = Some(Change::Stop);
        }
    }
    (left, change)
}

impl Sandbox {
    /// Moves the zone's music on by `ticks` hundredths, starting or stopping it.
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
            Some(Change::Start) => self.loop_music(),
            Some(Change::Stop) => self.stop_music(),
            None => {}
        }
    }

    /// A chat message's sound 100 to 102, the ones that drive the music.
    pub(super) fn chat_music(&mut self, code: u8) {
        match code {
            100 => {
                self.victory_music_left = CHAT_LOOP_FOR;
                self.loop_music();
            }
            101 => self.stop_music(),
            102 => {
                if let Some(a) = self.audio.as_mut() {
                    a.play_on(MUSIC_CHANNEL, "victoryl", 1.0);
                }
                self.music_on = true;
            }
            _ => {}
        }
    }

    /// The flag game or the speed game was won: the bell, and the loop stops.
    pub(super) fn game_won(&mut self) {
        self.stop_victory_music();
        self.sound("victory", 1.0, None);
    }

    /// Stops the loop at once and clears the countdown (a game won, or the arena
    /// left).
    pub(super) fn stop_victory_music(&mut self) {
        self.stop_music();
        self.victory_music_left = 0;
    }

    /// Starts the loop from the beginning: cleared first, because setting a loop to
    /// the sound it already plays keeps its place, and a start after the countdown
    /// ran out (in the same frame) must begin the sound again.
    fn loop_music(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.set_loop(MUSIC_CHANNEL, None, 1.0);
            a.set_loop(MUSIC_CHANNEL, Some("victoryl"), 1.0);
        }
        self.music_on = true;
    }

    fn stop_music(&mut self) {
        if self.music_on
            && let Some(a) = self.audio.as_mut()
        {
            a.set_loop(MUSIC_CHANNEL, None, 1.0);
        }
        self.music_on = false;
    }
}

#[cfg(test)]
mod tests {
    use super::{Change, FLAG_GAME_FOR, step};

    #[test]
    fn holding_every_flag_starts_the_loop_once() {
        assert_eq!(step(0, 1, Some(true)), (FLAG_GAME_FOR, Some(Change::Start)));
        // Already playing: it just runs on.
        assert_eq!(
            step(FLAG_GAME_FOR, 7, Some(true)),
            (FLAG_GAME_FOR - 7, None)
        );
    }

    #[test]
    fn not_holding_every_flag_stops_it_each_frame_and_holding_them_starts_it_afresh() {
        assert_eq!(step(5000, 1, Some(false)), (0, Some(Change::Stop)));
        // Stopped every frame they are not all held, as the original does, so a
        // tune a chat message started does not outlive the look.
        assert_eq!(step(0, 1, Some(false)), (0, Some(Change::Stop)));
        assert_eq!(step(0, 1, Some(true)), (FLAG_GAME_FOR, Some(Change::Start)));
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
    fn a_running_countdown_holds_off_the_flag_game_and_runs_out_alone() {
        // Chat sound 100 put eighty seconds on it: holding every flag does not
        // restart the loop until those run out.
        assert_eq!(step(8000, 10, Some(true)), (7990, None));
        assert_eq!(step(0, 1, None), (0, None));
        assert_eq!(step(30, 10, None), (20, None));
        assert_eq!(step(5, 10, None), (-5, Some(Change::Stop)));
    }

    #[test]
    fn a_long_frame_takes_off_at_most_half_a_second() {
        assert_eq!(
            step(FLAG_GAME_FOR, 4000, Some(true)),
            (FLAG_GAME_FOR - 50, None)
        );
    }
}
