//! Sounds that follow a state rather than one event: the engine, a rocket's burn,
//! a chat message's sound and the message alarm, and a brick going down. All of
//! it read from SubSpace 1.35's client.
//!
//! The engine has three loops. `hum` starts the first frame the ship is not
//! thrusting and is never stopped while the ship is in play, so it runs beneath
//! the others. Thrusting, either way, loops `rev`; holding the afterburner while
//! thrusting loops `thrust` (`rev` is not stopped for it). Not thrusting stops
//! `rev` and `thrust`. While a rocket burns the engine is left as it was.
//!
//! A rocket fired plays `rocket1` once and loops `rocket2` until the burn ends,
//! the ship dies or it warps.
//!
//! A chat message's sound: 100 to 104 are the zone's music, the bell and the goal
//! sound; any other number `n` plays `bong<n>` once, cutting off the last one.
//! A private message with no sound of its own sounds `alarm` when the player has
//! turned the alarm on (`?alarm`; off to begin with). A line typed with `%n` in it
//! sends sound `n` and has the `%n` taken out.

use oss_session::chat_type;
use oss_sim::Pos;

use super::{Sandbox, color};
use crate::audio::{CHAT_CHANNEL, HUM_CHANNEL, REV_CHANNEL, ROCKET_CHANNEL, THRUST_CHANNEL};

/// What a frame does to one of the engine's loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Loop {
    /// Leave it as it is.
    Leave,
    /// Start it (one already playing runs on).
    Start,
    /// Stop it.
    Stop,
}

/// The engine's loops this frame, `[hum, rev, thrust]`. `in_play` is a ship in
/// the game (not spectating), `thrusting` the ship pushing either way, `rocket` a
/// rocket burning and `afterburner` the afterburner key held.
pub(super) fn engine(in_play: bool, thrusting: bool, rocket: bool, afterburner: bool) -> [Loop; 3] {
    use Loop::{Leave, Start, Stop};
    if !in_play {
        return [Stop, Stop, Stop];
    }
    if rocket {
        return [Leave, Leave, Leave];
    }
    match (thrusting, afterburner) {
        (false, _) => [Start, Stop, Stop],
        (true, false) => [Leave, Start, Stop],
        (true, true) => [Leave, Leave, Start],
    }
}

/// A typed line's sound: the first `%` in it, if a digit follows, gives the number
/// there, and the first `%<number>` in the line is taken out. Returns the line to
/// send and the sound (0 for none). The original reads the number with `atoi` and
/// sends its low byte.
pub(super) fn take_sound(line: &str) -> (String, u8) {
    let Some(at) = line.find('%') else {
        return (line.to_string(), 0);
    };
    let digits: String = line[at + 1..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return (line.to_string(), 0);
    }
    let n = digits.bytes().fold(0i32, |n, d| {
        n.wrapping_mul(10).wrapping_add(i32::from(d - b'0'))
    });
    let code = n as u8;
    let mark = format!("%{n}");
    let line = line.replacen(&mark, "", 1);
    (line, code)
}

/// Whether a chat message sounds the alarm: a private message, or one from another
/// zone, from someone else, with the alarm on. The original tests the sound number
/// after its bong has taken one off it, so sound 1 sounds the alarm as well as the
/// bong; that is kept.
pub(super) fn sounds_alarm(kind: u8, from_me: bool, code: u8, alarm_on: bool) -> bool {
    let private = kind == chat_type::PRIVATE || kind == chat_type::REMOTE_PRIVATE;
    private && !from_me && alarm_on && (code == 0 || code == 1)
}

impl Sandbox {
    /// Moves the engine's and the rocket's loops on to this frame. `afterburner` is
    /// the afterburner key held.
    pub(super) fn update_engine_sound(&mut self, afterburner: bool) {
        let ship = self.me();
        let in_play = !self.spectating;
        let alive = ship.is_alive();
        let rocket = (ship.rocket_end_tick.wrapping_sub(self.world.tick) as i32) > 0;
        let thrusting = alive && ship.thrusting != 0;
        let loops = engine(in_play, thrusting, rocket && alive, afterburner);
        let burn_over = self.rocket_sound && !(in_play && alive && rocket);
        if let Some(a) = self.audio.as_mut() {
            for (channel, (name, l)) in [HUM_CHANNEL, REV_CHANNEL, THRUST_CHANNEL]
                .into_iter()
                .zip(["hum", "rev", "thrust"].into_iter().zip(loops))
            {
                match l {
                    Loop::Start => a.set_loop(channel, Some(name), 1.0),
                    Loop::Stop => a.set_loop(channel, None, 1.0),
                    Loop::Leave => {}
                }
            }
        }
        if burn_over {
            self.stop_rocket_sound();
        }
    }

