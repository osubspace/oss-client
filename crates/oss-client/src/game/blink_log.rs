//! The blink log: a line for every flag or prize that stops being drawn and is
//! drawn again on the same tile within ten seconds, with what was going on in
//! between. Off unless asked for (`--blink-log`, or `blink_log = yes` under
//! `[debug]` in the settings file); off, the game never builds one, and what it
//! costs is a check on an empty `Option` once a frame and at each clock jump,
//! reseed and arena entry.
//!
//! It watches what is drawn, decided by the same functions that decide what
//! [`super::view::draw_world`] draws, so the two cannot disagree. An item that
//! goes out of view while it is missing is dropped, since that is the camera,
//! not a blink. It also notes, while an item is drawn, whether an LVZ image is
//! drawn over the middle of its tile (by the image's rectangle: its clear parts
//! are not looked at), and logs a cover that comes and goes within ten seconds.

use std::collections::{HashMap, HashSet, VecDeque};

/// The longest gap that counts as a blink, in seconds.
pub const WITHIN: f32 = 10.0;

/// What was drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Flag,
    Prize,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Flag => "flag",
            Kind::Prize => "prize",
        }
    }
}

/// A flag or prize by its tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Item {
    pub kind: Kind,
    pub x: i32,
    pub y: i32,
}

/// One drawn frame, as the log sees it.
pub struct Frame<'a> {
    /// The game's clock, in seconds.
    pub clock: f32,
    /// How long since the server was last heard, in milliseconds (`None`
    /// offline).
    pub quiet_ms: Option<u64>,
    /// Every flag and prize drawn this frame.
    pub drawn: &'a [Item],
    /// Those of them with an LVZ image drawn over their tile: the item and the
    /// object's id.
    pub covered: &'a [(Item, u16)],
}

/// An item missing since a frame.
#[derive(Debug, Clone, Copy)]
struct Gone {
    since: f32,
    /// [`BlinkLog::frames`] and [`BlinkLog::draws`] when it went.
    frames: u64,
    draws: u64,
    quiet_then: Option<u64>,
    quiet_most: Option<u64>,
}

/// An item drawn over since a frame.
#[derive(Debug, Clone, Copy)]
struct Cover {
    since: f32,
    object: u16,
}

#[derive(Debug, Default)]
pub struct BlinkLog {
    drawn: HashSet<Item>,
    gone: HashMap<Item, Gone>,
    covered: HashMap<Item, Cover>,
    /// What happened lately that could move or hide things: (clock, what).
    marks: VecDeque<(f32, String)>,
    /// Game frames run, and frames drawn.
    frames: u64,
    draws: u64,
}

fn seconds(ms: Option<u64>) -> String {
    match ms {
        Some(ms) => format!("{:.2} s", ms as f64 / 1000.0),
        None => "none (offline)".to_string(),
    }
}

