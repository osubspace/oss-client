//! Glue between the session and `oss-sim`: reporting a simulated ship to the server
//! and building a simulation world from what the server sent.

use oss_proto::position::weapon_type;
use oss_proto::{ClientSettings, WeaponInfo};
use oss_sim::fixed::ROTATION_UNITS;
use oss_sim::{
    ArenaSettings, Event, MapObject, Pos, RemoteState, RemoteWeapon, RemoteWeaponKind, Ship,
    TileMap, World, cap, toggle,
};

use crate::{OwnPosition, RemotePosition, Session, State};

/// Behind the server clock by more than this many ticks, the game clock catches
/// all of it up at once.
pub const CLOCK_CATCH_UP: i32 = 10;
/// Out by more than this many ticks either way, the game clock is moved instead.
pub const CLOCK_JUMP: u32 = 200;

/// Most of a frame a catch-up may take. A machine that runs the simulation fast
/// enough does a whole catch-up well inside it; one that can't keep pace would
/// otherwise spend each frame catching up on the last, fall further behind, and
/// move the clock every few frames. Stopped here, the rest carries over to the
/// next frame and frames stay short.
pub const CATCH_UP_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);

/// Whether a catch-up may run another tick, having run `ran` of them in `spent`.
pub fn catch_up_continues(ran: u32, spent: std::time::Duration) -> bool {
    ran < CLOCK_JUMP && spent < CATCH_UP_BUDGET
}

/// What the game clock does, each frame, to keep to the server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockStep {
    /// Close enough.
    Keep,
    /// Behind: run this many more ticks, over the next frames.
    Run(u32),
    /// A little behind: one tick more, spread over the next frames
    /// ([`clock_slew`]).
    Nudge,
    /// A little ahead: one tick fewer, spread over the next frames.
    Hold,
    /// Too far out to run or hold: move the clock.
    Jump,
}

/// The game clock's step this frame. `behind` is how many ticks the world's clock
/// is behind the server's, `pending` how many are already due to run (counting
/// what a nudge or hold still owes, [`clock_slew`]), and `since_slew` how long ago
/// the last [`ClockStep::Nudge`] or [`ClockStep::Hold`] was.
///
/// A frame longer than the simulation runs in one (a stall, entering an arena)
/// leaves the world behind. All of that is caught up at once: crept back at a tick
/// in ten, it took the eight seconds after every arena entry, with every ship in
/// this world drawn that far in the past. A small difference is still nudged
/// a tick at a time, and each tick spread over the frames that follow, so the
/// clock's own wobble never shows as a jump; and being ahead is always held back
/// a tick at a time, since stopping would freeze the screen.
pub fn clock_step(behind: i32, pending: i32, since_slew: u32) -> ClockStep {
    if behind.unsigned_abs() > CLOCK_JUMP {
        return ClockStep::Jump;
    }
    let unscheduled = behind - pending;
    if unscheduled > CLOCK_CATCH_UP {
        ClockStep::Run(unscheduled as u32)
    } else if unscheduled.abs() > 2 && since_slew >= 10 {
        if unscheduled > 0 {
            ClockStep::Nudge
        } else {
            ClockStep::Hold
        }
    } else {
        ClockStep::Keep
    }
}

/// About how many ticks apart a zone sends a moving ship near you: a turn
/// between two reports is eased over this long at least.
const EASE_TICKS: i64 = 10;

/// The spring that carries a drawn ship back onto the world's, per tick:
/// critically damped, so it settles in about 0.2 s without overshooting.
const SPRING_RATE: f32 = 0.15;
/// Furthest a ship is drawn from where the world has it, in pixels.
const SPRING_REACH: f32 = 12.0;

/// How another player's ship is drawn, apart from where the world has it, so it
/// moves as smoothly as your own:
///
/// - its heading eased from report to report, so it turns smoothly where the
///   reports move it two or three of the 40 rotation frames at a time, about nine
///   times a second;
/// - its place, sprung: each report sets the ship's speed outright and glides the
///   rest of the correction in a straight line, so its drawn speed changed at
///   once at every report, a bend in its path about nine times a second on a
///   curve. The drawn ship keeps its speed through such a change and is pulled
///   back onto the world's by a critically damped spring, never more than 12 px
///   away.
///
/// Drawing only: the world keeps the reported heading, which shots leave along,
/// and its own place, which hits are tested at. The original client sets the
/// heading from each report and moves the ship as reported (nullspace
/// `PlayerManager`, MIT), so its other ships turn in those notches and bend at
/// each report too; this goes beyond it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawnShip {
    /// The heading drawn, in rotation units (1/40000 turn), now and a tick ago.
    pub heading: u32,
    pub prev_heading: u32,
    /// How far the ship is drawn from where the world has it, in pixels, now and
    /// a tick ago.
    pub offset: (f32, f32),
    pub prev_offset: (f32, f32),
    /// How fast the offset is changing, pixels a tick.
    velocity: (f32, f32),
    /// The world's move of the ship last tick, pixels.
    last_step: Option<(f32, f32)>,
}

impl DrawnShip {
    /// Drawn as the world has it: a ship just shown, or one that jumped.
    pub fn new(rotation: u32) -> Self {
        let r = rotation % ROTATION_UNITS;
        Self {
            heading: r,
            prev_heading: r,
            offset: (0.0, 0.0),
            prev_offset: (0.0, 0.0),
            velocity: (0.0, 0.0),
            last_step: None,
        }
    }

    /// One tick.
    ///
    /// The drawn heading turns toward `rotation`, the reported one, the short way
    /// round: at `turn`, the ship's own turn rate in rotation units a tick, or
    /// faster when it is more than ten ticks of that behind, so it arrives in
    /// about the time between two reports. More than a quarter turn out (a warp,
    /// or reports lost) it is drawn there at once.
    ///
    /// `step` is how far the world moved the ship this tick, in pixels, or `None`
    /// when that was not flying (a bounce off a wall, which the drawn ship takes
    /// with it). A change from last tick's step is a report's correction, or a
    /// glide ending: the drawn ship does not take it at once but keeps its speed,
    /// and the spring takes it there.
    pub fn tick(&mut self, rotation: u32, turn: u32, step: Option<(f32, f32)>) {
        let n = ROTATION_UNITS as i64;
        let mut d = (rotation as i64 - self.heading as i64).rem_euclid(n);
        if d > n / 2 {
            d -= n;
        }
        if d.abs() > n / 4 {
            self.heading = rotation % ROTATION_UNITS;
            self.prev_heading = self.heading;
        } else {
            let rate = (turn as i64).max((d.abs() + EASE_TICKS - 1) / EASE_TICKS);
            self.prev_heading = self.heading;
            self.heading = (self.heading as i64 + d.clamp(-rate, rate)).rem_euclid(n) as u32;
        }

        self.prev_offset = self.offset;
        if let (Some(now), Some(last)) = (step, self.last_step) {
            self.velocity.0 -= now.0 - last.0;
            self.velocity.1 -= now.1 - last.1;
        }
        self.last_step = step;
        let spring = |o: &mut f32, v: &mut f32| {
            *v -= SPRING_RATE * SPRING_RATE * *o + 2.0 * SPRING_RATE * *v;
            *o += *v;
        };
        spring(&mut self.offset.0, &mut self.velocity.0);
        spring(&mut self.offset.1, &mut self.velocity.1);
        let far = self.offset.0.hypot(self.offset.1);
        if far > SPRING_REACH {
            let k = SPRING_REACH / far;
            self.offset = (self.offset.0 * k, self.offset.1 * k);
            self.velocity = (self.velocity.0 * k, self.velocity.1 * k);
        }
    }