    /// Your rocket fired: its burn loops until it ends, you die or you warp.
    pub(super) fn start_rocket_sound(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.set_loop(ROCKET_CHANNEL, Some("rocket2"), 1.0);
        }
        self.rocket_sound = true;
    }

    pub(super) fn stop_rocket_sound(&mut self) {
        if self.rocket_sound
            && let Some(a) = self.audio.as_mut()
        {
            a.set_loop(ROCKET_CHANNEL, None, 1.0);
        }
        self.rocket_sound = false;
    }

    /// Every loop silenced, and the bricks heard forgotten: the arena left.
    pub(super) fn stop_all_loops(&mut self) {
        self.seen_bricks.clear();
        self.stop_victory_music();
        self.stop_rocket_sound();
        if let Some(a) = self.audio.as_mut() {
            for c in [HUM_CHANNEL, REV_CHANNEL, THRUST_CHANNEL, CHAT_CHANNEL] {
                a.set_loop(c, None, 1.0);
            }
        }
    }

    /// A chat message of `kind` with sound `code`, from you or someone else.
    pub(super) fn chat_sound(&mut self, kind: u8, from_me: bool, code: u8) {
        match code {
            0 => {}
            100..=102 => self.chat_music(code),
            103 => self.sound("victory", 1.0, None),
            104 => self.sound("goal", 1.0, None),
            n => {
                if let Some(a) = self.audio.as_mut() {
                    a.play_on(CHAT_CHANNEL, &format!("bong{n}"), 1.0);
                }
            }
        }
        if sounds_alarm(kind, from_me, code, self.alarm) {
            self.sound("alarm", 1.0, None);
        }
    }

    /// `?alarm`: the message alarm on or off, with the original's reply.
    pub(super) fn toggle_alarm(&mut self) {
        self.alarm = !self.alarm;
        let reply = if self.alarm {
            "Message alarm ON"
        } else {
            "Message alarm OFF"
        };
        self.message(reply, color::GREEN);
    }

    /// S2C `0x21`: `wall` where each brick the client has not seen yet goes down
    /// (at its first end). A brick id seen before with another start time is a
    /// new brick. An empty list clears what has been seen.
    pub(super) fn brick_sounds(&mut self, bricks: &[oss_proto::common::Brick]) {
        if bricks.is_empty() {
            self.seen_bricks.clear();
            return;
        }
        let now = self.world.tick;
        let life = self.world.settings.brick_time;
        self.seen_bricks
            .retain(|_, start| now.wrapping_sub(*start) < life.max(1));
        for b in bricks {
            if self.seen_bricks.insert(b.brick_id, b.start_time) != Some(b.start_time) {
                let at = Pos::from_pixels(i32::from(b.x1) * 16, i32::from(b.y1) * 16);
                self.sound("wall", 1.0, Some(at));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Loop, engine, sounds_alarm, take_sound};
    use oss_session::chat_type;

    /// Every sound the game asks for by name is in the shipped set, so none of
    /// them is silent for a misspelling or a missing file.
    #[test]
    fn every_sound_the_game_plays_ships_in_the_classic_set() {
        let dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/classic/sound");
        let bongs = (1..=32).map(|n| format!("bong{n}"));
        let names = super::super::SOUNDS
            .iter()
            .map(|s| s.to_string())
            .chain(bongs);
        for name in names {
            let file = dir.join(format!("{name}.wa2"));
            assert!(file.is_file(), "{name} is not in the classic set");
        }
    }

    #[test]
    fn idle_hums_thrust_revs_and_the_afterburner_roars() {
        use Loop::{Leave, Start, Stop};
        assert_eq!(engine(true, false, false, false), [Start, Stop, Stop]);
        // The hum is left running under thrust, as the original never stops it.
        assert_eq!(engine(true, true, false, false), [Leave, Start, Stop]);
        assert_eq!(engine(true, true, false, true), [Leave, Leave, Start]);
        // The afterburner key alone, not thrusting, is idle.
        assert_eq!(engine(true, false, false, true), [Start, Stop, Stop]);
        // A rocket leaves the engine as it was; out of play everything stops.
        assert_eq!(engine(true, true, true, true), [Leave, Leave, Leave]);
        assert_eq!(engine(false, true, false, false), [Stop, Stop, Stop]);
    }

    #[test]
    fn a_typed_sound_is_the_first_percent_and_its_number_comes_out() {
        assert_eq!(take_sound("hello %12"), ("hello ".to_string(), 12));
        assert_eq!(take_sound("%2 go go"), (" go go".to_string(), 2));
        // Only the first %: one without a digit after it means no sound.
        assert_eq!(take_sound("50% off %3"), ("50% off %3".to_string(), 0));
        assert_eq!(take_sound("no sound"), ("no sound".to_string(), 0));
        // The number's low byte is sent; a written-out "%05" is not "%5", so the
        // text keeps it, as the original's does.
        assert_eq!(take_sound("x %300"), ("x ".to_string(), 44));
        assert_eq!(take_sound("x %05"), ("x %05".to_string(), 5));
    }

    #[test]
    fn the_alarm_is_for_private_messages_from_others_when_turned_on() {
        let p = chat_type::PRIVATE;
        assert!(sounds_alarm(p, false, 0, true));
        assert!(sounds_alarm(chat_type::REMOTE_PRIVATE, false, 0, true));
        assert!(!sounds_alarm(p, false, 0, false), "off to begin with");
        assert!(!sounds_alarm(p, true, 0, true), "not your own");
        assert!(!sounds_alarm(chat_type::PUBLIC, false, 0, true));
        // A message that brings its own sound does not, but for the original's
        // sound 1.
        assert!(!sounds_alarm(p, false, 7, true));
        assert!(sounds_alarm(p, false, 1, true));
    }
}