impl BlinkLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// A game frame ran (drawn or not).
    pub fn frame_ran(&mut self) {
        self.frames += 1;
    }

    /// Something that could move or hide things happened at `clock`: a clock
    /// correction, a reseed, an arena change.
    pub fn mark(&mut self, clock: f32, what: impl Into<String>) {
        self.marks.push_back((clock, what.into()));
    }

    /// A drawn frame. `in_view` says whether an item's tile is in view this
    /// frame. Returns the lines to log.
    pub fn frame(&mut self, f: &Frame, in_view: impl Fn(Item) -> bool) -> Vec<String> {
        self.draws += 1;
        let mut lines = Vec::new();
        let now: HashSet<Item> = f.drawn.iter().copied().collect();
        // Gone this frame, though still in view.
        for &item in self.drawn.difference(&now) {
            if in_view(item) {
                self.gone.insert(
                    item,
                    Gone {
                        since: f.clock,
                        frames: self.frames,
                        draws: self.draws,
                        quiet_then: f.quiet_ms,
                        quiet_most: f.quiet_ms,
                    },
                );
            }
        }
        // Back, too late, or out of view.
        let (frames, draws) = (self.frames, self.draws);
        let mut back = Vec::new();
        self.gone.retain(|&item, g| {
            let for_s = f.clock - g.since;
            if now.contains(&item) {
                if for_s < WITHIN {
                    back.push((item, *g, for_s));
                }
                return false;
            }
            g.quiet_most = g.quiet_most.max(f.quiet_ms);
            for_s < WITHIN && in_view(item)
        });
        for (item, g, for_s) in back {
            let missing = frames - g.frames;
            let shown = draws - g.draws;
            let marks = self.marks_between(g.since, f.clock);
            lines.push(format!(
                "{} at tile ({},{}) gone {for_s:.2} s (clock {:.2} to {:.2}); server last \
                 heard {} before it went, {} at most while gone; world drawn on {shown} of \
                 {missing} frames while it was missing; in between: {marks}",
                item.kind.name(),
                item.x,
                item.y,
                g.since,
                f.clock,
                seconds(g.quiet_then),
                seconds(g.quiet_most),
            ));
        }
        // Drawn over by an LVZ image.
        let covered_now: HashMap<Item, u16> = f.covered.iter().copied().collect();
        for (&item, &object) in &covered_now {
            self.covered.entry(item).or_insert(Cover {
                since: f.clock,
                object,
            });
        }
        let mut uncovered = Vec::new();
        self.covered.retain(|item, c| {
            if covered_now.contains_key(item) {
                return true;
            }
            if now.contains(item) && f.clock - c.since < WITHIN {
                uncovered.push((*item, *c));
            }
            false
        });
        for (item, c) in uncovered {
            lines.push(format!(
                "{} at tile ({},{}) drawn over by LVZ object {} for {:.2} s (clock {:.2} to {:.2})",
                item.kind.name(),
                item.x,
                item.y,
                c.object,
                f.clock - c.since,
                c.since,
                f.clock,
            ));
        }
        self.drawn = now;
        // Marks older than anything still missing or covered can go.
        let oldest = self
            .gone
            .values()
            .map(|g| g.since)
            .chain(self.covered.values().map(|c| c.since))
            .fold(f.clock, f32::min);
        while self
            .marks
            .front()
            .is_some_and(|(t, _)| *t < oldest.min(f.clock - WITHIN))
        {
            self.marks.pop_front();
        }
        lines
    }

    fn marks_between(&self, from: f32, to: f32) -> String {
        let between: Vec<String> = self
            .marks
            .iter()
            .filter(|(t, _)| *t >= from && *t <= to)
            .map(|(t, what)| format!("{what} at clock {t:.2}"))
            .collect();
        if between.is_empty() {
            "nothing".to_string()
        } else {
            between.join(", ")
        }
    }
}

/// The log as the game keeps it: the watcher, and where its lines go. Each line
/// goes to the client's ordinary log (target `blink`, at warn so the default
/// filter keeps it) and, when a file could be opened, onto the end of that file
/// as well, so a player can send it as it is.
pub struct BlinkLogFile {
    pub log: BlinkLog,
    file: Option<std::fs::File>,
}

impl BlinkLogFile {
    /// Starts the log, appending to `path` if one is given and can be opened.
    pub fn open(path: Option<&std::path::Path>) -> Self {
        let file = path.and_then(|p| {
            match std::fs::OpenOptions::new().create(true).append(true).open(p) {
                Ok(f) => {
                    log::warn!(target: "blink", "blink log on: lines also go to {}", p.display());
                    Some(f)
                }
                Err(e) => {
                    log::warn!(target: "blink", "blink log on, but {} could not be opened: {e}", p.display());
                    None
                }
            }
        });
        let mut me = Self {
            log: BlinkLog::new(),
            file,
        };
        me.write(&format!(
            "blink log started (oss-client {})",
            env!("CARGO_PKG_VERSION")
        ));
        me
    }