    /// How far the ship is drawn from where the world has it, `alpha` of the way
    /// through the tick, in pixels.
    pub fn offset_at(&self, alpha: f32) -> (f32, f32) {
        let t = alpha.clamp(0.0, 1.0);
        let (a, b) = (self.prev_offset, self.offset);
        (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
    }
}

/// Whether `ship` is drawn through a [`DrawnShip`]: another player's ship, shown.
/// Your own (`me`) is drawn as the world has it, and a hidden ship's drawn state
/// is dropped, to start again from its report when it is next shown.
pub fn drawn_apart(ship: &Ship, me: u16) -> bool {
    ship.remote && ship.id != me && ship.is_alive()
}

/// Whether the report just placed (with [`World::place_remote`]) put `ship` down
/// anew, so that its [`DrawnShip`] starts again from it rather than easing round
/// or springing from before: the ship was not shown (`shown`, before the report),
/// or the report moved it from `before` at once, which only a jump does (64 px or
/// more, or the flash bit); a correction glides and leaves the ship where it was.
pub fn placed_anew(ship: &Ship, shown: bool, before: Pos) -> bool {
    ship.is_alive() && (!shown || ship.pos != before)
}

/// How far the world moved `ship` in the tick that raised `events`, in pixels, for
/// [`DrawnShip::tick`]; `None` when the drawn ship should not keep its own speed
/// through it: a bounce off a wall, which it takes as the world does; a move too
/// far to be flying (over 200 px); or `ridden`, the ship you ride as a turret,
/// whose drawn place springs out onto the world's and stays there, as you are
/// drawn.
pub fn drawn_step(ship: &Ship, events: &[Event], ridden: bool) -> Option<(f32, f32)> {
    let bounced = events
        .iter()
        .any(|e| matches!(e, Event::WallBounce { ship: id, .. } if *id == ship.id));
    let px = |d: i64| (d as f64 / oss_sim::fixed::POS_SCALE as f64) as f32;
    let step = (
        px(ship.pos.x - ship.prev_pos.x),
        px(ship.pos.y - ship.prev_pos.y),
    );
    let flying = !bounced && !ridden && step.0.abs() < 200.0 && step.1.abs() < 200.0;
    flying.then_some(step)
}

/// A [`ClockStep::Nudge`] or [`ClockStep::Hold`] is worked off by running the game
/// clock this many times slower or faster than the frames' own time for each tick
/// still owed: one part in 50, so a single tick takes half a second.
pub const CLOCK_SLEW: u32 = 50;

/// Most ticks owed that speed the working off up: at five, the clock runs one part
/// in ten fast or slow, dev13's average rate of a tick every ten.
pub const CLOCK_SLEW_MOST: u32 = 5;

/// The game time a frame `dt` long runs while `owed` is still to be worked off, and
/// what is owed after it. `owed` is in nanoseconds: positive is game time still to
/// run ahead, negative still to hold back.
///
/// Each frame takes `dt / CLOCK_SLEW` for every tick still owed, rounded up, up to
/// [`CLOCK_SLEW_MOST`] ticks: one tick owed goes at one part in 50, unseen, and
/// several go as fast as dev13 worked them off, at most a tenth of the frame's time
/// (a sixth of a tick at 60 frames a second), and never more than a fifth of a
/// tick in one frame, however long the frame (a tenth of a 30 fps frame would be a
/// third). At one part in 50 whatever was owed,
/// a clock several ticks out took five times as long to settle as before, with
/// every other ship carried forward by the wrong amount meanwhile. A whole tick
/// added or taken in one frame moved everything by 10 ms of motion in one picture,
/// a hitch the original client never shows: it never moves its own simulation to
/// follow the server's clock, and keeps the difference only to stamp and read
/// packets (nullspace `PlayerManager`, MIT).
pub fn clock_slew(dt: std::time::Duration, owed: i64) -> (std::time::Duration, i64) {
    let tick = TICK_NANOS as i64;
    let parts = owed
        .unsigned_abs()
        .div_ceil(tick as u64)
        .clamp(1, CLOCK_SLEW_MOST as u64) as u128;
    let most = (dt.as_nanos() * parts / CLOCK_SLEW as u128).min(TICK_NANOS as u128 / 5) as i64;
    let take = owed.clamp(-most, most);
    let run = dt.as_nanos() as i64 + take;
    (
        std::time::Duration::from_nanos(run.max(0) as u64),
        owed - take,
    )
}

/// A game tick, in nanoseconds.
const TICK_NANOS: u64 = 10_000_000;

/// Ticks already due to run, for [`clock_step`]'s `pending`: those in `due`, the
/// game time waiting to run, and those a correction still owes (`owed`, as for
/// [`clock_slew`]). Counted, a correction is not made again every ten ticks while
/// the last is still being worked off.
pub fn ticks_pending(due: std::time::Duration, owed: i64) -> i32 {
    (due.as_nanos() as i64 + owed).div_euclid(TICK_NANOS as i64) as i32
}

/// What a [`ClockStep`] does to `due`, the game time waiting to run, and `owed`,
/// what a correction still owes ([`clock_slew`]); returns the two after it. A nudge
/// or hold is owed and worked off over the frames that follow; a catch-up runs at
/// once, with what was owed; moving the clock drops both.
///
/// The sum is kept signed through a catch-up: a hold still owed (the game ahead)
/// stays owed past what is waiting to run. Taken off what was waiting and stopped
/// at nothing, the rest of the hold was forgiven and the catch-up's ticks added on
/// top, which left the game further ahead than before, to be held back from
/// nothing again.
pub fn apply_clock_step(
    step: ClockStep,
    due: std::time::Duration,
    owed: i64,
) -> (std::time::Duration, i64) {
    let tick = TICK_NANOS as i64;
    match step {
        ClockStep::Keep => (due, owed),
        ClockStep::Run(n) => {
            let total = due.as_nanos() as i64 + owed + n as i64 * tick;
            (
                std::time::Duration::from_nanos(total.max(0) as u64),
                total.min(0),
            )
        }
        ClockStep::Nudge => (due, owed + tick),
        ClockStep::Hold => (due, owed - tick),
        ClockStep::Jump => (std::time::Duration::ZERO, 0),
    }
}

/// A remote player's reported position, for [`World::set_remote_state`].
pub fn remote_state(p: &RemotePosition) -> RemoteState {
    RemoteState {
        x: p.x as i32,
        y: p.y as i32,
        x_speed: p.x_speed as i32,
        y_speed: p.y_speed as i32,
        direction: p.rotation % 40,
        toggles: p.status,
        bounty: p.bounty as u32,
        energy: p.energy.map(u32::from),
    }
}

/// How many ticks to carry a remote report forward when it is applied to a world
/// at `tick` (the simulation tick it is placed at, not the wall clock: the world
/// then steps on from there). `rtt_ms` is this client's round trip to the server.
///
/// As the original client does it ("lag time = ping + timediff"; nullspace
/// `GetTimestampDiff` and its callers, MIT): the time since the server stamped
/// the report, plus how old the report already was when the server got it (the
/// latency byte the server adds). A difference that is negative or implausibly
/// large (over 40 s) is replaced by a quarter of the round trip, at most 15 ticks.
/// Leaving the latency out showed every ship where it was one upload ago, and a
/// weapon report that arrived late put its ship back where it had fired from.
pub fn remote_age(tick: u32, p: &RemotePosition, rtt_ms: u64) -> u32 {
    let since = tick.wrapping_sub(p.server_ticks) as i32;
    let since = if (0..=4000).contains(&since) {
        since as u32
    } else {
        (rtt_ms / 40).min(15) as u32
    };
    since + p.c2s_latency as u32
}

/// How many ticks to carry the weapon in remote report `p` forward when it is
/// fired into a world at `tick`, for [`World::fire_remote`]: the time since the
/// server stamped the report, the latency byte, and this client's one-way ping,
/// in whole ticks rounded up. `rtt_ticks` is the round trip of the clock-sync
/// exchange, the measure the original client takes its ping from; none yet,
/// nothing is added.
///
/// As the original client does it (nullspace `WeaponManager::OnWeaponPacket`,
/// MIT): the three are summed as they are, and a total below zero means no
/// catching up. Unlike a position's age ([`remote_age`]), a stamp that is ahead
/// of the world or implausibly old is not replaced by a guess from the round
/// trip; [`World::fire_remote`] carries a shot forward at most a second.
pub fn shot_age(tick: u32, p: &RemotePosition, rtt_ticks: Option<u32>) -> u32 {
    let since = i64::from(tick.wrapping_sub(p.server_ticks) as i32);
    let ping = i64::from(rtt_ticks.map_or(0, |rtt| rtt.div_ceil(2)));
    let age = since + i64::from(p.c2s_latency) + ping;
    u32::try_from(age.max(0)).unwrap_or(u32::MAX)
}

/// The weapon in a weapon packet, for [`World::fire_remote`].
pub fn remote_weapon(w: WeaponInfo) -> Option<RemoteWeapon> {
    let kind = match w.kind() {
        weapon_type::BULLET => RemoteWeaponKind::Bullet,
        weapon_type::BOUNCE_BULLET => RemoteWeaponKind::BouncingBullet,
        weapon_type::BOMB => RemoteWeaponKind::Bomb,
        weapon_type::PROX_BOMB => RemoteWeaponKind::ProximityBomb,
        weapon_type::REPEL => RemoteWeaponKind::Repel,
        weapon_type::DECOY => RemoteWeaponKind::Decoy,
        weapon_type::BURST => RemoteWeaponKind::Burst,
        weapon_type::THOR => RemoteWeaponKind::Thor,
        _ => return None,
    };
    Some(RemoteWeapon {
        kind,
        level: w.level(),
        alternate: w.alternate(),
        shrap: w.shrap(),
        shrap_level: w.shrap_level(),
        shrap_bouncing: w.shrap_bouncing(),
    })
}

/// Your ship as a position packet. `weapon` is set when a weapon was fired.
pub fn own_position(ship: &Ship, weapon: Option<WeaponInfo>) -> OwnPosition {
    let p = ship.pos.pixels();
    let v = ship.vel.to_wire();
    let clamp16 = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    OwnPosition {
        x: clamp16(p.x),
        y: clamp16(p.y),
        x_speed: clamp16(v.x),
        y_speed: clamp16(v.y),
        rotation: ship.direction(),
        // oss-sim's toggle bits use the protocol's status layout.
        status: ship.toggles,
        bounty: ship.bounty.min(u16::MAX as u32) as u16,
        energy: ship.energy_points().clamp(0, i16::MAX as i32) as i16,
        weapon: weapon.unwrap_or_default(),
        dead: !ship.is_alive(),
    }
}

/// The weapon packet field for a weapon your ship fired this tick, if `event` is one.
pub fn weapon_for(event: &Event, ship: &Ship) -> Option<WeaponInfo> {
    let mut w = WeaponInfo::default();
    let shrap = |w: &mut WeaponInfo| {
        if ship.guns > 0 {
            w.set_shrap(ship.shrapnel.min(31));
            w.set_shrap_level(ship.guns - 1);
            w.set_shrap_bouncing(ship.has(cap::BOUNCING_BULLETS));
        }
    };
    match *event {
        Event::FiredGun {
            ship: id,
            level,
            multifire,
        } if id == ship.id => {
            w.set_kind(if ship.has(cap::BOUNCING_BULLETS) {
                weapon_type::BOUNCE_BULLET
            } else {
                weapon_type::BULLET
            });
            w.set_level(level.min(3));
            w.set_alternate(multifire);
        }
        Event::FiredBomb { ship: id, level } | Event::LaidMine { ship: id, level }
            if id == ship.id =>
        {
            w.set_kind(if ship.has(cap::PROXIMITY) {
                weapon_type::PROX_BOMB
            } else {
                weapon_type::BOMB
            });
            w.set_level(level.min(3));
            w.set_alternate(matches!(event, Event::LaidMine { .. }));
            shrap(&mut w);
        }
        Event::ThorFired { ship: id } if id == ship.id => {
            w.set_kind(weapon_type::THOR);
            shrap(&mut w);
        }
        Event::BurstFired { ship: id } if id == ship.id => w.set_kind(weapon_type::BURST),
        Event::DecoyLaunched { ship: id } if id == ship.id => w.set_kind(weapon_type::DECOY),
        Event::Repelled { ship: id, .. } if id == ship.id => w.set_kind(weapon_type::REPEL),
        _ => return None,
    }
    Some(w)
}

/// Whether your ship flashed in the tick that produced `events`: it warped (portal,
/// warp, wormhole), respawned, or came out of cloak. `ship` is your ship after that
/// tick, which still holds the tick's flash (the world clears it when the next tick
/// starts).
pub fn flashed(ship: &Ship, events: &[Event]) -> bool {
    ship.toggles & toggle::FLASH != 0
        || events.iter().any(|e| {
            matches!(*e, Event::Warped { ship: id, .. } | Event::Respawned { ship: id }
                if id == ship.id)
        })
}

/// Sends the position packets your ship's tick calls for, straight after the tick:
/// one per weapon it fired, and, if a flash is waiting (the ship flashed this tick,
/// see [`flashed`], or the server moved it, see [`Session::flash`]), the flash on
/// the first of them, or on a packet of its own when it fired nothing. A dead
/// ship's flash waits for its respawn. Not for a spectator.
///
/// The original client does not wait for the next regular update to show a warp
/// or a respawn: its spawn packet carries the flash bit and goes out well before
/// the next regular one was due. The packet restarts the regular interval, as a
/// weapon packet does, and as nullspace does.
///
/// `tick` is the tick the ship has reached, which every packet is stamped with
/// ([`Session::send_position_at`]).
pub fn report_tick(session: &mut Session, now_ms: u64, tick: u32, ship: &Ship, events: &[Event]) {
    if flashed(ship, events) {
        session.flash();
    }
    // The flash goes out through the session's latch alone, so it rides one
    // packet even when the tick fired more than one weapon.
    let position = |weapon| {
        let mut p = own_position(ship, weapon);
        p.status &= !toggle::FLASH;
        p
    };
    for e in events {
        if let Some(w) = weapon_for(e, ship) {
            session.send_position_at(now_ms, tick, &position(Some(w)));
        }
    }
    if session.flash_pending() && ship.is_alive() && session.state() == State::Playing {
        session.send_position_at(now_ms, tick, &position(None));
    }
}

/// A simulation world for the arena: its map and settings, seeded with the server's
/// green seed. Doors and bricks follow the server; the world doesn't place bricks.
pub fn arena_world(
    map_lvl: &[u8],
    settings: &ClientSettings,
    green_seed: u32,
) -> (World, Vec<MapObject>) {
    // The session never hands on a map that does not read as one (it ends the
    // visit instead), so a map that does not read is only an offline caller's
    // own bytes.
    arena_world_of(
        oss_formats::Level::parse(map_lvl).ok().as_ref(),
        settings,
        green_seed,
    )
}

/// [`arena_world`] for a map the caller has already read, so a caller that also
/// wants something else from the file (its tileset) reads it once. No map gives an
/// empty one.
pub fn arena_world_of(
    level: Option<&oss_formats::Level>,
    settings: &ClientSettings,
    green_seed: u32,
) -> (World, Vec<MapObject>) {
    let (map, objects) = match level {
        Some(level) => TileMap::from_entries(level_entries(level)),
        None => (TileMap::empty(), Vec::new()),
    };
    let mut world = World::new(
        map,
        ArenaSettings::from_client_settings(settings),
        green_seed,
    );
    world.prize_seed = green_seed;
    world.local_bricks = false;
    (world, objects)
}

/// A level's tiles in the order the servers apply them: those of any eLVL
/// `TILE` chunks first, then the file's own tile list, each in file order
/// (ASSS `mapdata.c` reads the chunks, then the list; so does
/// `Level::server_tile_grid`). Order matters because a large object covers
/// whatever was listed before it. The collision map used to take the file's
/// list alone, so walls kept in a `TILE` chunk -- which the security
/// checksum does count -- were not there to hit.
fn level_entries(level: &oss_formats::Level) -> Vec<(u16, u16, u8)> {
    let chunks = level.metadata.iter().flat_map(|m| &m.chunks);
    let mut out: Vec<(u16, u16, u8)> = chunks
        .filter_map(|c| match c {
            oss_formats::Chunk::TileData(d) => Some(oss_formats::lvl::parse_tile_list(d).0),
            _ => None,
        })
        .flatten()
        .map(|t| (t.x, t.y, t.tile))
        .collect();
    out.extend(level.tiles.iter().map(|t| (t.x, t.y, t.tile)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ship the world stops dead is drawn slowing to a stop and settling back
    /// onto the world's place, not stopping in one tick; never more than 12 px off,
    /// and with no swing back past it. A bounce is drawn as the world has it.
    #[test]
    fn another_ships_place_is_sprung_after_the_worlds() {
        let mut d = DrawnShip::new(0);
        for _ in 0..5 {
            d.tick(0, 0, Some((3.0, 0.0)));
        }
        assert_eq!(d.offset, (0.0, 0.0), "flying steadily: drawn where it is");
        let mut drawn = Vec::new();
        for _ in 0..60 {
            d.tick(0, 0, Some((0.0, 0.0)));
            drawn.push(d.offset.0);
        }
        // The drawn ship's speed over the first ticks: no sudden stop.
        let speeds: Vec<f32> = std::iter::once(drawn[0])
            .chain(drawn.windows(2).map(|w| w[1] - w[0]))
            .collect();
        assert!(speeds[0] > 2.0, "{speeds:?}");
        assert!(speeds.windows(2).take(5).all(|w| (w[0] - w[1]).abs() < 1.0));
        let peak = drawn.iter().cloned().fold(0.0, f32::max);
        assert!(peak > 3.0 && peak <= 12.0, "{peak}");
        assert!(drawn.iter().all(|o| *o >= 0.0), "never swings back past");
        assert!(drawn[59].abs() < 0.05, "settled: {}", drawn[59]);
        // A bounce is taken with the world, not sprung.
        let mut d = DrawnShip::new(0);
        d.tick(0, 0, Some((3.0, 0.0)));
        d.tick(0, 0, None);
        d.tick(0, 0, Some((-2.0, 0.0)));
        assert_eq!(d.offset, (0.0, 0.0));
    }

    /// The client's rules for which ships are drawn apart from the world, when a
    /// drawn ship starts again from a report, and what it springs from: on the real
    /// world's placement of other ships.
    #[test]
    fn which_ships_are_drawn_apart_and_when_they_start_again() {
        let mut map = TileMap::empty();
        for y in 0..1024 {
            map.set(600, y, 1);
        }
        let mut w = World::new(map, ArenaSettings::default(), 1);
        let me = 3;
        w.add_ship(me, 0, 0);
        let i = w.add_remote_ship(7, 0, 1);
        let at = |x, x_speed, toggles| RemoteState {
            x,
            y: 8000,
            x_speed,
            toggles,
            ..Default::default()
        };
        let place = |w: &mut World, st: &RemoteState| {
            let (shown, before) = (w.ships[i].is_alive(), w.ships[i].pos);
            w.set_remote_state(i, st, 0);
            placed_anew(&w.ships[i], shown, before)
        };
        // Not drawn apart until shown; never your own ship.
        assert!(!drawn_apart(&w.ships[i], me));
        let mine = w.ship_index(me).unwrap();
        assert!(!drawn_apart(&w.ships[mine], me));
        // Shown by its first report: starts again.
        assert!(place(&mut w, &at(8000, 0, 0)));
        assert!(drawn_apart(&w.ships[i], me));
        // A small correction glides: carried on.
        assert!(!place(&mut w, &at(8030, 0, 0)));
        // 64 px or more, or the flash bit, jumps: starts again.
        assert!(place(&mut w, &at(8100, 0, 0)));
        assert!(place(&mut w, &at(8104, 0, toggle::FLASH)));
        // Killed and hidden: not drawn apart, and a report kept hidden is not a
        // new start; the first one shown after is.
        let mut ev = Vec::new();
        w.kill_ship(7, me, &mut ev);
        assert!(!drawn_apart(&w.ships[i], me));
        assert!(!place(&mut w, &at(8104, 0, 0)));
        w.settings.enter_delay = 0;
        w.ships[i].state = oss_sim::ShipState::Dead {
            respawn_tick: w.tick,
        };
        assert!(place(&mut w, &at(8200, 0, 0)));

        // Flying: the world's step, in pixels, unless ridden.
        w.set_remote_state(i, &at(9500, 1000, toggle::FLASH), 0);
        let ev = w.step(&[]);
        assert_eq!(drawn_step(&w.ships[i], &ev, false), Some((1.0, 0.0)));
        assert_eq!(drawn_step(&w.ships[i], &ev, true), None, "ridden");
        // Into the wall at x = 9600: the bounce is taken as the world takes it.
        let mut bounced = false;
        for _ in 0..1000 {
            let ev = w.step(&[]);
            if ev.iter().any(|e| matches!(e, Event::WallBounce { .. })) {
                assert_eq!(drawn_step(&w.ships[i], &ev, false), None);
                bounced = true;
                break;
            }
            assert!(drawn_step(&w.ships[i], &ev, false).is_some());
        }
        assert!(bounced);
        // A move too far to be flying.
        w.ships[i].prev_pos = Pos::from_pixels(8000, 8000);
        assert_eq!(drawn_step(&w.ships[i], &[], false), None);
    }

    /// Each step's sums, and the one that went wrong: a catch-up while a hold is
    /// still owed keeps the hold, rather than forgiving it.
    #[test]
    fn a_clock_step_keeps_what_is_owed() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        let tick = 10_000_000i64;
        let due = ms(7);
        assert_eq!(apply_clock_step(ClockStep::Keep, due, 3), (due, 3));
        assert_eq!(apply_clock_step(ClockStep::Nudge, due, 0), (due, tick));
        assert_eq!(apply_clock_step(ClockStep::Hold, due, 0), (due, -tick));
        assert_eq!(apply_clock_step(ClockStep::Jump, due, -tick), (ms(0), 0));
        // Behind with a nudge owed: run at once, with the nudge.
        assert_eq!(
            apply_clock_step(ClockStep::Run(12), due, tick),
            (ms(7 + 10 + 120), 0)
        );
        // Ahead by 30 held back, then 15 behind: the hold is not forgiven.
        let (due, owed) = apply_clock_step(ClockStep::Run(15), due, -30 * tick);
        assert_eq!((due, owed), (ms(0), 7_000_000 - 15 * tick));
        assert_eq!(ticks_pending(due, owed), -15);
        // What is owed counts as already due, either way.
        assert_eq!(ticks_pending(ms(25), tick), 3);
        assert_eq!(ticks_pending(ms(5), -tick), -1);
    }

    /// A model of the frame loop around [`clock_step`], [`clock_slew`] and
    /// [`apply_clock_step`], in the order `Sandbox::update` runs them: the clock
    /// settles within two ticks of the server's and stays there, near as fast as
    /// dev13 did (which took 0.6-0.7 s for 9 ticks out, 3.2 s for 30, 1.3 s for 60
    /// ahead then 20 back), and no frame runs more than a tenth of its time fast or
    /// slow.
    #[test]
    fn the_game_clock_settles_after_the_servers_moves() {
        use std::time::Duration;
        let tick = Duration::from_millis(10);
        let frame = Duration::from_micros(16_667);
        // Seconds to settle after the last move, and the furthest a frame's game
        // time was from its own.
        let settle = |moves: &[(u64, i64)]| {
            let (mut due, mut owed, mut world, mut slewed) = (Duration::ZERO, 0i64, 0u32, 0u32);
            let (mut settled, mut longest) = (None, Duration::ZERO);
            let last = moves.iter().map(|m| m.0).max().unwrap_or(0);
            for f in 1..3000u32 {
                let wall = frame * f;
                let ms = wall.as_millis() as u64;
                let (run, left) = clock_slew(frame, owed);
                owed = left;
                due += run;
                let moved: i64 = moves.iter().filter(|m| ms >= m.0).map(|m| m.1).sum();
                let server = (ms as i64 / 10 + moved) as u32;
                let behind = server.wrapping_sub(world) as i32;
                let step = clock_step(behind, ticks_pending(due, owed), world.wrapping_sub(slewed));
                match step {
                    ClockStep::Nudge | ClockStep::Hold => slewed = world,
                    ClockStep::Jump => world = server,
                    _ => longest = longest.max(run.abs_diff(frame)),
                }
                (due, owed) = apply_clock_step(step, due, owed);
                while due >= tick {
                    due -= tick;
                    world += 1;
                }
                let out = server.wrapping_sub(world) as i32;
                if out.abs() > 2 {
                    settled = None;
                } else if ms >= last && settled.is_none() {
                    settled = Some((ms - last) as f64 / 1000.0);
                }
            }
            (settled.unwrap_or(f64::INFINITY), longest)
        };
        // Worked off at one part in 50 whatever was owed, these took 3.1, 3.2,
        // 13.5 and 15.5 s.
        for (moves, within) in [
            (vec![(10_000, -9)], 2.0),
            (vec![(10_000, 9)], 2.0),
            (vec![(10_000, -30)], 5.0),
            // A catch-up while the hold of the first move is still owed.
            (vec![(10_000, -60), (13_000, 20)], 3.0),
        ] {
            let (settled, longest) = settle(&moves);
            assert!(settled <= within, "{moves:?}: {settled} s");
            assert!(longest <= frame / 10, "{moves:?}: {longest:?}");
        }
    }

    /// A tick's correction is spread a fiftieth of each frame, either way, and
    /// adds up to exactly the tick.
    #[test]
    fn a_clock_correction_is_spread_over_frames() {
        use std::time::Duration;
        let tick = Duration::from_millis(10).as_nanos() as i64;
        let frame = Duration::from_micros(16_667);
        for sign in [1, -1] {
            let (mut owed, mut ran, mut frames) = (sign * tick, 0i64, 0);
            while owed != 0 {
                let (run, left) = clock_slew(frame, owed);
                let extra = run.as_nanos() as i64 - frame.as_nanos() as i64;
                assert!(extra.abs() <= frame.as_nanos() as i64 / 50, "{extra}");
                assert_eq!(extra.signum(), sign);
                ran += extra;
                owed = left;
                frames += 1;
            }
            assert_eq!(ran, sign * tick);
            assert_eq!(frames, 30, "half a second at 60 frames a second");
        }
        // Nothing owed: the frame's own time.
        assert_eq!(clock_slew(frame, 0), (frame, 0));
        // Several ticks owed go faster, a part in 50 for each, up to one in ten.
        for (ticks, parts) in [(2, 2), (3, 3), (5, 5), (9, 5), (30, 5)] {
            for sign in [1, -1] {
                let (run, _) = clock_slew(frame, sign * ticks * tick);
                let extra = run.as_nanos() as i64 - frame.as_nanos() as i64;
                assert_eq!(
                    extra,
                    sign * frame.as_nanos() as i64 * parts / 50,
                    "{ticks}"
                );
            }
        }
        // Never more than a fifth of a tick in one frame, however long it is.
        let slow = Duration::from_micros(33_333);
        let (run, _) = clock_slew(slow, -9 * tick);
        assert_eq!(slow.as_nanos() as i64 - run.as_nanos() as i64, tick / 5);
        // 1.5 ticks owed counts as two.
        let (run, _) = clock_slew(frame, tick * 3 / 2);
        assert_eq!(
            run.as_nanos() as i64 - frame.as_nanos() as i64,
            frame.as_nanos() as i64 * 2 / 50
        );
    }

    /// A report that turns the ship three rotation frames is drawn turning one
    /// frame at a time, at the ship's turn rate, and arrives before the next
    /// report; a large turn is drawn at once; north is crossed the short way round.
    #[test]
    fn another_ships_heading_is_eased_between_reports() {
        let mut d = DrawnShip::new(10_000);
        assert_eq!((d.heading, d.prev_heading), (10_000, 10_000));
        // Turning at 300 a tick, reported 11 ticks apart: 3300 in one report.
        let mut frames = vec![d.heading / 1000];
        for _ in 0..11 {
            d.tick(13_300, 300, None);
            frames.push(d.heading / 1000);
        }
        assert_eq!(d.heading, 13_300, "there by the next report");
        assert_eq!(d.prev_heading, 13_030);
        assert!(frames.windows(2).all(|w| w[1] - w[0] <= 1), "{frames:?}");
        // Further behind than ten ticks of turning: faster, to arrive in ten.
        let mut d = DrawnShip::new(0);
        d.tick(8_000, 100, None);
        assert_eq!(d.heading, 800);
        // Across north, the short way round.
        let mut d = DrawnShip::new(39_500);
        d.tick(500, 300, None);
        assert_eq!(d.heading, 39_800);
        d.tick(500, 300, None);
        assert_eq!(d.heading, 100);
        d.tick(500, 300, None);
        d.tick(500, 300, None);
        assert_eq!(d.heading, 500);
        // More than a quarter turn out: there at once, with nothing to blend.
        let mut d = DrawnShip::new(0);
        d.tick(20_000, 300, None);
        assert_eq!((d.heading, d.prev_heading), (20_000, 20_000));
    }

    /// Walls kept in an eLVL `TILE` chunk are walls to fly into, as they are
    /// squares in the security checksum.
    #[test]
    fn walls_in_an_elvl_tile_chunk_are_in_the_collision_map() {
        use oss_formats::{Chunk, Level, Metadata, TileEntry};
        let wall = |x, y, tile| TileEntry { x, y, tile };
        let mut chunk = Vec::new();
        for t in [wall(100, 200, 5), wall(300, 300, 1)] {
            chunk.extend_from_slice(&t.to_u32().to_le_bytes());
        }
        let level = Level {
            metadata: Some(Metadata {
                reserved: 0,
                chunks: vec![Chunk::TileData(chunk)],
            }),
            // Listed after the chunk, so the file's own tile wins its square.
            tiles: vec![wall(10, 20, 3), wall(300, 300, 7)],
            ..Default::default()
        };
        let bytes = level.to_bytes();
        let parsed = Level::parse(&bytes).unwrap();
        assert!(
            parsed.metadata.is_some(),
            "the chunk survives the round trip"
        );
        let (world, _) = arena_world(&bytes, &ClientSettings::default(), 0);
        assert_eq!(world.map.get(100, 200), 5, "from the chunk");
        assert_eq!(world.map.get(10, 20), 3, "from the file's list");
        assert_eq!(world.map.get(300, 300), 7, "the list after the chunk");
        let grid = parsed.server_tile_grid().0;
        for (x, y) in [(100, 200), (10, 20), (300, 300)] {
            assert_eq!(world.map.get(x, y), grid.get(x as u32, y as u32));
        }
    }

    /// Lag as the original client counts it: the time since the server stamped
    /// the report plus the latency byte; a nonsense difference falls back to a
    /// quarter of the round trip, at most 15 ticks.
    #[test]
    fn remote_age_adds_the_latency_byte() {
        let p = RemotePosition {
            server_ticks: 1_000,
            c2s_latency: 6,
            ..Default::default()
        };
        assert_eq!(remote_age(1_009, &p, 120), 9 + 6);
        // The world's tick a little behind the stamp: a quarter of the round trip.
        assert_eq!(remote_age(998, &p, 120), 3 + 6);
        assert_eq!(remote_age(998, &p, 2_000), 15 + 6);
        // Implausibly old.
        assert_eq!(remote_age(1_000 + 4_001, &p, 0), 6);
    }

    /// A shot is carried forward by its report's age and this client's one-way
    /// ping, rounded up to a tick: 2 ticks for a 30 ms round trip.
    #[test]
    fn a_shot_is_aged_by_its_report_and_the_one_way_ping() {
        let p = RemotePosition {
            server_ticks: 1_000,
            c2s_latency: 6,
            ..Default::default()
        };
        assert_eq!(shot_age(1_009, &p, None), 9 + 6);
        assert_eq!(shot_age(1_009, &p, Some(0)), 9 + 6);
        assert_eq!(shot_age(1_009, &p, Some(3)), 9 + 6 + 2);
        assert_eq!(shot_age(1_009, &p, Some(20)), 9 + 6 + 10);
        // A stamp ahead of the world counts against the rest, as it is, with
        // no guess from the round trip in its place.
        assert_eq!(shot_age(998, &p, Some(3)), 6);
        assert_eq!(shot_age(990, &p, Some(3)), 0);
    }

    /// A recording sink the test can read back while the session still holds it.
    #[derive(Clone, Default)]
    struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A session in an arena as player 7, recording what it sends into the sink.
    fn playing() -> (crate::Session, Sink) {
        let mut s = crate::Session::new(crate::SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        s.players.insert(
            7,
            crate::Player {
                pid: 7,
                name: "me".into(),
                squad: String::new(),
                ship: 0,
                freq: 0,
                kill_points: 0,
                flag_points: 0,
                wins: 0,
                losses: 0,
                flags: 0,
                attached_to: -1,
                position: None,
            },
        );
        s.pid = Some(7);
        let sink = Sink::default();
        let rec = crate::replay::Recorder::new(Box::new(sink.clone()), 0, &[]).unwrap();
        s.record_to(rec, 0);
        (s, sink)
    }

    /// The position packets sent so far: (x, status, weapon field).
    fn sent(sink: &Sink) -> Vec<(i16, u8, u16)> {
        let bytes = sink.0.lock().unwrap().clone();
        let player = crate::replay::Player::from_bytes(&bytes).unwrap();
        player
            .replay
            .records
            .iter()
            .filter(|r| r.kind == oss_formats::replay::RecordKind::ClientPacket)
            .filter(|r| r.data.first() == Some(&0x03))
            .map(|r| {
                let d = &r.data;
                (
                    i16::from_le_bytes([d[12], d[13]]),
                    d[11],
                    u16::from_le_bytes([d[20], d[21]]),
                )
            })
            .collect()
    }

    fn flashes(sink: &Sink) -> usize {
        sent(sink)
            .iter()
            .filter(|p| p.1 & oss_proto::position::status::FLASH != 0)
            .count()
    }

    /// A world with your ship (id 7) at rest at (2000, 2000).
    fn world() -> World {
        let mut w = World::new(TileMap::empty(), ArenaSettings::default(), 1);
        w.prize_seed = 0;
        w.add_ship(7, 0, 0);
        w.ships[0].pos = oss_sim::Pos::from_pixels(2000, 2000);
        w.ships[0].vel = oss_sim::Vel::default();
        w
    }

    fn input(f: impl FnOnce(&mut oss_sim::ShipInput)) -> [oss_sim::ShipInput; 1] {
        let mut i = oss_sim::ShipInput::default();
        f(&mut i);
        [i]
    }

    /// Steps the world one tick at `now_ms` and reports it, as the client does.
    fn tick(
        w: &mut World,
        s: &mut crate::Session,
        now_ms: u64,
        i: [oss_sim::ShipInput; 1],
    ) -> Vec<Event> {
        let ev = w.step(&i);
        let tick = s.server_ticks(now_ms);
        report_tick(s, now_ms, tick, &w.ships[0], &ev);
        ev
    }

    /// Checks the packets after a flash at `at_ms`: `before` packets went out
    /// earlier, exactly one more went out at once carrying the flash, and the
    /// next regular update, one interval later, does not carry it.
    fn one_flash_then_routine(
        w: &mut World,
        s: &mut crate::Session,
        sink: &Sink,
        before: usize,
        at_ms: u64,
    ) {
        let after = sent(sink);
        assert_eq!(after.len(), before + 1, "exactly one packet at once");
        assert_eq!(flashes(sink), 1, "and it alone carries the flash");
        assert_ne!(after[before].1 & oss_proto::position::status::FLASH, 0);
        // The flash packet restarts the regular interval, as a weapon packet does.
        let interval = u64::from(s.position_interval());
        assert!(!s.position_due(at_ms + (interval - 1) * 10));
        let next = at_ms + interval * 10;
        assert!(s.position_due(next));
        w.step(&input(|_| {}));
        s.send_position(next, &own_position(&w.ships[0], None));
        let after = sent(sink);
        assert_eq!(after.len(), before + 2);
        assert_eq!(
            after[before + 1].1 & oss_proto::position::status::FLASH,
            0,
            "the next regular update has no flash"
        );
        assert_eq!(flashes(sink), 1);
    }

    /// A portal warp puts one packet on the wire at once, at the portal, with the
    /// flash bit (the simulation clears its own flash at the next tick, before the
    /// next regular update, so that one alone never carried it).
    #[test]
    fn a_warp_is_sent_at_once_with_the_flash() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].items.portals = 1;
        tick(&mut w, &mut s, 1_000, input(|i| i.portal = true));
        s.send_position(1_000, &own_position(&w.ships[0], None));
        assert_eq!(sent(&sink).len(), 1);
        w.ships[0].pos = oss_sim::Pos::from_pixels(6000, 6000);
        let ev = tick(&mut w, &mut s, 1_040, input(|i| i.warp = true));
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::Warped { ship: 7, .. }))
        );
        assert_eq!(sent(&sink).last().unwrap().0, 2000, "sent from the portal");
        one_flash_then_routine(&mut w, &mut s, &sink, 1, 1_040);
    }

    /// A respawn is sent at once with the flash, from the spawn point; the dead
    /// ship's own updates before it carry no flash.
    #[test]
    fn a_respawn_is_sent_at_once_with_the_flash() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].state = oss_sim::ShipState::Dead {
            respawn_tick: w.tick.wrapping_add(3),
        };
        s.send_position(1_000, &own_position(&w.ships[0], None));
        assert_eq!(sent(&sink)[0].0, -1, "a dead ship reports no position");
        tick(&mut w, &mut s, 1_010, input(|_| {}));
        tick(&mut w, &mut s, 1_020, input(|_| {}));
        assert_eq!(sent(&sink).len(), 1, "nothing while still dead");
        let mut respawned = false;
        for n in 0..3 {
            let ev = tick(&mut w, &mut s, 1_030 + n * 10, input(|_| {}));
            if ev.iter().any(|e| matches!(e, Event::Respawned { ship: 7 })) {
                respawned = true;
                assert!(w.ships[0].is_alive());
                assert_ne!(sent(&sink).last().unwrap().0, -1, "sent alive");
                one_flash_then_routine(&mut w, &mut s, &sink, 1, 1_030 + n * 10);
                break;
            }
        }
        assert!(respawned);
    }

    /// Switching cloak off flashes the ship: one packet at once with the flash.
    #[test]
    fn uncloaking_is_sent_at_once_with_the_flash() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].caps |= cap::CLOAK;
        w.ships[0].toggles |= toggle::CLOAK;
        s.send_position(1_000, &own_position(&w.ships[0], None));
        tick(&mut w, &mut s, 1_030, input(|i| i.toggle_cloak = true));
        assert_eq!(w.ships[0].toggles & toggle::CLOAK, 0);
        one_flash_then_routine(&mut w, &mut s, &sink, 1, 1_030);
    }

    /// Firing out of cloak: the weapon packet carries the flash, and no second
    /// packet is sent for it.
    #[test]
    fn firing_out_of_cloak_flashes_on_the_weapon_packet() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].guns = 1;
        w.ships[0].caps |= cap::CLOAK;
        w.ships[0].toggles |= toggle::CLOAK;
        s.send_position(1_000, &own_position(&w.ships[0], None));
        let ev = tick(&mut w, &mut s, 1_030, input(|i| i.gun = true));
        assert!(
            ev.iter()
                .any(|e| matches!(e, Event::FiredGun { ship: 7, .. }))
        );
        let after = sent(&sink);
        assert_eq!(after.len(), 2, "the weapon packet only");
        assert_ne!(after[1].2, 0, "it carries the weapon");
        assert_ne!(after[1].1 & oss_proto::position::status::FLASH, 0);
        assert_eq!(flashes(&sink), 1);
    }

    /// Without a flash, a tick sends nothing of its own and the regular updates
    /// keep their interval. A flash a caller puts in the status itself is sent as
    /// given, and does not leave one waiting.
    #[test]
    fn no_flash_no_extra_packet() {
        let (mut s, sink) = playing();
        let mut w = world();
        s.send_position(1_000, &own_position(&w.ships[0], None));
        let interval = u64::from(s.position_interval());
        for n in 1..interval {
            tick(&mut w, &mut s, 1_000 + n * 10, input(|i| i.forward = true));
            assert!(!s.position_due(1_000 + n * 10));
        }
        assert_eq!(sent(&sink).len(), 1);
        assert_eq!(flashes(&sink), 0);
        assert!(s.position_due(1_000 + interval * 10));
        let mut p = own_position(&w.ships[0], None);
        p.status |= oss_proto::position::status::FLASH;
        s.send_position(1_000 + interval * 10, &p);
        assert_eq!(flashes(&sink), 1);
        assert!(!s.flash_pending());
    }

    /// Two weapons in a flash tick: both go out, the flash on the first only.
    #[test]
    fn two_weapons_in_a_flash_tick_flash_once() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].guns = 1;
        w.ships[0].toggles |= toggle::FLASH;
        let events = [
            Event::FiredGun {
                ship: 7,
                level: 0,
                multifire: false,
            },
            Event::Repelled {
                ship: 7,
                pos: w.ships[0].pos,
            },
        ];
        let tick = s.server_ticks(1_000);
        report_tick(&mut s, 1_000, tick, &w.ships[0], &events);
        let after = sent(&sink);
        assert_eq!(after.len(), 2, "one packet per weapon, none of its own");
        assert!(after.iter().all(|p| p.2 != 0));
        assert_ne!(after[0].1 & oss_proto::position::status::FLASH, 0);
        assert_eq!(flashes(&sink), 1);
    }

    /// A move the ship's own toggles do not show still flashes: the wormhole
    /// reports `Warped` without setting the flash toggle. Another ship's events do
    /// not count.
    #[test]
    fn a_warped_event_alone_flashes() {
        let w = world();
        let me = &w.ships[0];
        assert_eq!(me.toggles & toggle::FLASH, 0);
        let to = oss_sim::Pos::from_pixels(500, 500);
        let warped = |ship| Event::Warped {
            ship,
            from: me.pos,
            to,
        };
        assert!(flashed(me, &[warped(7)]));
        assert!(flashed(me, &[Event::Respawned { ship: 7 }]));
        assert!(!flashed(me, &[warped(8), Event::Respawned { ship: 8 }]));
        assert!(!flashed(me, &[]));
    }

    /// A flash in the same server tick as a regular update still goes out at once,
    /// stamped one tick later so the server takes it as newer.
    #[test]
    fn a_flash_in_the_tick_of_a_regular_update_is_stamped_after_it() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].items.portals = 1;
        tick(&mut w, &mut s, 1_000, input(|i| i.portal = true));
        s.send_position(1_005, &own_position(&w.ships[0], None));
        let routine = s.last_position_ticks.unwrap();
        tick(&mut w, &mut s, 1_005, input(|i| i.warp = true));
        assert_eq!(sent(&sink).len(), 2);
        assert_eq!(flashes(&sink), 1);
        assert_eq!(s.last_position_ticks, Some(routine.wrapping_add(1)));
    }

    /// A flash while the ship is dead (it warped or uncloaked in the tick it was
    /// killed, or the server reset it) puts nothing on the wire and stays off the
    /// dead ship's own updates; the respawn's packet carries it, once.
    #[test]
    fn a_dead_ship_holds_its_flash_for_the_respawn() {
        let (mut s, sink) = playing();
        let mut w = world();
        w.ships[0].state = oss_sim::ShipState::Dead {
            respawn_tick: w.tick.wrapping_add(20),
        };
        s.flash();
        tick(&mut w, &mut s, 1_000, input(|_| {}));
        assert!(sent(&sink).is_empty(), "no packet for a dead ship's flash");
        let mut p = own_position(&w.ships[0], None);
        p.status |= oss_proto::position::status::FLASH;
        s.send_position(1_010, &p);
        assert_eq!(sent(&sink)[0].0, -1);
        assert_eq!(flashes(&sink), 0, "a dead ship's update never flashes");
        assert!(s.flash_pending());
        let mut n = 2;
        while !w.ships[0].is_alive() {
            tick(&mut w, &mut s, 1_000 + n * 10, input(|_| {}));
            n += 1;
        }
        assert_eq!(sent(&sink).len(), 2);
        assert_eq!(flashes(&sink), 1);
    }

    /// Outside an arena the flash waits for the first packet that is sent.
    #[test]
    fn a_flash_waits_while_not_playing() {
        let (mut s, sink) = playing();
        let mut w = world();
        s.state = State::Connecting;
        w.ships[0].items.portals = 1;
        tick(&mut w, &mut s, 1_000, input(|i| i.portal = true));
        tick(&mut w, &mut s, 1_010, input(|i| i.warp = true));
        assert!(sent(&sink).is_empty());
        assert!(s.flash_pending());
        s.state = State::Playing;
        s.send_position(1_100, &own_position(&w.ships[0], None));
        assert_eq!(flashes(&sink), 1);
        assert!(!s.flash_pending());
    }

    #[test]
    fn reports_ship_and_weapons() {
        let mut ship = Ship::new(3, 0, 0, &oss_sim::STOCK_SHIP);
        ship.pos = oss_sim::Pos::from_pixels(8000, 9000);
        ship.vel = oss_sim::Vel::from_wire(-300, 120);
        ship.rotation = 25_400;
        ship.guns = 2;
        ship.caps |= cap::BOUNCING_BULLETS;
        let p = own_position(&ship, None);
        assert_eq!(
            (p.x, p.y, p.x_speed, p.y_speed, p.rotation),
            (8000, 9000, -300, 120, 25)
        );
        let w = weapon_for(
            &Event::FiredGun {
                ship: 3,
                level: 1,
                multifire: true,
            },
            &ship,
        )
        .unwrap();
        assert_eq!(
            (w.kind(), w.level(), w.alternate()),
            (weapon_type::BOUNCE_BULLET, 1, true)
        );
        assert!(
            weapon_for(
                &Event::FiredGun {
                    ship: 4,
                    level: 1,
                    multifire: true
                },
                &ship
            )
            .is_none()
        );
        let w = weapon_for(&Event::LaidMine { ship: 3, level: 0 }, &ship).unwrap();
        assert_eq!((w.kind(), w.alternate()), (weapon_type::BOMB, true));
        let r = remote_weapon(w).unwrap();
        assert_eq!((r.kind, r.alternate), (RemoteWeaponKind::Bomb, true));
        assert!(remote_weapon(WeaponInfo::default()).is_none());
    }

    /// After a long frame (entering an arena took 1.1 s here, 85 ticks behind with
    /// 25 already due), all of it is caught up at once instead of a tick in ten.
    #[test]
    fn a_clock_left_behind_catches_up_at_once() {
        assert_eq!(clock_step(85, 25, 0), ClockStep::Run(60));
        assert_eq!(clock_step(85, 85, 0), ClockStep::Keep, "already due");
        assert_eq!(clock_step(11, 0, 0), ClockStep::Run(11));
    }

    /// A small difference is nudged a tick at a time, no more than one in ten, so
    /// the clock's own wobble never shows; ahead is always held back that way.
    #[test]
    fn a_small_difference_is_nudged() {
        assert_eq!(clock_step(10, 0, 10), ClockStep::Nudge);
        assert_eq!(clock_step(10, 0, 9), ClockStep::Keep);
        assert_eq!(
            clock_step(2, 0, 50),
            ClockStep::Keep,
            "within the dead band"
        );
        assert_eq!(clock_step(-50, 0, 10), ClockStep::Hold);
        assert_eq!(clock_step(-50, 0, 3), ClockStep::Keep);
    }

    /// Too far out either way, the clock is moved.
    #[test]
    fn a_clock_far_out_jumps() {
        assert_eq!(clock_step(201, 0, 0), ClockStep::Jump);
        assert_eq!(clock_step(201, 201, 0), ClockStep::Jump, "even if due");
        assert_eq!(clock_step(-201, 0, 0), ClockStep::Jump);
        assert_eq!(clock_step(200, 0, 0), ClockStep::Run(200));
    }

    /// The game's frame loop as `Sandbox::update` runs it, with a simulated
    /// machine: each tick costs `tick_ms` and each frame `frame_ms` more. One
    /// stall of 1.1 s at 5 s. Returns when the clock was moved, the longest
    /// frame, and how far behind the world ended.
    fn machine(tick_ms: f64, frame_ms: f64, budget: bool) -> (Vec<f64>, f64, i32) {
        const TICK_MS: f64 = 10.0;
        const MAX_TICKS_PER_FRAME: u32 = 25;
        let (mut wall, mut tick, mut acc, mut slew) = (0.0f64, 0u32, 0.0f64, 0u32);
        let (mut jumps, mut longest, mut last_frame) = (Vec::new(), 0.0f64, frame_ms);
        let mut stalled = false;
        while wall < 60_000.0 {
            let mut dt = last_frame;
            if !stalled && wall >= 5_000.0 {
                stalled = true;
                dt += 1_100.0;
            }
            wall += dt;
            let target = (wall / TICK_MS) as u32;
            acc += dt.min(250.0);
            let pending = (acc / TICK_MS) as i32;
            let behind = target.wrapping_sub(tick) as i32;
            let mut ran = 0u32;
            match clock_step(behind, pending, tick.wrapping_sub(slew)) {
                ClockStep::Keep => {}
                ClockStep::Run(n) => {
                    acc += n as f64 * TICK_MS;
                    // The catch-up, before the network is read; one tick left
                    // for the frame's own pass.
                    let mut spent = 0.0;
                    while acc >= 2.0 * TICK_MS
                        && (if budget {
                            catch_up_continues(
                                ran,
                                std::time::Duration::from_secs_f64(spent / 1000.0),
                            )
                        } else {
                            ran < CLOCK_JUMP
                        })
                    {
                        acc -= TICK_MS;
                        tick += 1;
                        ran += 1;
                        spent += tick_ms;
                    }
                }
                ClockStep::Nudge => {
                    slew = tick;
                    acc += TICK_MS;
                }
                ClockStep::Hold => {
                    slew = tick;
                    acc = (acc - TICK_MS).max(0.0);
                }
                ClockStep::Jump => {
                    jumps.push(wall);
                    tick = target;
                    acc = 0.0;
                }
            }
            let mut normal = 0;
            while acc >= TICK_MS && normal < MAX_TICKS_PER_FRAME {
                acc -= TICK_MS;
                tick += 1;
                normal += 1;
            }
            last_frame = frame_ms + (ran + normal) as f64 * tick_ms;
            longest = longest.max(last_frame);
        }
        (
            jumps,
            longest,
            ((wall / TICK_MS) as u32).wrapping_sub(tick) as i32,
        )
    }

    /// A machine that runs the simulation easily catches a stall up at once and
    /// never moves the clock.
    #[test]
    fn a_fast_machine_catches_a_stall_up_at_once() {
        let (jumps, longest, behind) = machine(0.2, 5.0, true);
        assert!(jumps.is_empty(), "{jumps:?}");
        assert!(longest < 60.0, "longest frame {longest} ms");
        assert!(behind.abs() <= 3, "{behind} behind at the end");
    }

    /// A slow machine that can just keep pace (8 ms a tick) works a stall off
    /// without moving the clock, in frames no longer than the budget allows.
    #[test]
    fn a_slow_machine_that_keeps_pace_never_jumps() {
        let (jumps, longest, behind) = machine(8.0, 5.0, true);
        assert!(jumps.is_empty(), "{jumps:?}");
        assert!(
            longest <= 100.0 + 8.0 + 25.0 * 8.0 + 5.0,
            "longest frame {longest} ms"
        );
        assert!(behind.abs() <= 3, "{behind} behind at the end");
    }

    /// A machine that can't keep pace (12 ms a tick) falls behind whatever is
    /// done, so the clock has to move now and then (here every 11 s or so); but
    /// its frames stay short, where catching up without a limit made them two
    /// seconds long.
    #[test]
    fn a_machine_that_cant_keep_pace_keeps_short_frames() {
        let (jumps, longest, _) = machine(12.0, 5.0, true);
        let gaps: Vec<f64> = jumps.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            gaps.iter().all(|g| *g >= 5_000.0),
            "jumps {} apart",
            gaps.iter().fold(f64::MAX, |a, b| a.min(*b))
        );
        assert!(
            longest <= 100.0 + 12.0 + 25.0 * 12.0 + 5.0,
            "longest frame {longest} ms"
        );
    }

    /// Each packet carries the tick its position belongs to, not the clock when
    /// the frame sends it; one not newer than the last goes out a tick after it.
    #[test]
    fn packets_are_stamped_with_their_tick() {
        let mut s = Session::new(crate::SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        let now_ms = 5_000_000;
        let clock = s.server_ticks(now_ms);
        s.send_position_at(now_ms, clock - 7, &OwnPosition::default());
        assert_eq!(s.last_position_ticks, Some(clock - 7));
        s.send_position_at(now_ms, clock - 7, &OwnPosition::default());
        assert_eq!(s.last_position_ticks, Some(clock - 6), "a tick after");
        s.send_position_at(now_ms, clock - 2, &OwnPosition::default());
        assert_eq!(s.last_position_ticks, Some(clock - 2));
    }

    /// The regular update is due by the same tick count its stamps use: a world a
    /// few ticks behind the session clock neither sends a packet a tick nor waits
    /// longer than the interval.
    #[test]
    fn the_regular_update_is_due_on_the_stamps_clock() {
        let mut s = Session::new(crate::SessionConfig::default(), 0, 1);
        s.state = State::Playing;
        let interval = s.position_interval();
        let now_ms = 5_000_000;
        let world = s.server_ticks(now_ms) - 9;
        s.send_position_at(now_ms, world, &OwnPosition::default());
        assert!(!s.position_due_at(world + interval - 1));
        assert!(s.position_due_at(world + interval));
    }
}