    /// One line, stamped with the local time.
    pub fn write(&mut self, line: &str) {
        use std::io::Write;
        log::warn!(target: "blink", "{line}");
        if let Some(f) = self.file.as_mut() {
            let now = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S%.3f %:z");
            if let Err(e) = writeln!(f, "{now} {line}") {
                log::warn!(target: "blink", "blink log file: {e}; writing to the log only");
                self.file = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIZE: Item = Item {
        kind: Kind::Prize,
        x: 500,
        y: 510,
    };
    const FLAG: Item = Item {
        kind: Kind::Flag,
        x: 490,
        y: 520,
    };

    fn frame(log: &mut BlinkLog, clock: f32, quiet: u64, drawn: &[Item]) -> Vec<String> {
        log.frame_ran();
        log.frame(
            &Frame {
                clock,
                quiet_ms: Some(quiet),
                drawn,
                covered: &[],
            },
            |_| true,
        )
    }

    #[test]
    fn a_prize_gone_a_second_and_back_is_one_line_with_the_silence() {
        let mut log = BlinkLog::new();
        assert!(frame(&mut log, 10.0, 100, &[PRIZE, FLAG]).is_empty());
        // Gone for a second, the server quiet for longer and longer.
        let mut t = 10.0;
        for q in [2_000, 2_500, 3_000] {
            t += 0.25;
            assert!(frame(&mut log, t, q, &[FLAG]).is_empty());
        }
        let lines = frame(&mut log, 11.0, 50, &[PRIZE, FLAG]);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let l = &lines[0];
        assert!(l.starts_with("prize at tile (500,510) gone 0.75 s"), "{l}");
        assert!(
            l.contains("last heard 2.00 s before it went, 3.00 s at most"),
            "{l}"
        );
        assert!(l.contains("world drawn on 3 of 3 frames"), "{l}");
        assert!(l.contains("in between: nothing"), "{l}");
    }

    #[test]
    fn frames_not_drawn_and_marks_in_the_gap_are_named() {
        let mut log = BlinkLog::new();
        frame(&mut log, 1.0, 0, &[FLAG]);
        frame(&mut log, 1.1, 0, &[]);
        // Two frames run without being drawn, and the clock is moved.
        log.frame_ran();
        log.frame_ran();
        log.mark(1.2, "clock moved 40 ticks");
        log.mark(0.5, "reseed");
        let lines = frame(&mut log, 1.4, 0, &[FLAG]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains("world drawn on 1 of 3 frames"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("clock moved 40 ticks at clock 1.20"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("reseed"), "before it went: {}", lines[0]);
    }

    #[test]
    fn gone_too_long_or_out_of_view_is_not_a_blink() {
        let mut log = BlinkLog::new();
        frame(&mut log, 0.0, 0, &[PRIZE]);
        frame(&mut log, 0.1, 0, &[]);
        assert!(
            frame(&mut log, 10.2, 0, &[PRIZE]).is_empty(),
            "over ten seconds"
        );
        // Out of view while missing: the camera moved, nothing blinked.
        frame(&mut log, 11.0, 0, &[]);
        log.frame_ran();
        log.frame(
            &Frame {
                clock: 11.1,
                quiet_ms: None,
                drawn: &[],
                covered: &[],
            },
            |_| false,
        );
        assert!(frame(&mut log, 11.5, 0, &[PRIZE]).is_empty());
    }

    #[test]
    fn an_lvz_image_over_a_prize_for_a_moment_is_logged() {
        let mut log = BlinkLog::new();
        let covered = |log: &mut BlinkLog, clock: f32, cover: &[(Item, u16)]| {
            log.frame_ran();
            log.frame(
                &Frame {
                    clock,
                    quiet_ms: None,
                    drawn: &[PRIZE],
                    covered: cover,
                },
                |_| true,
            )
        };
        assert!(covered(&mut log, 5.0, &[]).is_empty());
        assert!(covered(&mut log, 5.1, &[(PRIZE, 75)]).is_empty());
        assert!(covered(&mut log, 5.6, &[(PRIZE, 75)]).is_empty());
        let lines = covered(&mut log, 6.1, &[]);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("prize at tile (500,510) drawn over by LVZ object 75 for 1.00 s"),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("server"));
    }
}
