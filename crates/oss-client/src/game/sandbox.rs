//! The in-game screen: offline (the sandbox) or online (a zone through
//! [`Online`]).
//!
//! The simulation runs at a fixed 100 Hz; rendering runs as fast as the display allows
//! and interpolates positions between the last two ticks. Online, your ship is
//! simulated here and reported to the server; other ships follow their position
//! packets and their weapons are recreated locally.

use std::time::{Duration, Instant};

use oss_assets::AssetDirs;
use oss_proto::objects::layer;
use oss_session::sim::{
    ClockStep, DrawnShip, apply_clock_step, arena_world_of, catch_up_continues, clock_slew,
    clock_step, drawn_apart, drawn_step, own_position, placed_anew, remote_age, remote_state,
    remote_weapon, report_tick, shot_age, ticks_pending,
};
use oss_session::{SPECTATOR, SessionEvent, chat_type};
use oss_sim::{
    ArenaSettings, Event, MapObject, Pos, Prize, ProjectileKind, Ship, ShipInput, ShipState,
    TileMap, World, toggle,
};
use winit::keyboard::KeyCode;

use super::art::{self, Art};
use super::balls::{BallAction, BallPlayer, BallRules, Balls};
use super::chat::{self, ChatContext, ChatLog, ChatPlayer, Line, Message};
use super::flags::{self, Flags, Toucher};
use super::hud::{self, RadarCache};
use super::input::{Action, InputState, Stroke, TickPresses};
use super::lvz::{Lvz, ScreenRefs};
use super::online::Online;
use super::start_spots::Rect;
use super::statbox::{self, StatBox};
use super::view::{self, Canvas, color};
use crate::audio::Audio;
use crate::gfx::{Renderer, StarParams, TextureId};

mod arenas;
mod commands;
mod help;
mod menu;
mod music;
mod safety;
mod sounds;

const TICK: Duration = Duration::from_millis(10);
/// Most sim ticks run per frame before we give up catching up (e.g. after a stall).
const MAX_TICKS_PER_FRAME: u32 = 25;
/// Spectator camera speed, pixels per second.
const SPEC_SPEED: f32 = 1200.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectKind {
    BulletExplosion,
    BombExplosion,
    EmpExplosion,
    ShipExplosion,
    Warp,
    Repel,
    Exhaust,
    RocketExhaust,
}

impl EffectKind {
    /// (frame width, frame height, duration seconds)
    pub fn params(self) -> (u32, u32, f32) {
        match self {
            EffectKind::BulletExplosion => (16, 16, 0.4),
            EffectKind::BombExplosion => (80, 80, 1.25),
            EffectKind::EmpExplosion => (80, 80, 0.5),
            EffectKind::ShipExplosion => (48, 48, 0.8),
            EffectKind::Warp => (48, 48, 0.5),
            EffectKind::Repel => (96, 96, 0.5),
            EffectKind::Exhaust => (16, 16, 0.3),
            EffectKind::RocketExhaust => (24, 24, 0.3),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Effect {
    pub kind: EffectKind,
    /// Centre in game pixels.
    pub x: f32,
    pub y: f32,
    pub start: f32,
}

pub struct Sandbox {
    pub(super) world: World,
    /// Your ship's id in `world` (your player id online).
    me_id: u16,
    pub(super) objects: Vec<MapObject>,
    pub(super) art: Art,
    pub(super) atlas: TextureId,
    /// What the atlas was built from, to rebuild it when an LVZ replaces a sheet.
    asset_dirs: AssetDirs,
    tileset: Option<Vec<u8>>,
    pub(super) radar: Option<RadarCache>,
    /// Bumped whenever doors or bricks change, so the radar image is rebuilt.
    pub(super) map_revision: u64,
    /// Online: the server moved us to another arena and its map hasn't arrived yet.
    arena_change: bool,
    statbox: StatBox,
    /// Bottom-right of the stat box as last drawn (an LVZ anchor, and where the
    /// F12 frame-rate line starts looking for clear space). `(0.0, 0.0)` while the
    /// player list is hidden.
    pub(super) statbox_corner: (f32, f32),
    pub(super) lvz: Lvz,
    pub(super) flags: Flags,
    pub(super) balls: Balls,
    /// The chat box, its log and its history.
    pub(super) chat: ChatLog,
    /// The last player you killed and the last who killed you (,
    /// ).
    last_killed: Option<String>,
    last_killer: Option<String>,
    /// The zone's news file, wrapped into lines, and whether it is on screen.
    news: Vec<String>,
    news_open: bool,
    news_scroll: usize,
    /// The F1 help pages are up, and which one.
    help_open: bool,
    help_page: usize,
    /// How many pages the help came to when it was last drawn, which depends on
    /// the screen as well as the file: a page too tall goes on over two.
    help_count: usize,
    /// The key table, for the help page to read the player's own keys out of.
    /// Copied from the live one while the help is open, which is when it is read.
    bindings: super::input::Bindings,
    /// Macro keys: binding and the line they send.
    pub macros: Vec<(super::input::Binding, String)>,
    /// Accessibility: colour palette and extra interface scale.
    pub palette: super::palette::PaletteKind,
    pub ui_scale_extra: f32,
    /// The ship you're attached to as a turret.
    attached_to: Option<u16>,
    /// Every turret in the arena: rider → host.
    attachments: std::collections::BTreeMap<u16, u16>,
    /// Players wearing a crown (king of the hill).
    crowned: std::collections::BTreeSet<u16>,
    /// When your crown runs out (world tick).
    crown_deadline: Option<u32>,
    pub(super) ball_rules: BallRules,
    /// When your carried flags will be dropped (game clock), if timed.
    flag_deadline: Option<f32>,
    /// Flags were dropped because the server went quiet (once per silence).
    dropped_for_silence: bool,
    /// Screen shake after a bomb hit you (`Bomb:JitterTime`): seconds left.
    jitter_left: f32,
    /// LVZ screen anchors for this frame.
    pub(super) screen_refs: ScreenRefs,
    /// The line drawn above the radar this frame (clock and map square). Built once
    /// because reference point 9 is the top-left of this very run, so the anchor and
    /// the drawing have to be the same string.
    pub(super) radar_line: String,
    /// World tick of the last clock correction (online).
    slew_tick: u32,
    /// Game time a clock correction still owes, in nanoseconds: positive to run
    /// ahead, negative to hold back ([`clock_slew`]).
    slew: i64,
    /// Presses of the ship's keys waiting for a tick to read them: a frame that
    /// runs none leaves them for the next.
    presses: TickPresses,
    /// How other players' ships are drawn, by id: their headings eased between
    /// reports, their places sprung. Drawing only; the world keeps what the
    /// reports said.
    drawn: std::collections::HashMap<u16, DrawnShip>,
    /// One bit per ship id, set for the ships drawn apart this tick, so that
    /// `drawn` can drop the others in one pass. Kept so it is not made afresh
    /// every tick; all clear between ticks.
    drawn_ids: Vec<u64>,
    /// The log has said this machine can't run the simulation at full speed.
    said_slow: bool,
    brick_count: usize,
    last: Instant,
    acc: Duration,
    /// Seconds since the game started, for animations, effect lifetimes and
    /// screen objects: `played` as an `f32`, which is what they read.
    pub(super) clock: f32,
    /// The running total `clock` is read from. Summed in a `Duration`, which
    /// is exact, rather than in the `f32` itself: at a high frame rate each
    /// frame's step falls below the `f32`'s resolution once the clock is a few
    /// hours old, and it then stops advancing altogether (at 3,000 frames a
    /// second, after about 2.3 hours), freezing every animation and leaving
    /// every effect on screen for good.
    played: Duration,
    pub(super) effects: Vec<Effect>,
    pub(super) menu: bool,
    pub(super) fps_view: hud::FpsView,
    /// The zone's arena list, while it is on screen (Esc then A, or `?arena`).
    arena_list: Option<arenas::ArenaList>,
    /// The ship F11 goes back to after spectating.
    last_ship: u8,
    pub(super) big_radar: bool,
    fps: FpsCounter,
    /// The player asked to leave. In SubSpace and Continuum the menu's Q goes back
    /// to the front end rather than ending the program, and it waits until you have
    /// half your energy, so that quitting cannot dodge a death.
    leaving: bool,
    /// `Misc:SafetyLimit`: hundredths left on a safe tile; zero or less is no
    /// count running (see `sandbox/safety.rs`).
    safety_left: i32,
    /// What remains of the flag game's loop, in hundredths; zero or less is not
    /// playing (see `sandbox/music.rs`).
    victory_music_left: i32,
    /// The music channel may be playing (so a stop is sent).
    music_on: bool,
    /// Your rocket's burn is looping (see `sandbox/sounds.rs`).
    rocket_sound: bool,
    /// `?alarm`: private messages sound the alarm.
    alarm: bool,
    /// Bricks the server has reported, by id, with the server tick each went
    /// down: each sounds once.
    seen_bricks: std::collections::HashMap<u16, u32>,
    /// The blink log, when asked for (`--blink-log`; see [`super::blink_log`]).
    pub blink: Option<super::blink_log::BlinkLogFile>,
    /// The wait is over: the app takes you back to the front end.
    pub leave: bool,
    /// The player chose Options in the menu; the app opens the settings window.
    pub open_settings: bool,
    /// The player asked for a screenshot; the app saves the next frame.
    pub screenshot_request: bool,
    /// A new password for the player went to the zone
    /// ([`chat::changes_own_password`]); the app deletes the saved one.
    pub password_changed: bool,
    /// Pixel scale (game pixel → physical pixels), a quarter from 1 to 8.
    pub scale: f32,
    audio: Option<Audio>,
    net: Option<Online>,
    /// Where the Esc menu's rows were drawn last frame, and the keystroke each
    /// one answers to. Filled as the menu is drawn, so a row can never be
    /// somewhere other than where it is shown.
    menu_spots: Vec<(Rect, Stroke)>,
    /// Watching instead of flying (online spectator mode).
    pub(super) spectating: bool,
    spec_cam: (f32, f32),
    /// Spectating: the player the camera follows.
    spec_follow: Option<u16>,
    /// Spectating with X-radar on (End), unless `Spectator:NoXRadar`.
    spec_xradar: bool,
    /// Testing aid: steer toward the nearest enemy and shoot (overrides the keys
    /// whenever an enemy is alive).
    pub aim_bot: bool,
    /// Testing aid (`--send`): lines to type at the given clock times, soonest last
    /// so they pop off the end. They go through [`Sandbox::send_chat_line`], the same
    /// path a typed line takes, so a scripted `?go` is a real `?go`.
    pub scripted: Vec<(f32, String)>,
    /// The fly-under tiles in view, as the tile pass meets them: their screen
    /// position and id, drawn over the ships later in the frame. Kept here so
    /// the list is not made afresh every frame.
    pub(super) fly_under: std::cell::Cell<Vec<(f32, f32, u8)>>,
    /// The names drawn beside other ships this frame, kept for the same reason.
    pub(super) labels: std::cell::Cell<ShipLabels>,
    /// The stat box as last laid out, with what it was laid out from.
    statbox_cache: Option<StatboxCache>,
}

/// Drops from `drawn` every ship that is not drawn apart this tick
/// ([`drawn_apart`]), in one pass over `ships` and one over `drawn`. `ids` holds
/// a bit per ship id, all clear going in and coming out.
///
/// The same as keeping an id when the ship the world holds under it is drawn
/// apart. Another player's ship has an id no other ship in the world has: it
/// enters only through [`World::add_remote_ship`], which first takes out any
/// ship with that id. Only your own id can be held twice, and a ship with your
/// id is never drawn apart.
fn keep_drawn(
    drawn: &mut std::collections::HashMap<u16, DrawnShip>,
    ids: &mut Vec<u64>,
    ships: &[Ship],
    me: u16,
) {
    ids.resize(1 << 10, 0);
    let bit = |id: u16| (usize::from(id >> 6), 1u64 << (id & 63));
    for ship in ships.iter().filter(|s| drawn_apart(s, me)) {
        let (word, mask) = bit(ship.id);
        ids[word] |= mask;
    }
    drawn.retain(|&id, _| {
        let (word, mask) = bit(id);
        ids[word] & mask != 0
    });
    for ship in ships.iter().filter(|s| drawn_apart(s, me)) {
        ids[usize::from(ship.id >> 6)] = 0;
    }
}

/// The names drawn beside other ships in one frame: where each goes, in what
/// colour, and which part of `text` it is.
#[derive(Default)]
pub(super) struct ShipLabels {
    pub at: Vec<(f32, f32, u32, std::ops::Range<usize>)>,
    pub text: String,
}

/// A stat box layout and everything [`StatBox::layout`] made it from: whose
/// view, the box's own state going in, and the players. The layout is a
/// function of those alone, so while all three are as they were it is the
/// same layout, and so is the box's state coming out.
struct StatboxCache {
    viewer: i16,
    before: StatBox,
    entries: Vec<statbox::Entry>,
    after: StatBox,
    layout: Option<statbox::Layout>,
}

/// A player as the stat box lists them.
fn statbox_entry(p: &oss_session::Player) -> statbox::Entry {
    statbox::Entry {
        pid: p.pid,
        name: p.name.clone(),
        squad: p.squad.clone(),
        spectator: p.ship == SPECTATOR,
        freq: p.freq,
        kill_points: p.kill_points,
        flag_points: p.flag_points,
        wins: p.wins,
        losses: p.losses,
        flags: p.flags,
    }
}

/// Whether `e` is [`statbox_entry`] of `p`, every field, without building it.
fn is_statbox_entry(e: &statbox::Entry, p: &oss_session::Player) -> bool {
    let statbox::Entry {
        pid,
        name,
        squad,
        spectator,
        freq,
        kill_points,
        flag_points,
        wins,
        losses,
        flags,
    } = e;
    *pid == p.pid
        && *name == p.name
        && *squad == p.squad
        && *spectator == (p.ship == SPECTATOR)
        && *freq == p.freq
        && *kill_points == p.kill_points
        && *flag_points == p.flag_points
        && *wins == p.wins
        && *losses == p.losses
        && *flags == p.flags
}

/// Sounds the game uses, loaded up front: one left out is read, decoded and
/// resampled on the game's thread the first time it plays, which for `goal`
/// was several milliseconds in the middle of play.
const SOUNDS: &[&str] = &[
    "gun1", "gun2", "gun3", "gun4", "bomb1", "bomb2", "bomb3", "bomb4", "ebomb1", "ebomb2",
    "ebomb3", "ebomb4", "mine1", "mine2", "mine3", "mine4", "explode0", "explode1", "explode2",
    "ebombex", "bounce", "warp", "multion", "multioff", "thrust", "rev", "prize", "repel", "burst",
    "thor", "decoy", "rocket1", "stealth", "cloak", "xradar", "antiwarp", "off", "warppnt", "flag",
    "goal", "victory", "victoryl", "hum", "wall", "rocket2", "alarm", "throw", "ballbnc", "catch",
];

/// Distance (pixels) at which positional sounds fade out completely.
const HEARING_RANGE: f32 = 1200.0;

fn time_seed() -> u32 {
    // Under `--bench` the same on every run, like everything else it draws.
    if crate::clock::is_fixed() {
        return 1;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ d.as_secs() as u32)
        .unwrap_or(1)
}

impl Sandbox {
    /// Offline: fly `ship` around `level_bytes` with stock settings.
    pub fn new(
        renderer: &mut Renderer,
        dir: &AssetDirs,
        level_bytes: &[u8],
        ship: u8,
        scale: f32,
        audio: Option<Audio>,
    ) -> Result<Self, String> {
        let level = oss_formats::Level::parse(level_bytes).map_err(|e| format!("map: {e}"))?;
        let (map, objects) = TileMap::from_entries(level.tiles.iter().map(|t| (t.x, t.y, t.tile)));
        let mut world = World::new(map, ArenaSettings::sandbox(), time_seed());
        world.add_ship(0, ship.min(7), 0);
        let tileset = level.tileset.as_ref().map(|t| t.bytes.as_slice());
        let mut s = Self::build(
            renderer, dir, tileset, world, objects, 0, scale, audio, None,
        )?;
        s.last_ship = ship.min(7);
        s.message(
            "Welcome to the Open SubSpace sandbox. Type to chat, Esc for the menu.",
            color::GREEN,
        );
        Ok(s)
    }

    /// Online: the arena `net` has finished entering.
    /// The address of the zone this game is connected to, if it is online.
    /// A redirect changes it.
    pub fn zone_address(&self) -> Option<&str> {
        self.net.as_ref().map(|n| n.connection().0)
    }

    pub fn new_online(
        renderer: &mut Renderer,
        dir: &AssetDirs,
        mut net: Online,
        scale: f32,
        audio: Option<Audio>,
    ) -> Result<Self, String> {
        let (_, map_bytes) = net.map.clone().ok_or("no map")?;
        let settings = net.session.settings().cloned().ok_or("no settings")?;
        let green_seed = net.seeds.map_or(0, |s| s.0);
        let level = oss_formats::Level::parse(&map_bytes).ok();
        let (mut world, objects) = arena_world_of(level.as_ref(), &settings, green_seed);
        // Online the world counts the server's ticks, so doors and greens line up with
        // everyone else's.
        world.set_tick(net.session.server_ticks(net.now_ms()));
        world.player_count = Some(net.session.players().count() as u32);
        if let Some((_, door_seed, timestamp)) = net.seeds {
            world.sync_doors(door_seed, timestamp);
        }
        let me = net.session.me().cloned().ok_or("not in an arena")?;
        // Playing a replay you're a spectator; the recorder is one of the remote ships.
        let replay = net.is_replay();
        let me_id = if replay { REPLAY_VIEWER } else { me.pid as u16 };
        // Spawn where the arena says for your team.
        if let Some((center, radius)) = spawn_area(&settings, me.freq as u16) {
            world.spawn_center = center;
            world.spawn_radius = radius;
        }
        for p in net.session.players() {
            if (replay || p.pid != me.pid) && p.ship != SPECTATOR {
                world.add_remote_ship(p.pid as u16, p.ship, p.freq as u16);
            }
        }
        let own_ship = if replay { SPECTATOR } else { me.ship };
        add_own_ship(&mut world, me_id, own_ship, me.freq as u16);
        let tileset = level
            .as_ref()
            .and_then(|l| l.tileset.as_ref())
            .map(|t| t.bytes.as_slice());
        let spectating = own_ship == SPECTATOR;
        // ASSS-style servers start everyone as a spectator and ignore the ship in the
        // arena request; ask for the one we want. The ship appears when the server
        // confirms with a ship change.
        let wanted = net.session.config().ship;
        if !replay && wanted != SPECTATOR && me.ship != wanted {
            net.session.set_ship(wanted);
        }
        if let Some(freq) = net.freq.filter(|&f| f != me.freq && !replay) {
            net.session.set_freq(freq);
        }
        let arena = net
            .session
            .config()
            .arena
            .clone()
            .unwrap_or_else(|| "(public)".into());
        net.flush();
        let files = std::mem::take(&mut net.files);
        // Anything the zone said while the connecting screen was up, which had
        // nowhere to show it.
        let early_chat = net.take_early_chat();
        let mut s = Self::build(
            renderer,
            dir,
            tileset,
            world,
            objects,
            me_id,
            scale,
            audio,
            Some(net),
        )?;
        for (name, data) in files {
            s.load_lvz(&name, &data);
        }
        for ev in early_chat {
            if let SessionEvent::Chat {
                kind, name, text, ..
            } = ev
            {
                s.chat_message(kind, name, text);
            }
        }
        s.spectating = spectating;
        s.last_ship = [own_ship, wanted]
            .into_iter()
            .find(|&k| k != SPECTATOR)
            .unwrap_or(0);
        s.spec_cam = (8192.0, 8192.0);
        if s.is_replay() {
            s.message(
                "Playing a replay. Arrows move the camera, Ctrl follows the stat box selection.",
                color::GREEN,
            );
        } else {
            s.message(
                format!("Entered arena {arena}. Type to chat, Esc for the menu."),
                color::GREEN,
            );
            // Said here as well as in `?status`, because a session that quietly
            // fell back to VIE is exactly the thing a player should not have to
            // think to ask about.
            if let Some(line) = s.connection_line() {
                s.message(line, color::GREEN);
            }
        }
        Ok(s)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        renderer: &mut Renderer,
        dir: &AssetDirs,
        tileset: Option<&[u8]>,
        world: World,
        objects: Vec<MapObject>,
        me_id: u16,
        scale: f32,
        mut audio: Option<Audio>,
        net: Option<Online>,
    ) -> Result<Self, String> {
        if let Some(a) = audio.as_mut() {
            a.preload(SOUNDS);
            // The chat sounds, `bong1` to `bong32`.
            let bongs: Vec<String> = (1..=32).map(|n| format!("bong{n}")).collect();
            a.preload(&bongs.iter().map(String::as_str).collect::<Vec<_>>());
        }
        let (art, (width, height), atlas_pixels) = art::load(dir, tileset)?;
        let atlas = renderer.create_texture(width, height, &atlas_pixels);
        // Turf flags sit on the map's flag tiles, numbered in file order.
        let flag_tiles = objects
            .iter()
            .filter(|o| o.id == oss_sim::tile::FLAG)
            .map(|o| (o.x as i32, o.y as i32))
            .collect();
        let mut s = Self {
            menu_spots: Vec::new(),
            world,
            me_id,
            objects,
            art,
            atlas,
            asset_dirs: dir.clone(),
            tileset: tileset.map(<[u8]>::to_vec),
            radar: None,
            map_revision: 0,
            arena_change: false,
            statbox: StatBox::default(),
            statbox_corner: (0.0, 0.0),
            lvz: Lvz::default(),
            flags: Flags::new(flag_tiles),
            flag_deadline: None,
            dropped_for_silence: false,
            jitter_left: 0.0,
            balls: Balls::default(),
            attached_to: None,
            attachments: Default::default(),
            chat: ChatLog::default(),
            last_killed: None,
            last_killer: None,
            news: Vec::new(),
            news_open: false,
            news_scroll: 0,
            help_open: false,
            help_page: 0,
            help_count: 0,
            bindings: Default::default(),
            macros: Vec::new(),
            palette: Default::default(),
            ui_scale_extra: 0.0,
            crowned: Default::default(),
            crown_deadline: None,
            ball_rules: net
                .as_ref()
                .and_then(|n| n.session.settings())
                .map(|cs| BallRules::from_arena(&ArenaSettings::from_client_settings(cs)))
                .unwrap_or_default(),
            screen_refs: [(0.0, 0.0); 12],
            radar_line: String::new(),
            slew_tick: 0,
            slew: 0,
            presses: TickPresses::default(),
            drawn: Default::default(),
            drawn_ids: Vec::new(),
            said_slow: false,
            brick_count: 0,
            last: crate::clock::now(),
            acc: Duration::ZERO,
            clock: 0.0,
            played: Duration::ZERO,
            effects: Vec::new(),
            menu: false,
            fps_view: Default::default(),
            arena_list: None,
            last_ship: 0,
            big_radar: false,
            fps: FpsCounter::default(),
            leaving: false,
            safety_left: 0,
            victory_music_left: 0,
            music_on: false,
            rocket_sound: false,
            alarm: false,
            seen_bricks: Default::default(),
            blink: None,
            leave: false,
            open_settings: false,
            screenshot_request: false,
            password_changed: false,
            scale: crate::config::to_quarter(scale).clamp(1.0, crate::config::SCALE_MAX),
            audio,
            net,
            spectating: false,
            spec_cam: (8192.0, 8192.0),
            spec_follow: None,
            spec_xradar: false,
            aim_bot: false,
            scripted: Vec::new(),
            fly_under: Default::default(),
            labels: Default::default(),
            statbox_cache: None,
        };
        if s.me().is_alive() {
            s.spawn_warp_effect();
        }
        Ok(s)
    }

    pub(super) fn me_index(&self) -> usize {
        self.world.ship_index(self.me_id).unwrap_or(0)
    }

    pub(super) fn me(&self) -> &Ship {
        &self.world.ships[self.me_index()]
    }

    /// Writes the label Continuum shows beside another player's ship onto `out`: a
    /// crown if they wear one, their name, and their bounty in brackets. False,
    /// writing nothing, when no player has that ship's id.
    ///
    /// The bounty is the ship's own. That is the ship the world holds under its
    /// id, because another player's ship only ever enters the world through
    /// [`World::add_remote_ship`], which first takes out any ship with that id.
    pub(super) fn write_player_label(&self, ship: &Ship, out: &mut String) -> bool {
        use std::fmt::Write as _;
        let Some(p) = self
            .net
            .as_ref()
            .and_then(|n| n.session.player(ship.id as i16))
        else {
            return false;
        };
        let crown = if self.crowned.contains(&ship.id) {
            "^"
        } else {
            ""
        };
        let _ = write!(out, "{crown}{}({})", p.name, ship.bounty);
        true
    }

    pub(super) fn online(&self) -> bool {
        self.net.is_some()
    }

    pub(super) fn fps(&self) -> f32 {
        self.fps.fps
    }

    /// The round trip to the zone, online and not in a replay, once one has
    /// been measured.
    ///
    /// Taken from the clock-sync exchange: the client asks the zone for its
    /// time and times the answer, which is a real request and reply, to 10 ms.
    /// Not from the connection's smoothed estimate, which starts at an assumed
    /// 200 ms and moves an eighth of the way per acknowledged reliable packet,
    /// so a few seconds in it read 279 ms against a zone on the same machine.
    ///
    /// **It holds still on a steady line, and that is the original's ping.** The
    /// exchange runs every 5 s, the original client's own interval (nullspace
    /// `kSyncDelay`, 500 ticks, MIT), and is timed in whole ticks of 10 ms, so the
    /// number can change only every 5 s and only in 10 ms steps: a home line
    /// whose round trip wanders a few milliseconds shows the same figure for
    /// minutes. Asking more often would measure what the original does not.
    pub(super) fn ping_ms(&self) -> Option<u64> {
        Some(u64::from(self.sync_rtt_ticks()?) * 10)
    }

    /// The round trip of the last clock-sync exchange, in ticks, online and not
    /// in a replay: see [`Self::ping_ms`].
    fn sync_rtt_ticks(&self) -> Option<u32> {
        let net = self.net.as_ref().filter(|n| !n.is_replay())?;
        net.session.connection().sync_rtt_ticks()
    }

    /// Camera centre (game pixels) for the current frame.
    fn camera(&self, alpha: f32) -> (f32, f32) {
        if self.spectating {
            if let Some(ship) = self.followed() {
                return self.drawn_pos(ship, alpha);
            }
            return self.spec_cam;
        }
        let me = self.me();
        let (x, y) = view::lerp_pos(me.prev_pos, me.pos, alpha);
        let (dx, dy) = self.jitter();
        (x + dx, y + dy)
    }

    /// How far the camera moves in this tick while it follows a ship, yours or
    /// the one you are spectating ([`Canvas::cam_step`]); `None` for the free
    /// spectator camera, which the keys move between ticks.
    fn cam_step(&self) -> Option<(f32, f32)> {
        if self.spectating && self.followed().is_none() {
            return None;
        }
        let (from, to) = (self.camera(0.0), self.camera(1.0));
        Some((to.0 - from.0, to.1 - from.1))
    }

    /// `Bomb:JitterTime` screen shake: as in nullspace, up to 2 tiles, fading over
    /// the jitter time.
    fn jitter(&self) -> (f32, f32) {
        let total = self.jitter_time();
        if self.jitter_left <= 0.0 || total <= 0.0 {
            return (0.0, 0.0);
        }
        let strength = self.jitter_left / total;
        let reach = total.min(2.0) * 16.0 * strength;
        let t = self.world.tick as f32;
        ((t * 0.75).sin() * reach, (t * 0.63).sin() * reach)
    }

    /// `Bomb:JitterTime` in seconds (0 offline).
    fn jitter_time(&self) -> f32 {
        self.net
            .as_ref()
            .and_then(|n| n.session.settings())
            .map_or(0.0, |cs| cs.jitter_time().max(0) as f32 / 100.0)
    }

    /// Moves your team's spawn area for `freq` (see [`spawn_area`]).
    fn place_spawn(&mut self, freq: u16) {
        let area = self
            .net
            .as_ref()
            .and_then(|n| n.session.settings())
            .and_then(|cs| spawn_area(cs, freq));
        (self.world.spawn_center, self.world.spawn_radius) = area.unwrap_or((
            (512, 512),
            self.world.settings.warp_radius_limit.clamp(3, 512) as i32,
        ));
    }

    /// The artwork this screen draws with, for a window drawn over it (the
    /// settings).
    pub fn artwork(&self) -> (&Art, TextureId) {
        (&self.art, self.atlas)
    }

    /// The window got the focus back: `Misc:ActivateAppShutdownTime` shuts your
    /// engine down for a moment, so switching back in can't be used to dodge.
    pub fn refocused(&mut self) {
        let Some(ticks) = self
            .net
            .as_ref()
            .and_then(|n| n.session.settings())
            .map(|s| s.activate_app_shutdown_time())
            .filter(|t| *t > 0)
        else {
            return;
        };
        if self.spectating || !self.me().is_alive() {
            return;
        }
        let i = self.me_index();
        let until = self.world.tick.wrapping_add(ticks as u32);
        let ship = &mut self.world.ships[i];
        // Keep a longer shutdown (an EMP hit) if one is running.
        ship.shutdown_end_tick = oss_sim::ship::later(ship.shutdown_end_tick, until);
    }

    /// `Spectator:NoXRadar`: spectators may not use X-radar (allowed offline).
    fn spec_xradar_allowed(&self) -> bool {
        self.net
            .as_ref()
            .and_then(|n| n.session.settings())
            .is_none_or(|s| s.no_xradar() == 0)
    }

    /// Spectators toggle X-radar with the X-radar key, as in Continuum.
    fn toggle_spec_xradar(&mut self) {
        if !self.spec_xradar_allowed() {
            self.spec_xradar = false;
            self.message("Spectators can't use X-radar in this arena.", color::YELLOW);
            return;
        }
        self.spec_xradar = !self.spec_xradar;
        self.sound(if self.spec_xradar { "xradar" } else { "off" }, 0.8, None);
    }

    /// Whether you see cloaked and stealthed ships: your ship's X-radar, or a
    /// spectator's.
    pub(super) fn xradar(&self) -> bool {
        if self.spectating {
            self.spec_xradar && self.spec_xradar_allowed()
        } else {
            self.me().is_on(toggle::XRADAR)
        }
    }

    /// The ship being followed while spectating, if it's in play.
    fn followed(&self) -> Option<&Ship> {
        let id = self.spec_follow?;
        self.world
            .ships
            .iter()
            .find(|s| s.id == id && s.id != self.me_id)
    }

    /// Starts (or with `None`, stops) following a player while spectating. Only
    /// players in a ship can be followed; the server is asked for their extra data.
    fn follow(&mut self, pid: Option<u16>) {
        let pid = pid.filter(|&p| p != self.me_id && self.world.ship_index(p).is_some());
        if pid == self.spec_follow {
            return;
        }
        if pid.is_none()
            && let Some(ship) = self.followed()
        {
            // Carry on from where the followed ship was.
            self.spec_cam = ship.pos.to_f32();
        }
        self.spec_follow = pid;
        if let Some(net) = self.net.as_mut() {
            net.session.spectate(pid.map_or(-1, |p| p as i16));
            net.flush();
        }
    }

    pub fn message(&mut self, text: impl Into<String>, color: u32) {
        let text = text.into();
        log::debug!("message: {text}");
        self.chat.push(Message::local(text, color));
    }

    /// Adds a chat line that arrived (or was echoed) as chat type `kind`.
    fn chat_message(&mut self, kind: u8, sender: Option<String>, text: impl Into<String>) {
        let text = text.into();
        log::debug!("message: {text}");
        self.chat.push(Message::received(kind, sender, text));
    }

    fn spawn_warp_effect(&mut self) {
        let (x, y) = self.me().pos.to_f32();
        self.effect(EffectKind::Warp, x, y);
        self.sound("warp", 1.0, None);
    }

    fn effect(&mut self, kind: EffectKind, x: f32, y: f32) {
        self.effects.push(Effect {
            kind,
            x,
            y,
            start: self.clock,
        });
    }

    /// Plays a sound; with a position it is attenuated and panned relative to you.
    fn sound(&mut self, name: &str, gain: f32, at: Option<Pos>) {
        let (mut gain, mut pan) = (gain, 0.0);
        if let Some(p) = at {
            let (x, y) = p.to_f32();
            let (mx, my) = self.camera(0.0);
            let (dx, dy) = (x - mx, y - my);
            gain *= (1.0 - (dx * dx + dy * dy).sqrt() / HEARING_RANGE).max(0.0);
            pan = (dx / 600.0).clamp(-0.8, 0.8);
        }
        if let Some(a) = self.audio.as_mut() {
            a.play(name, gain, pan);
        }
    }

    /// Handles UI keys, the network and advances the simulation to the current time.
    pub fn update(&mut self, input: &mut InputState) {
        let now = crate::clock::now();
        let dt = now
            .saturating_duration_since(self.last)
            .min(Duration::from_millis(250));
        self.last = now;
        self.played += dt;
        self.clock = self.played.as_secs_f32();
        self.fps.frame(now);
        while self.scripted.last().is_some_and(|(t, _)| self.clock >= *t) {
            if let Some((_, line)) = self.scripted.pop() {
                log::info!("--send: {line}");
                self.send_chat_line(&line);
            }
        }

        let mut edges = input.take_edges();
        let mods = (input.shift(), input.ctrl());
        // With nothing on the chat line a key the game uses is the game's, so its
        // character is dropped; once the line has something on it the same key types
        // (nullspace `OnCharacter`). The key that typed each character rides on the
        // same keystroke all the way from the window event, so this holds on any
        // keyboard layout — and only the character goes, never the key, so a key
        // that is both still does its other job.
        let typing = !self.chat.input.is_empty();
        let strokes: Vec<Stroke> = input
            .take_strokes()
            .into_iter()
            .map(|mut s| {
                let game_key = s.key.is_some_and(|k| {
                    input.key_is_bound(k, mods.0, mods.1) || self.is_macro_key(k, mods)
                });
                if !typing && game_key {
                    s.text = None;
                }
                s
            })
            .collect();
        self.ui_input(&mut edges, &strokes, mods);
        // While the menu is up the keys that type are the menu's, so they must
        // not fly the ship -- but the ones that type nothing still do: the
        // arrows, Shift, Ctrl, Tab and the rest. Continuum's own change log:
        // "Message history (ESC) displays more chat, and you can fly while it
        // is on". The chat line's rule already draws exactly that line between
        // the two kinds of key, so the menu borrows it.
        input.set_typing(self.menu || !self.chat.input.is_empty());
        // The help shows the player's own keys, so it reads the live table. Copied
        // only while it is open, which is the only time anything looks at it.
        if self.help_open && self.bindings != input.bindings {
            self.bindings.clone_from(&input.bindings);
        }
        self.big_radar = !self.menu && input.action_held(Action::BigRadar);
        if self.spectating
            && !self.menu
            && self.chat.input.is_empty()
            && edges.contains(&Action::XRadar)
        {
            self.toggle_spec_xradar();
        }
        if self.spectating && self.chat.input.is_empty() {
            let step = SPEC_SPEED * dt.as_secs_f32() * if input.shift() { 3.0 } else { 1.0 };
            let (dx, dy) = (
                input.action_held(Action::Right) as i32 as f32
                    - input.action_held(Action::Left) as i32 as f32,
                input.action_held(Action::Backward) as i32 as f32
                    - input.action_held(Action::Forward) as i32 as f32,
            );
            if dx != 0.0 || dy != 0.0 {
                // Moving the camera stops following.
                self.follow(None);
                self.spec_cam.0 = (self.spec_cam.0 + dx * step).clamp(0.0, 16384.0);
                self.spec_cam.1 = (self.spec_cam.1 + dy * step).clamp(0.0, 16384.0);
            } else if input.action_held(Action::Gun) || input.action_held(Action::Bomb) {
                // As in Continuum: fire follows the player selected in the stat box.
                let target = self.statbox.selected().map(|p| p as u16);
                if target.is_some() && target != self.spec_follow {
                    self.follow(target);
                }
            }
        }
        if !self.spectating && self.spec_follow.is_some() {
            self.spec_follow = None;
        }
        // --attach: once you're both in ships.
        let host = self.net.as_ref().and_then(|n| {
            let name = n.attach.as_ref()?;
            n.session
                .players()
                .find(|p| p.name.eq_ignore_ascii_case(name) && p.ship != SPECTATOR)
                .map(|p| p.pid)
        });
        if !self.spectating
            && self.me().is_alive()
            && let Some(pid) = host
            && let Some(n) = self.net.as_mut()
        {
            n.attach = None;
            n.session.attach(pid);
            n.flush();
        }
        // --follow: once that player is in a ship.
        let wanted = self.net.as_ref().and_then(|n| {
            let name = n.follow.as_ref()?;
            n.session
                .players()
                .find(|p| p.name.eq_ignore_ascii_case(name) && p.ship != SPECTATOR)
                .map(|p| p.pid as u16)
        });
        if self.spectating
            && let Some(pid) = wanted
        {
            if let Some(n) = self.net.as_mut() {
                n.follow = None;
            }
            self.follow(Some(pid));
        }
        match self.followed().map(|s| s.pos.to_f32()) {
            // The server sends what's near your (camera) position, so keep it on them.
            Some(at) => self.spec_cam = at,
            // They left or went to spectator mode.
            None if self.spec_follow.is_some() => self.spec_follow = None,
            None => {}
        }

        let (run, owed) = clock_slew(dt, self.slew);
        self.slew = owed;
        self.acc += run;
        // Behind the server after a long frame: catch up before the reports that
        // piled up meanwhile are placed. Placed first, they were placed at a time
        // the world had already passed, and the catch-up then carried every ship
        // on past where it was.
        let mut ticks = 0;
        if let ClockStep::Run(_) = self.sync_clock() {
            ticks += self.run_ticks(None, u32::MAX);
        }
        self.pump_network();

        if self.leaving && self.can_leave() {
            self.leave = true;
        }
        // Whatever the screen and the menus left of this frame's presses waits
        // for the ship's next tick, which may be a frame or two away.
        self.presses.carry(&edges);
        ticks += self.run_ticks(Some(input), MAX_TICKS_PER_FRAME);
        self.step_safety(ticks);
        self.step_victory_music(ticks);
        self.send_position_if_due();
        // The report leaves now, with any shots the ticks queued, as the original
        // client hands a position packet to the socket as it builds it (nullspace
        // `SendPositionPacket`, MIT). Until this they left only through the flush
        // at the end of `check_flags`, which returns before it while flags are
        // hidden (the first seconds in an arena), so they waited for the next frame.
        if let Some(net) = self.net.as_mut() {
            net.flush();
        }
        self.check_flags();
        if self.world.tick / 100 != (self.world.tick.wrapping_sub(ticks)) / 100 {
            let me = self.me();
            log::debug!(
                "tick {} alive {} energy {} ships {} projectiles {}",
                self.world.tick,
                me.is_alive(),
                me.energy_points(),
                self.world.ships.len(),
                self.world.projectiles.len()
            );
        }
        let clock = self.clock;
        self.effects.retain(|e| clock - e.start < e.kind.params().2);
        self.lvz.expire(clock);
        self.jitter_left = (self.jitter_left - dt.as_secs_f32()).max(0.0);
        self.update_engine_sound(input.action_held(Action::Afterburner));
        if let Some(b) = self.blink.as_mut() {
            b.log.frame_ran();
        }
    }

    /// Runs the ticks due, at most `max` of them; returns how many ran. The rest
    /// run next frame: thrown away, they left the world behind the server, and
    /// too far behind, `sync_clock` moves the clock instead.
    ///
    /// With no `input` the ticks are a catch-up after a stall and run with no keys
    /// down: nothing the player held meanwhile happened, and a held fire key
    /// would otherwise send a shot a tick for the whole stall at once. The keys
    /// pressed this frame are left for the ticks that follow. A catch-up also
    /// stops at its time budget ([`catch_up_continues`]), so a machine too slow to
    /// keep pace keeps short frames and carries the rest over.
    fn run_ticks(&mut self, input: Option<&InputState>, max: u32) -> u32 {
        // A catch-up leaves one tick for the frame's own pass, which takes the
        // keys pressed this frame; with none left they would wait a frame.
        let floor = if input.is_some() { TICK } else { TICK * 2 };
        let started = Instant::now();
        let mut ticks = 0;
        while self.acc >= floor
            && ticks < max
            && (input.is_some() || catch_up_continues(ticks, started.elapsed()))
        {
            // The presses waiting go to the first tick that takes the keys, and
            // only to it; a spectator's are dropped there too, so none is
            // saved up to fire on getting into a ship.
            let pressed = if input.is_some() {
                self.presses.take()
            } else {
                Vec::new()
            };
            let mut ship_input = if let Some(input) = input.filter(|_| !self.spectating) {
                let mut i = input.ship_input(&pressed);
                if !self.chat.input.is_empty() {
                    // Tab completes names while typing rather than firing. The rest
                    // of the ship keys carry on: in SubSpace you fly while you talk.
                    (i.bomb, i.mine) = (false, false);
                }
                i
            } else {
                ShipInput::default()
            };
            if self.aim_bot
                && input.is_some()
                && let Some(aimed) = self.aim_input()
            {
                ship_input = aimed;
            }
            // Pinned to a host hidden for silence, with nothing sent: keys would
            // spend energy on shots no one else sees.
            if self.riding_hidden_host() {
                ship_input = ShipInput::default();
            }
            // Carrying a ball: Insert passes it rather than warping, and Ctrl and
            // Tab shoot it instead of their weapon unless the arena allows that
            // weapon ([`Balls::fire`](super::balls::Balls::fire)).
            if self.balls.carrying().is_some()
                && (ship_input.gun || ship_input.bomb || ship_input.mine || ship_input.warp)
            {
                let me = self.ball_player();
                let now = self.world.tick;
                let (gun, bomb, warp) = (
                    ship_input.gun,
                    ship_input.bomb || ship_input.mine,
                    ship_input.warp,
                );
                let rules = &self.ball_rules;
                if let Some(shot) = self.balls.fire(&me, rules, gun, bomb, warp, now) {
                    self.send_ball_actions(vec![shot]);
                }
                ship_input.gun &= self.ball_rules.allow_guns;
                ship_input.bomb &= self.ball_rules.allow_bombs;
                ship_input.mine &= self.ball_rules.allow_bombs;
                ship_input.warp = false;
            }
            let mut inputs = vec![ShipInput::default(); self.world.ships.len()];
            let me = self.me_index();
            if let Some(slot) = inputs.get_mut(me) {
                *slot = ship_input;
            }
            // Flag carriers (and ball carriers under Soccer:UseFlagger) get the
            // Flag:Flagger* adjustments.
            let flagger = self.carried_flags() > 0
                || (self.balls.carrying().is_some() && self.world.settings.soccer.use_flagger);
            if let Some(i) = self.world.ship_index(self.me_id) {
                self.world.ships[i].flagger = flagger;
            }
            // Ship:Turret*Penalty: hosts carrying turrets.
            for ship in &mut self.world.ships {
                let riders = self.attachments.values().filter(|h| **h == ship.id).count();
                ship.turrets = riders.min(u8::MAX as usize) as u8;
            }
            let events = self.world.step(&inputs);
            self.ease_remote_ships(&events);
            self.turret_and_crown();
            self.step_balls();
            self.handle_events(&events);
            self.report(&events);
            self.spawn_exhaust();
            let bricks = self.world.bricks().count();
            if bricks != self.brick_count {
                self.brick_count = bricks;
                self.map_revision += 1;
            }
            self.acc -= TICK;
            ticks += 1;
        }
        // A catch-up its time budget stopped: once, say why the game will lag.
        if input.is_none() && self.acc >= TICK * 2 && !self.said_slow {
            self.said_slow = true;
            log::warn!(
                "this machine can't run the game's 100 ticks a second while catching up; the rest carries over, and the clock moves if it falls 2 s behind"
            );
        }
        ticks
    }

    /// Turns toward the nearest enemy, closes in and fires (testing aid).
    fn aim_input(&self) -> Option<ShipInput> {
        let me = self.me();
        if !me.is_alive() {
            return None;
        }
        let (mx, my) = me.pos.to_f32();
        let nearest = |points: &mut dyn Iterator<Item = (f32, f32)>| {
            points
                .map(|(x, y)| (x - mx, y - my))
                .min_by(|a, b| (a.0.hypot(a.1)).total_cmp(&b.0.hypot(b.1)))
        };
        let enemy = nearest(
            &mut self
                .world
                .ships
                .iter()
                .filter(|s| s.is_alive() && s.freq != me.freq)
                .map(|s| s.pos.to_f32()),
        );
        // No one to fight: chase a free ball, and shoot it once carried.
        if enemy.is_none() {
            if self.balls.carrying().is_some() {
                return Some(ShipInput {
                    gun: self.world.tick.is_multiple_of(200),
                    forward: true,
                    ..Default::default()
                });
            }
            let ball = nearest(
                &mut self
                    .balls
                    .balls
                    .iter()
                    .flatten()
                    .filter(|b| b.state == super::balls::BallState::World)
                    .map(|b| {
                        let (x, y) = b.pixels();
                        (x as f32, y as f32)
                    }),
            )?;
            let want =
                (ball.0.atan2(-ball.1).to_degrees().rem_euclid(360.0) / 9.0).round() as i32 % 40;
            let diff = (want - me.direction() as i32).rem_euclid(40);
            return Some(ShipInput {
                right: (1..20).contains(&diff),
                left: diff >= 20,
                forward: diff <= 3 || diff >= 37,
                backward: diff > 10 && diff < 30 && ball.0.hypot(ball.1) < 60.0,
                ..Default::default()
            });
        }
        let target = enemy?;
        let dist = target.0.hypot(target.1);
        // Direction 0 is up, clockwise, 40 steps per turn.
        let want =
            (target.0.atan2(-target.1).to_degrees().rem_euclid(360.0) / 9.0).round() as i32 % 40;
        let diff = (want - me.direction() as i32).rem_euclid(40);
        Some(ShipInput {
            right: (1..20).contains(&diff),
            left: diff >= 20,
            forward: dist > 250.0,
            backward: dist < 120.0,
            gun: diff <= 1 || diff >= 39,
            bomb: (diff <= 1 || diff >= 39) && dist < 500.0 && self.world.tick.is_multiple_of(300),
            ..Default::default()
        })
    }

    /// Menu, chat and other non-flying keys.
    ///
    /// There is no chat mode. Characters always land on the chat line, which is what
    /// SubSpace's own help tells the player: "To send a public message simply type
    /// it, then hit Enter." Enter sends; it opens nothing. A key that is both a
    /// character and a game key (the backquote for repel, a macro key) is settled by
    /// whether the line already has something on it, which is nullspace's rule in
    /// `OnCharacter`; the caller has already dropped the characters the game took.
    /// It is also why the menu's single letters work: they are live only while the
    /// menu is up.
    fn ui_input(
        &mut self,
        edges: &mut Vec<Action>,
        strokes: &[Stroke],
        (shift, ctrl): (bool, bool),
    ) {
        if self.help_open {
            self.help_input(strokes);
            edges.clear();
            return;
        }
        if self.news_open {
            for stroke in strokes {
                // Scrolling takes the repeats, so the news can be held through;
                // closing it does not, so letting go does not close it twice.
                match stroke.key {
                    Some(KeyCode::ArrowUp) => self.news_scroll = self.news_scroll.saturating_sub(1),
                    Some(KeyCode::ArrowDown) => self.news_scroll += 1,
                    Some(KeyCode::PageUp) => self.news_scroll = self.news_scroll.saturating_sub(10),
                    Some(KeyCode::PageDown) => self.news_scroll += 10,
                    _ => {}
                }
                if let Some(KeyCode::Escape | KeyCode::Enter | KeyCode::NumpadEnter) =
                    stroke.first_press()
                {
                    self.news_open = false;
                }
            }
            self.news_scroll = self.news_scroll.min(self.news.len().saturating_sub(1));
            edges.clear();
            return;
        }
        let kept = self.arena_list_input(edges, strokes);
        let strokes = kept.as_slice();
        if edges.contains(&Action::Menu) {
            self.menu = !self.menu;
            edges.clear();
            return;
        }
        if self.menu {
            self.menu_input(edges, strokes);
            edges.clear();
            return;
        }
        let mut send = false;
        for stroke in strokes {
            // The chat line is always live. Tab finishes a name on it rather than
            // dropping a bomb, but only once there is something to finish.
            if !self.chat.input.is_empty() && stroke.first_press() == Some(KeyCode::Tab) {
                self.complete_name();
                continue;
            }
            if let Some(c) = stroke.text {
                self.chat.type_char(c);
            }
            // Backspace takes the repeats, so a held Backspace clears the line;
            // Enter and F1 act once, so a held Enter sends one message.
            if stroke.key == Some(KeyCode::Backspace) {
                self.chat.backspace(ctrl);
            }
            match stroke.first_press() {
                Some(KeyCode::Enter | KeyCode::NumpadEnter) => send = true,
                Some(KeyCode::F1) => {
                    self.help_open = true;
                    self.help_page = 0;
                }
                _ => {}
            }
        }
        if send {
            let line = self.chat.submit();
            self.send_chat_line(&line);
        }
        self.run_macros(strokes, shift, ctrl);
        for e in edges.iter() {
            match e {
                Action::ShowFps => self.fps_view = self.fps_view.next(),
                Action::Spectate => self.toggle_spectator(),
                Action::Screenshot => {
                    // Misc:DisableScreenshot: the arena forbids them.
                    let forbidden = self
                        .net
                        .as_ref()
                        .and_then(|n| n.session.settings())
                        .is_some_and(|s| s.disable_screenshot() != 0);
                    if forbidden {
                        self.message("This arena doesn't allow screenshots.", color::YELLOW);
                    } else {
                        self.screenshot_request = true;
                    }
                }
                Action::StatBox => self.statbox.cycle(),
                Action::Attach => self.toggle_attach(),
                Action::DetachTurrets => {
                    if let Some(net) = self.net.as_mut() {
                        net.session.detach_turrets();
                        net.flush();
                    }
                }
                // A settings file written before the page keys existed binds
                // PgUp and PgDn with any modifier, so Shift+PgUp can arrive as
                // both; the page is what was meant.
                Action::StatBoxUp if !edges.contains(&Action::StatBoxPageUp) => {
                    self.statbox.move_selection(false)
                }
                Action::StatBoxDown if !edges.contains(&Action::StatBoxPageDown) => {
                    self.statbox.move_selection(true)
                }
                Action::StatBoxPageUp => self.statbox.page(false),
                Action::StatBoxPageDown => self.statbox.page(true),
                Action::ZoomIn | Action::ZoomOut => {
                    let dir = if *e == Action::ZoomIn { 1 } else { -1 };
                    // Through the same steps as the settings window, less its
                    // "from the display", which is not a size.
                    let steps = &crate::config::SCALE_CHOICES[1..];
                    self.scale = crate::config::step_choice(steps, self.scale, dir, false);
                }
                _ => {}
            }
        }
    }

    /// Sends (or, offline, handles) a typed chat line; see [`chat`] for the prefixes.
    fn send_chat_line(&mut self, line: &str) {
        self.send_chat_as(line, false);
    }

    /// Sends a chat line; `macro_key` sends public text as a public macro, as
    /// Continuum does for macro keys.
    fn send_chat_as(&mut self, line: &str, macro_key: bool) {
        if line.is_empty() {
            return;
        }
        if line.starts_with('?') && self.client_command(line) {
            return;
        }
        // Continuum's % substitutions happen before the line is read as a prefix,
        // so ":%tickname:hi" works.
        let expanded = self.expand_macros(line);
        // A `%n` in the line sends sound n with it, and is taken out.
        let (expanded, sound) = sounds::take_sound(&expanded);
        let line = expanded.as_str();
        let Some(net) = self.net.as_ref() else {
            self.local_command(line);
            return;
        };
        let players: Vec<ChatPlayer> = net
            .session
            .players()
            .map(|p| ChatPlayer {
                pid: p.pid,
                name: p.name.clone(),
                freq: p.freq,
            })
            .collect();
        let me_name = net.session.me().map(|p| p.name.clone()).unwrap_or_default();
        let me_squad = net
            .session
            .me()
            .map(|p| p.squad.clone())
            .unwrap_or_default();
        let ctx = ChatContext {
            players: &players,
            selected: self
                .statbox
                .selected()
                .filter(|&pid| pid != self.me_id as i16),
            team: self.statbox.ticked_team_member(),
            last_private: self.chat.last_private(),
            squad: &me_squad,
        };
        let parsed = chat::parse(line, &ctx);
        let Some(net) = self.net.as_mut() else { return };
        match parsed {
            Line::SetFreq(freq) => {
                net.session.set_freq(freq);
                net.flush();
            }
            Line::Problem(why) => self.message(why, color::YELLOW),
            Line::Chat {
                kind,
                target,
                text,
                echo,
            } => {
                let kind = if macro_key && kind == chat_type::PUBLIC {
                    chat_type::PUBLIC_MACRO
                } else {
                    kind
                };
                self.password_changed |= send_chat_line(net, kind, target, &text, sound);
                // Servers don't echo your own messages; commands get their reply.
                // Your own line is shown as the type it was sent as, so it takes
                // the same colours and the same name column as everyone else's,
                // and sounds as theirs would.
                if let Some(echo) = echo {
                    self.chat_sound(kind, true, sound);
                    self.chat_message(kind, Some(me_name.clone()), echo);
                }
            }
        }
    }

    /// Tab while typing `:partial`: completes the player name, cycling on repeats.
    fn complete_name(&mut self) {
        let Some(net) = self.net.as_ref() else { return };
        let names: Vec<String> = net.session.players().map(|p| p.name.clone()).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        self.chat.complete_name(&refs);
    }

    /// Whether `key` would fire a macro, and so belongs to the game rather than to
    /// the chat line while that line is empty.
    fn is_macro_key(&self, key: KeyCode, (shift, ctrl): (bool, bool)) -> bool {
        self.macros
            .iter()
            .any(|(b, _)| b.key == key && b.mods.matches(shift, ctrl, b.key))
    }

    /// Macro keys (from the settings file): send their line when pressed. A macro on
    /// a key that types gives way to the chat line once that line has something on
    /// it, exactly as a binding does.
    fn run_macros(&mut self, strokes: &[Stroke], shift: bool, ctrl: bool) {
        let typing = !self.chat.input.is_empty();
        // A macro key fires on the key going down, not on the OS repeating it:
        // leaning on one must not send the line thirty times a second.
        let lines: Vec<String> = self
            .macros
            .iter()
            .filter(|(b, _)| {
                strokes.iter().any(|s| s.first_press() == Some(b.key))
                    && b.mods.matches(shift, ctrl, b.key)
                    && !(typing && super::input::yields_to_chat(*b))
            })
            .map(|(_, text)| text.clone())
            .collect();
        for line in lines {
            self.send_chat_as(&line, true);
        }
    }

    /// Continuum's `%` substitutions in a line you send (they work in any message,
    /// not only in a macro). The set and their meanings are Trench Wars' own help
    /// file for Continuum players (`twcore/src/data/HelpResponses.txt`, the
    /// "&Macro &How" entries): `%selfname`, `%tickname` (the player ticked in the
    /// stat box), `%squad`, `%freq`, `%bounty`, `%flags`, `%energy`, `%killed`,
    /// `%killer`, `%coord`, `%area`, `%red`, `%redname`, `%redbounty`, `%redflags`.
    ///
    /// `%area` ("your general area on the map") and `%red` (name, bounty and flags
    /// of the closest flag carrier, in one string) are left alone: both are free
    /// text whose exact wording in Continuum is not recorded anywhere we have, and
    /// a wrong wording would read as the real thing. `%redname`, `%redbounty` and
    /// `%redflags` carry the same information unambiguously and are substituted.
    fn expand_macros(&self, line: &str) -> String {
        if !line.contains('%') {
            return line.to_string();
        }
        let me = self.me();
        let (my_name, my_squad, my_freq) = match self.net.as_ref().and_then(|n| n.session.me()) {
            Some(p) => (p.name.clone(), p.squad.clone(), p.freq),
            None => (String::new(), String::new(), me.freq as i16),
        };
        let ticked = self
            .statbox
            .selected()
            .and_then(|pid| self.net.as_ref()?.session.player(pid))
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let carrier = self.closest_flag_carrier();
        let (x, y) = me.pos.to_f32();
        let mut out = line.to_string();
        // Longest names first, so `%redname` is not eaten by `%red`.
        let subs: [(&str, String); 10] = [
            (
                "%redbounty",
                carrier.as_ref().map_or(0, |c| c.1).to_string(),
            ),
            ("%redflags", carrier.as_ref().map_or(0, |c| c.2).to_string()),
            (
                "%redname",
                carrier.as_ref().map_or(String::new(), |c| c.0.clone()),
            ),
            ("%selfname", my_name),
            ("%tickname", ticked),
            ("%bounty", me.bounty.to_string()),
            ("%energy", me.energy_points().to_string()),
            ("%squad", my_squad),
            ("%coord", hud::map_coordinate(x, y)),
            ("%freq", my_freq.to_string()),
        ];
        for (key, value) in subs {
            if out.contains(key) {
                out = out.replace(key, &value);
            }
        }
        // These two are per-event rather than per-ship.
        if out.contains("%flags") {
            let carried = self
                .net
                .as_ref()
                .and_then(|n| n.session.me())
                .map_or(0, |p| p.flags);
            out = out.replace("%flags", &carried.to_string());
        }
        if out.contains("%killed") {
            out = out.replace("%killed", self.last_killed.as_deref().unwrap_or(""));
        }
        if out.contains("%killer") {
            out = out.replace("%killer", self.last_killer.as_deref().unwrap_or(""));
        }
        out
    }

    /// The nearest enemy carrying flags: (name, bounty, flags). Continuum draws
    /// enemy flag carriers red, which is where `%red*` gets its name.
    fn closest_flag_carrier(&self) -> Option<(String, u32, i16)> {
        let net = self.net.as_ref()?;
        let me = self.me();
        let my_freq = me.freq;
        let (mx, my) = me.pos.to_f32();
        let mut best: Option<(f32, (String, u32, i16))> = None;
        for p in net.session.players() {
            if p.flags <= 0 || p.freq as u16 == my_freq {
                continue;
            }
            let Some(i) = self.world.ship_index(p.pid as u16) else {
                continue;
            };
            let ship = &self.world.ships[i];
            let (x, y) = ship.pos.to_f32();
            let d = (x - mx).hypot(y - my);
            if best.as_ref().is_none_or(|(bd, _)| d < *bd) {
                best = Some((d, (p.name.clone(), ship.bounty, p.flags)));
            }
        }
        best.map(|(_, v)| v)
    }

    /// Asks for a ship (online the server decides; offline it happens at once).
    ///
    /// Spectator used to be refused offline -- `kind < SPECTATOR` -- so the
    /// sandbox had no way to stop flying, and the menu did not offer it. "There
    /// is no spectator mode anywhere in the game options menu" was that, and it
    /// was literally true wherever the player was offline. The offline arm now
    /// does exactly what the server's own ship change does online: the ship goes
    /// and the camera takes over where it was.
    /// Spectator mode on and off (F11, as in Continuum). Off goes back to the
    /// ship last flown.
    fn toggle_spectator(&mut self) {
        if self.is_replay() {
            return;
        }
        let kind = if self.spectating {
            self.last_ship
        } else {
            SPECTATOR
        };
        self.request_ship(kind);
    }

    fn request_ship(&mut self, kind: u8) {
        if kind != SPECTATOR {
            self.last_ship = kind;
        }
        if let Some(net) = self.net.as_mut() {
            net.session.set_ship(kind);
            net.flush();
            return;
        }
        // Where the ship was, read before it is taken away: stopping flying
        // leaves you watching from where you were, which is what a player means
        // by it. Online the zone decides where a spectator starts, so that path
        // takes the position of the placeholder the server put there instead.
        let (freq, was_at) = {
            let me = self.me();
            (me.freq, me.pos.to_f32())
        };
        let i = self.me_index();
        self.world.ships.remove(i);
        add_own_ship(&mut self.world, self.me_id, kind, freq);
        self.spectating = kind == SPECTATOR;
        if self.spectating {
            self.spec_cam = was_at;
        } else {
            self.spawn_warp_effect();
        }
    }

    // --- Network -------------------------------------------------------------------------

    fn pump_network(&mut self) {
        let Some(net) = self.net.as_mut() else { return };
        let events = net.pump();
        let mut sim_events = Vec::new();
        for ev in events {
            match ev {
                SessionEvent::EnteredArena { pid } => self.leave_arena(pid),
                SessionEvent::Playing if self.arena_change => {
                    self.arena_change = false;
                    self.enter_arena();
                }
                SessionEvent::PlayerEntered(pid) => {
                    let Some(p) = self
                        .net
                        .as_ref()
                        .and_then(|n| n.session.player(pid))
                        .cloned()
                    else {
                        continue;
                    };
                    if pid as u16 != self.me_id {
                        if p.ship != SPECTATOR {
                            self.world
                                .add_remote_ship(pid as u16, p.ship, p.freq as u16);
                        }
                        self.message(format!("{} entered arena", p.name), color::GREEN);
                    }
                }
                SessionEvent::PlayerLeft(pid) => {
                    let id = pid as u16;
                    self.attachments
                        .retain(|rider, host| *rider != id && *host != id);
                    if pid as u16 != self.me_id {
                        self.world.remove_ship(pid as u16);
                    }
                }
                SessionEvent::ShipChanged { pid, ship, freq } => {
                    self.detach(pid as u16);
                    if pid as u16 == self.me_id {
                        self.place_spawn(freq as u16);
                        let i = self.me_index();
                        self.world.ships.remove(i);
                        // Your shots go with the old ship, as everyone's do.
                        self.world.clear_weapons(self.me_id);
                        add_own_ship(&mut self.world, self.me_id, ship, freq as u16);
                        self.spectating = ship == SPECTATOR;
                        if !self.spectating {
                            self.last_ship = ship;
                            self.spawn_warp_effect();
                        } else {
                            self.spec_cam = self.me().pos.to_f32();
                        }
                    } else {
                        self.world.remove_ship(pid as u16);
                        if ship != SPECTATOR {
                            self.world.add_remote_ship(pid as u16, ship, freq as u16);
                        }
                    }
                }
                SessionEvent::FreqChanged { pid, freq } => {
                    // A shot keeps the freq it was fired on: the original client
                    // takes away a player's shots when they change freq
                    // (nullspace `PlayerManager`, MIT), or one would hit their new
                    // team.
                    self.world.clear_weapons(pid as u16);
                    if let Some(i) = self.world.ship_index(pid as u16) {
                        let tick = self.world.tick;
                        let ship = &mut self.world.ships[i];
                        ship.freq = freq as u16;
                        // A killed ship that changes freq is shown again by its next
                        // report rather than after the rest of the hide (nullspace
                        // zeroes `enter_delay`, MIT).
                        if ship.remote && !ship.is_alive() {
                            ship.state = ShipState::Dead { respawn_tick: tick };
                        }
                    }
                    self.detach(pid as u16);
                    if pid as u16 == self.me_id {
                        self.place_spawn(freq as u16);
                    }
                }
                // The report this event is for, not the player's latest: a shot
                // and a batched entry for one player can both arrive before this
                // runs, and reading the latest for both fired the shot twice or
                // not at all.
                SessionEvent::PlayerMoved(pid, pos) => {
                    let Some(i) = self
                        .world
                        .ship_index(pid as u16)
                        .filter(|_| pid as u16 != self.me_id)
                    else {
                        continue;
                    };
                    let rtt = self.net.as_ref().map_or(0, |n| n.session.rtt_ms());
                    let age = remote_age(self.world.tick, &pos, rtt);
                    if pos.x < 0 || pos.y < 0 {
                        // (-1, -1): dead or not yet spawned.
                        if self.world.ships[i].is_alive() {
                            self.world.ships[i].state = ShipState::Dead {
                                respawn_tick: self.world.tick,
                            };
                        }
                        continue;
                    }
                    let (shown, before) = (self.world.ships[i].is_alive(), self.world.ships[i].pos);
                    let st = remote_state(&pos);
                    self.world.place_remote(i, &st, age, pos.c2s_latency as u32);
                    let ship = &self.world.ships[i];
                    // Just shown, or jumped there: drawn as the report has it, not
                    // eased round or sprung from before.
                    if placed_anew(ship, shown, before) {
                        self.drawn.insert(ship.id, DrawnShip::new(ship.rotation));
                    }
                    if let Some(w) = pos.weapon.and_then(remote_weapon) {
                        let age = shot_age(self.world.tick, &pos, self.sync_rtt_ticks());
                        self.world.fire_remote(i, &st, age, w, &mut sim_events);
                    }
                }
                // A shot in a report that was out of order: fired from where that
                // report says, as every shot is, the ship left where it is.
                SessionEvent::PlayerShot(pid, pos) => {
                    let Some(i) = self
                        .world
                        .ship_index(pid as u16)
                        .filter(|_| pid as u16 != self.me_id)
                    else {
                        continue;
                    };
                    if pos.x < 0 || pos.y < 0 {
                        continue;
                    }
                    let Some(w) = pos.weapon.and_then(remote_weapon) else {
                        continue;
                    };
                    let age = shot_age(self.world.tick, &pos, self.sync_rtt_ticks());
                    self.world
                        .fire_remote(i, &remote_state(&pos), age, w, &mut sim_events);
                }
                SessionEvent::Kill {
                    killer,
                    killed,
                    green,
                    ..
                } => {
                    let name = |pid: i16, s: &Self| {
                        s.net
                            .as_ref()
                            .and_then(|n| n.session.player(pid))
                            .map(|p| p.name.clone())
                            .unwrap_or_default()
                    };
                    let (kn, dn) = (name(killer, self), name(killed, self));
                    let bounty = self
                        .world
                        .ship_index(killed as u16)
                        .map_or(0, |i| self.world.ships[i].bounty);
                    let me = self.viewer_pid();
                    if killer == me {
                        self.last_killed = Some(dn.clone());
                    }
                    if killed == me {
                        self.last_killer = Some(kn.clone());
                    }
                    // nullspace: "name(bounty) killed by: killer", yellow when you
                    // are one of the two, green otherwise.
                    let colour = if killer == me || killed == me {
                        color::YELLOW
                    } else {
                        color::GREEN
                    };
                    self.message(format!("{dn}({bounty}) killed by: {kn}"), colour);
                    // A kill can leave a prize where the ship died, if it was moving.
                    if green > 0
                        && let Some(i) = self.world.ship_index(killed as u16)
                    {
                        let ship = &self.world.ships[i];
                        if ship.vel != Default::default() {
                            let p = ship.pos.pixels();
                            let (x, y) = ((p.x / 16).max(0) as u16, (p.y / 16).max(0) as u16);
                            self.world.spawn_death_green(x, y, green as i32);
                        }
                    }
                    self.detach(killed as u16);
                    if killed as u16 != self.me_id {
                        self.world
                            .kill_ship(killed as u16, killer as u16, &mut sim_events);
                        if killer as u16 == self.me_id {
                            self.lvz.trigger(oss_proto::objects::mode::KILL, self.clock);
                        }
                    }
                }
                SessionEvent::Chat {
                    kind,
                    pid,
                    name,
                    text,
                    sound,
                } => {
                    if let Some(from) = chat::private_sender(kind, name.as_deref(), &text) {
                        self.chat.saw_private(&from);
                    }
                    // The original sounds a message before it shows it.
                    self.chat_sound(kind, pid as u16 == self.me_id, sound);
                    self.chat_message(kind, name, text);
                }
                SessionEvent::News(text) => {
                    self.news = text.replace('\r', "").lines().map(str::to_string).collect();
                    self.message(
                        "Zone news received: Esc then N, or ?news, reads it.",
                        color::GREEN,
                    );
                }
                SessionEvent::Settings(cs) => {
                    self.world.settings = ArenaSettings::from_client_settings(&cs);
                    self.ball_rules = BallRules::from_arena(&self.world.settings);
                }
                SessionEvent::Seeds {
                    green_seed,
                    door_seed,
                    timestamp,
                } => {
                    self.world.prize_seed = green_seed;
                    self.world.reset_green_timer();
                    let clock = self.clock;
                    if let Some(b) = self.blink.as_mut() {
                        b.log.mark(clock, "new prize and door seeds (reseed)");
                    }
                    sim_events.extend(self.world.sync_doors(door_seed, timestamp));
                }
                SessionEvent::FlagLocation { id, x, y, freq } => {
                    self.flags.location(id, x, y, freq)
                }
                SessionEvent::FlagPickup { id, pid } => {
                    let freq = self.player_freq(pid);
                    let carry = self.carry_flags();
                    let was_dropped = self.flags.flags.get(id as usize).is_some_and(|f| !f.turf);
                    self.flags.pickup(id, freq, carry);
                    if pid as u16 == self.me_id {
                        self.sound("flag", 1.0, None);
                        let delay = self.flag_drop_delay();
                        if was_dropped && carry > 0 && delay > 0 && self.flag_deadline.is_none() {
                            self.flag_deadline = Some(self.clock + delay as f32 / 100.0);
                        }
                    }
                }
                SessionEvent::FlagsDropped { pid } => {
                    if pid as u16 == self.me_id {
                        self.flag_deadline = None;
                    }
                }
                SessionEvent::FlagVictory { freq, points } => {
                    self.flags.victory();
                    self.game_won();
                    self.flag_deadline = None;
                    self.message(
                        format!("Team {freq} won the flag game: {points} points"),
                        color::GREEN,
                    );
                }
                SessionEvent::TurfFlags(owners) => self.flags.turf(&owners),
                SessionEvent::FlagReward(rewards) => {
                    let mine = self.me().freq as i16;
                    if let Some(&(_, points)) = rewards.iter().find(|r| r.0 == mine) {
                        self.message(format!("Flag reward: {points} points"), color::GREEN);
                    }
                    // SubSpace 1.35 rings the bell for every reward, and leaves
                    // the flag game's music playing.
                    self.sound("victory", 1.0, None);
                }
                // The bell, and the flag game's music stops, as for a flag win.
                SessionEvent::SpeedGameOver => self.game_won(),
                SessionEvent::Ball(p) => {
                    log::debug!("ball report {p:?} at tick {}", self.world.tick);
                    let me = self.ball_player();
                    let now = self.world.tick;
                    let Self {
                        balls,
                        ball_rules,
                        world,
                        net,
                        ..
                    } = self;
                    let carrier = |pid: i16| {
                        net.as_ref()
                            .and_then(|n| n.session.player(pid))
                            .map(|p| (p.freq as u16, p.ship))
                    };
                    let solid = |x: i32, y: i32, f: u16| world.solid_for(x, y, f);
                    balls.report(&p, now, &me, ball_rules, carrier, &solid);
                }
                SessionEvent::Attached { pid, host } => {
                    if host >= 0 {
                        self.attachments.insert(pid as u16, host as u16);
                    } else {
                        self.attachments.remove(&(pid as u16));
                    }
                    if pid as u16 == self.me_id {
                        self.attached_to = (host >= 0).then_some(host as u16);
                        let msg = match self.attached_to {
                            Some(h) => format!("Attached to {}", self.player_name(h as i16)),
                            None => "Detached".to_string(),
                        };
                        self.message(msg, color::GREEN);
                    }
                }
                SessionEvent::TurretsDetached { pid } => {
                    self.attachments.retain(|_, host| *host != pid as u16);
                    if self.attached_to == Some(pid as u16) {
                        self.attached_to = None;
                        self.message("Detached", color::GREEN);
                    }
                }
                SessionEvent::Crown { on, ticks, pid } => {
                    let me = self.me_id;
                    let ids: Vec<u16> = if pid < 0 {
                        self.world.ships.iter().map(|s| s.id).collect()
                    } else {
                        vec![pid as u16]
                    };
                    for id in ids {
                        if on {
                            self.crowned.insert(id);
                        } else {
                            self.crowned.remove(&id);
                        }
                        if id == me {
                            self.crown_deadline = on.then(|| self.world.tick.wrapping_add(ticks));
                        }
                    }
                }
                SessionEvent::CrownTimer { ticks, add } => {
                    let base = match (add, self.crown_deadline) {
                        (true, Some(d)) => d,
                        _ => self.world.tick,
                    };
                    self.crown_deadline = Some(base.wrapping_add(ticks));
                }
                SessionEvent::Goal { freq, points } => {
                    self.message(
                        format!("Team {freq} scored a goal: {points} points"),
                        color::GREEN,
                    );
                    // No sound here: SubSpace 1.35 plays `goal` only for chat sound
                    // 104, which servers send with their goal message.
                }
                SessionEvent::Bricks(bricks) => {
                    self.brick_sounds(&bricks);
                    if bricks.is_empty() {
                        self.world.clear_bricks();
                    }
                    for b in bricks {
                        self.world.place_server_brick(
                            (b.x1 as i32, b.y1 as i32),
                            (b.x2 as i32, b.y2 as i32),
                            b.freq as u16,
                            b.start_time,
                        );
                    }
                }
                SessionEvent::ObjectsToggled(toggles) => {
                    for (id, on) in toggles {
                        self.lvz.toggle(id, on, self.clock);
                    }
                }
                SessionEvent::ObjectsChanged(changes) => {
                    for c in &changes {
                        self.lvz.change(c);
                    }
                }
                SessionEvent::GreenTaken { pid, x, y, prize } => {
                    self.world.remove_green_at(x as u16, y as u16);
                    // `Ship:PrizeShareLimit`: a teammate's green is shared with every
                    // ship we simulate locally (online, that is ours alone) whose bounty
                    // is still under its ship's share limit. `World::share_prize` skips
                    // the taker, warp prizes and spectators, and leaves the prize seed
                    // alone. Behaviour from the nullspace client (MIT):
                    // `OnPlayerPrizePkt` in `Game.cpp`.
                    if let Some(freq) = self
                        .net
                        .as_ref()
                        .and_then(|n| n.session.player(pid))
                        .map(|p| p.freq)
                    {
                        self.world.share_prize(
                            freq as u16,
                            pid as u16,
                            prize as i32,
                            &mut sim_events,
                        );
                    }
                }
                SessionEvent::ShipReset => {
                    let i = self.me_index();
                    if self.world.ships[i].is_alive() {
                        self.world.respawn(i);
                        self.spawn_warp_effect();
                    }
                }
                SessionEvent::WarpTo { x, y } => {
                    let i = self.me_index();
                    let ship = &mut self.world.ships[i];
                    ship.pos = Pos::from_pixels(x as i32 * 16 + 8, y as i32 * 16 + 8);
                    ship.prev_pos = ship.pos;
                    ship.vel = Default::default();
                }
                SessionEvent::PrizeReceived { count, prize } => {
                    let i = self.me_index();
                    for _ in 0..count.clamp(0, 100) {
                        self.world.apply_prize(i, prize as i32, &mut sim_events);
                    }
                }
                SessionEvent::ArenaList(arenas) => self.arenas_arrived(arenas),
                SessionEvent::Closed(_) => {
                    let msg = self
                        .net
                        .as_ref()
                        .and_then(|n| n.error.clone())
                        .unwrap_or_default();
                    self.message(format!("{msg}. Press Esc, then Q to go back."), color::RED);
                }
                _ => {}
            }
        }
        self.world.player_count = self
            .net
            .as_ref()
            .map(|n| n.session.players().count() as u32);
        if self.net.as_mut().is_some_and(|n| n.replay_just_ended()) {
            self.message("End of the replay. Esc then Q to go back.", color::YELLOW);
        }
        let files = self
            .net
            .as_mut()
            .map(|n| std::mem::take(&mut n.files))
            .unwrap_or_default();
        for (name, data) in files {
            self.load_lvz(&name, &data);
        }
        self.handle_events(&sim_events);
    }

    /// Rebuilds the atlas with the LVZ replacement sheets. On failure (say the atlas
    /// is full) the current art stays.
    fn rebuild_art(&mut self, r: &mut Renderer) {
        let built = art::load_with(
            &self.asset_dirs,
            self.tileset.as_deref(),
            &self.lvz.art_overrides,
        );
        match built {
            Ok((art, (width, height), pixels)) => {
                // The old atlas is nobody's now: this frame's canvases are built from
                // `self.atlas` after this runs.
                r.free_texture(self.atlas);
                self.atlas = r.create_texture(width, height, &pixels);
                self.art = art;
                self.map_revision += 1;
            }
            Err(e) => log::warn!("couldn't apply LVZ graphics: {e}"),
        }
    }

    fn player_name(&self, pid: i16) -> String {
        self.net
            .as_ref()
            .and_then(|n| n.session.player(pid))
            .map_or_else(|| "?".to_string(), |p| p.name.clone())
    }

    /// F7: attach to the stat box's selected player, or detach if attached.
    fn toggle_attach(&mut self) {
        let target = if self.attached_to.is_some() {
            -1
        } else {
            match self.statbox.selected().filter(|&p| p != self.me_id as i16) {
                Some(p) => p,
                None => {
                    self.message(
                        "Select a teammate in the stat box first (Page Up/Down).",
                        color::YELLOW,
                    );
                    return;
                }
            }
        };
        if let Some(net) = self.net.as_mut() {
            net.session.attach(target);
            net.flush();
        }
    }

    /// Whether player `pid` shows as a flagger on the radar: carrying flags (when
    /// `Flag:FlaggerOnRadar` is set) or a ball (always, as in nullspace).
    pub(super) fn radar_flagger(&self, pid: u16) -> bool {
        let flags = self
            .net
            .as_ref()
            .and_then(|n| n.session.player(pid as i16))
            .is_some_and(|p| p.flags > 0);
        let ball =
            self.balls.balls.iter().flatten().any(|b| {
                b.state == super::balls::BallState::Carried && b.carrier == Some(pid as i16)
            });
        (flags && self.world.settings.flagger.on_radar) || ball
    }

    /// Seconds left on your crown, if you wear one.
    pub(super) fn crown_time_left(&self) -> Option<f32> {
        self.crown_deadline
            .map(|d| (d.wrapping_sub(self.world.tick) as i32).max(0) as f32 / 100.0)
    }

    /// `pid` was killed or changed ship or freq: it leaves its host and its
    /// turrets leave it, you included either way, as the original client does
    /// (nullspace `DetachPlayer` and `DetachAllChildren`, MIT). The server sends
    /// nothing for these, so this side has to follow on its own.
    fn detach(&mut self, pid: u16) {
        detach_from(
            &mut self.attachments,
            &mut self.attached_to,
            self.me_id,
            pid,
        );
    }

    /// Riding as a turret on a host hidden for silence.
    fn riding_hidden_host(&self) -> bool {
        self.attached_to
            .and_then(|h| self.world.ship_index(h))
            .is_some_and(|h| !self.world.ships[h].is_alive())
    }

    /// Rides on the host while attached; reports your crown running out.
    fn turret_and_crown(&mut self) {
        if let Some(host) = self.attached_to {
            match self.world.ship_index(host) {
                Some(h) if self.world.ships[h].is_alive() => {
                    let (pos, vel) = (self.world.ships[h].pos, self.world.ships[h].vel);
                    let i = self.me_index();
                    let me = &mut self.world.ships[i];
                    me.pos = pos;
                    me.vel = vel;
                }
                // Hidden for silence: still attached, as far as the server knows.
                // Stay where you were, not moved by the tick or your keys, until
                // it is heard from again; nothing is sent meanwhile. A host killed
                // or changing ship or freq is let go of where that is handled.
                Some(_) => {
                    let i = self.me_index();
                    let me = &mut self.world.ships[i];
                    me.pos = me.prev_pos;
                    me.vel = Default::default();
                }
                // Gone: the server detaches us; stop following meanwhile.
                None => self.attached_to = None,
            }
        }
        if let Some(d) = self.crown_deadline
            && (self.world.tick.wrapping_sub(d) as i32) >= 0
        {
            self.crown_deadline = None;
            if let Some(net) = self.net.as_mut() {
                net.session.crown_expired();
                net.flush();
            }
        }
    }

    /// Applies saved settings that can change mid-game.
    pub fn apply_settings(
        &mut self,
        scale: Option<f32>,
        volume: u32,
        macros: Vec<(super::input::Binding, String)>,
        palette: super::palette::PaletteKind,
        ui_scale_extra: f32,
    ) {
        self.palette = palette;
        self.ui_scale_extra =
            crate::config::to_quarter(ui_scale_extra).clamp(0.0, crate::config::INTERFACE_MAX);
        if let Some(s) = scale {
            self.scale = crate::config::to_quarter(s).clamp(1.0, crate::config::SCALE_MAX);
        }
        if let Some(a) = self.audio.as_mut() {
            a.set_volume(volume);
        }
        self.macros = macros;
    }

    /// Your ship as the ball code needs it.
    fn ball_player(&self) -> BallPlayer {
        let me = self.me();
        let p = me.pos.pixels();
        let v = me.vel.to_wire();
        BallPlayer {
            pid: self.me_id as i16,
            ship: if self.spectating { 8 } else { me.kind },
            freq: me.freq,
            x: p.x,
            y: p.y,
            vx: v.x,
            vy: v.y,
            direction: me.direction(),
            can_play: me.is_alive() && !self.spectating,
        }
    }

    /// Sends what the ball code decided (pickups, shots, goals).
    fn send_ball_actions(&mut self, actions: Vec<BallAction>) {
        let Some(net) = self.net.as_mut() else { return };
        if actions.is_empty() {
            return;
        }
        let now = net.now_ms();
        let mut caught = false;
        for a in actions {
            match a {
                BallAction::Pickup { id, time } => {
                    net.session.pickup_ball(id, time);
                    caught = true;
                }
                BallAction::Fire { id, pos, vel } => net.session.shoot_ball(now, id, pos, vel),
                BallAction::Goal { id, x, y } => net.session.goal(id, x, y),
            }
        }
        net.flush();
        // SubSpace 1.35 sounds your touch on a ball as it asks for it.
        if caught {
            self.sound("catch", 1.0, None);
        }
    }

    /// Sounds where balls were thrown and where they hit walls.
    fn ball_sounds(&mut self) {
        let throws = std::mem::take(&mut self.balls.throws);
        let bounces = std::mem::take(&mut self.balls.bounces);
        for (name, at) in throws
            .into_iter()
            .map(|p| ("throw", p))
            .chain(bounces.into_iter().map(|p| ("ballbnc", p)))
        {
            self.sound(name, 1.0, Some(Pos::from_pixels(at.0, at.1)));
        }
    }

    /// One tick of the balls: movement, pickups, goals, the carry timer.
    fn step_balls(&mut self) {
        if self.net.is_none() {
            return;
        }
        let me = self.ball_player();
        let now = self.world.tick;
        let Self {
            balls,
            ball_rules,
            world,
            ..
        } = self;
        let solid = |x: i32, y: i32, f: u16| world.solid_for(x, y, f);
        let goal = |x: i32, y: i32| world.map.get(x, y) == oss_sim::tile::GOAL;
        let actions = balls.step(now, &me, ball_rules, &solid, &goal);
        self.send_ball_actions(actions);
        self.ball_sounds();
    }

    /// A player's team (yours if unknown).
    fn player_freq(&self, pid: i16) -> u16 {
        self.net
            .as_ref()
            .and_then(|n| n.session.player(pid))
            .map_or(self.me().freq, |p| p.freq as u16)
    }

    /// `Radar:MapZoomFactor`, online.
    pub(super) fn map_zoom(&self) -> Option<u32> {
        let z = self.net.as_ref()?.session.settings()?.map_zoom_factor();
        (z > 0).then_some(z as u32)
    }

    /// `Flag:HideFlags`: spectators don't see dropped flags.
    pub(super) fn hide_flags(&self) -> bool {
        self.net
            .as_ref()
            .and_then(|n| n.session.settings())
            .is_some_and(|s| s.hide_flags() != 0)
    }

    /// `Flag:CarryFlags` (0 offline).
    fn carry_flags(&self) -> u8 {
        self.net
            .as_ref()
            .and_then(|n| n.session.settings())
            .map_or(0, |s| s.carry_flags())
    }

    /// `Flag:FlagDropDelay` in ticks (0 = never).
    fn flag_drop_delay(&self) -> i32 {
        self.net
            .as_ref()
            .and_then(|n| n.session.settings())
            .map_or(0, |s| s.flag_drop_delay())
    }

    /// Flags you carry, as the server last said.
    pub(super) fn carried_flags(&self) -> u32 {
        self.net
            .as_ref()
            .and_then(|n| n.session.me())
            .map_or(0, |p| p.flags.max(0) as u32)
    }

    /// Seconds until your carried flags drop, if timed.
    pub(super) fn flag_time_left(&self) -> Option<f32> {
        self.flag_deadline.map(|d| (d - self.clock).max(0.0))
    }

    /// Whether flags show and can be taken at all: not during
    /// `Flag:EnterGameFlaggingDelay` after entering. (`Flag:FlagBlankDelay` blanks
    /// flags one by one instead: [`Sandbox::blank_flags_on_silence`].)
    pub(super) fn flags_visible(&self) -> bool {
        let Some(net) = self.net.as_ref() else {
            return true;
        };
        let Some(cs) = net.session.settings() else {
            return true;
        };
        let enter = cs.enter_game_flagging_delay().max(0) as f32 / 100.0;
        self.clock >= enter
    }

    /// Whether no flag is drawn this frame: a spectator in an arena with
    /// `Spectator:HideFlags`, or [`Sandbox::flags_visible`] false.
    pub(super) fn flags_hidden(&self) -> bool {
        (self.spectating && self.hide_flags()) || !self.flags_visible()
    }

    /// `Flag:FlagBlankDelay` ([`flags::silence_blanks`]): blanks the flags in `view`
    /// that are drawn this frame when the zone has gone silent in a full arena.
    /// Called as the frame is drawn, since the original client tests it as it draws
    /// each flag in view.
    fn blank_flags_on_silence(&mut self, view: view::TileView) {
        if self.flags_hidden() {
            return;
        }
        let Some(net) = self.net.as_ref() else { return };
        let Some(delay) = net.session.settings().map(|cs| cs.flag_blank_delay()) else {
            return;
        };
        let quiet = net.session.ms_since_data(net.now_ms());
        if flags::silence_blanks(quiet, delay, || net.session.players().count()) {
            let clock = self.clock;
            self.flags
                .blank(|x, y| view.contains(x, y, view::FLAG_MARGIN), clock);
        }
    }

    /// `Flag:NoDataFlagDropDelay`: drop carried flags once the server has been
    /// silent that long (once per silence).
    fn drop_flags_on_silence(&mut self) {
        let Some(net) = self.net.as_mut() else { return };
        let Some(delay) = net
            .session
            .settings()
            .map(|cs| cs.no_data_flag_drop_delay())
        else {
            return;
        };
        let quiet = net.session.ms_since_data(net.now_ms());
        if delay <= 0 || quiet < delay as u64 * 10 {
            self.dropped_for_silence = false;
            return;
        }
        let carried = net.session.me().is_some_and(|p| p.flags > 0);
        if carried && !self.dropped_for_silence {
            self.dropped_for_silence = true;
            self.flag_deadline = None;
            net.session.drop_flags();
            net.flush();
        }
    }

    /// Asks for flags your ship touches, and drops carried flags when their time
    /// runs out.
    fn check_flags(&mut self) {
        self.drop_flags_on_silence();
        if self.net.is_none() || self.spectating || !self.flags_visible() {
            return;
        }
        let me = self.me();
        if !me.is_alive() {
            return;
        }
        let p = me.pos.pixels();
        let toucher = Toucher {
            x: p.x,
            y: p.y,
            radius: self.world.settings.ships[me.kind as usize % 8].radius_pixels(),
            freq: me.freq,
            carried: self.carried_flags(),
        };
        let carry = self.carry_flags();
        let wanted = self.flags.touched(toucher, carry, self.clock);
        let expired = self.flag_deadline.is_some_and(|d| self.clock >= d);
        let Some(net) = self.net.as_mut() else { return };
        for id in wanted {
            net.session.pickup_flag(id);
        }
        if expired {
            self.flag_deadline = None;
            net.session.drop_flags();
        }
        net.flush();
    }

    /// Online: the server put us in a different arena (`?go`, or a server-side move).
    /// Everything the old arena owned goes now — its remote ships, bricks, flags,
    /// balls, turrets and crowns, and its LVZ objects together with the textures they
    /// uploaded, which until this existed stayed on the GPU for the rest of the
    /// session. Our own ship and the old map stay on screen until the new arena's map
    /// arrives at [`Sandbox::enter_arena`]; the arena gives us a new player id, so the
    /// ship takes it with it.
    fn leave_arena(&mut self, pid: i16) {
        log::info!(
            "leaving arena: dropping {} remote ship(s), {} LVZ object(s), {} LVZ image(s), {} crowned player(s), {} turret(s)",
            self.world
                .ships
                .iter()
                .filter(|s| s.id != self.me_id)
                .count(),
            self.lvz.objects().len(),
            self.lvz.images.len(),
            self.crowned.len(),
            self.attachments.len(),
        );
        self.arena_change = true;
        self.safety_left = 0;
        self.stop_all_loops();
        let new_id = if self.is_replay() {
            self.me_id
        } else {
            pid as u16
        };
        self.world.ships.retain(|s| s.id == self.me_id);
        match self.world.ships.first_mut() {
            Some(s) => s.id = new_id,
            // Nothing to carry over (we were a spectator the world never held): the
            // screen still needs a ship to take its camera from until the new arena
            // builds its own.
            None => {
                let i = self.world.add_remote_ship(new_id, 0, 0);
                self.world.ships[i].takes_damage = false;
            }
        }
        self.me_id = new_id;
        self.world.clear_bricks();
        self.brick_count = 0;
        self.lvz.clear();
        self.flags = Flags::new(Vec::new());
        self.flag_deadline = None;
        self.balls = Balls::default();
        self.attached_to = None;
        self.attachments.clear();
        self.crowned.clear();
        self.crown_deadline = None;
        self.effects.clear();
        self.statbox.new_arena();
        self.last_killed = None;
        self.last_killer = None;
    }

    /// Online: the new arena's map, settings and player list are all in, so the world
    /// is rebuilt around them. The atlas is left to [`Sandbox::rebuild_art`] on the
    /// next frame, which is where this has a renderer to hand.
    fn enter_arena(&mut self) {
        // A list of the arenas seen from the last one is stale in this one.
        self.arena_list = None;
        let clock = self.clock;
        if let Some(b) = self.blink.as_mut() {
            b.log.mark(clock, "arena entered (world rebuilt)");
        }
        let Some(net) = self.net.as_ref() else { return };
        let (Some((_, map_bytes)), Some(settings)) =
            (net.map.clone(), net.session.settings().cloned())
        else {
            log::warn!("entered an arena with no map or no settings; keeping the old one");
            return;
        };
        let green_seed = net.seeds.map_or(0, |s| s.0);
        let level = oss_formats::Level::parse(&map_bytes).ok();
        let (mut world, objects) = arena_world_of(level.as_ref(), &settings, green_seed);
        world.set_tick(net.session.server_ticks(net.now_ms()));
        world.player_count = Some(net.session.players().count() as u32);
        if let Some((_, door_seed, timestamp)) = net.seeds {
            world.sync_doors(door_seed, timestamp);
        }
        let replay = net.is_replay();
        let me = net.session.me().cloned();
        let freq = me.as_ref().map_or(0, |p| p.freq as u16);
        if let Some((center, radius)) = spawn_area(&settings, freq) {
            world.spawn_center = center;
            world.spawn_radius = radius;
        }
        for p in net.session.players() {
            if (replay || Some(p.pid) != me.as_ref().map(|m| m.pid)) && p.ship != SPECTATOR {
                world.add_remote_ship(p.pid as u16, p.ship, p.freq as u16);
            }
        }
        let own_ship = match (replay, &me) {
            (false, Some(p)) => p.ship,
            _ => SPECTATOR,
        };
        add_own_ship(&mut world, self.me_id, own_ship, freq);
        let tileset = level
            .as_ref()
            .and_then(|l| l.tileset.as_ref())
            .map(|t| t.bytes.clone());
        let tileset_changed = self.tileset != tileset;
        self.tileset = tileset;
        self.objects = objects;
        self.flags = Flags::new(
            self.objects
                .iter()
                .filter(|o| o.id == oss_sim::tile::FLAG)
                .map(|o| (o.x as i32, o.y as i32))
                .collect(),
        );
        self.ball_rules = BallRules::from_arena(&world.settings);
        self.world = world;
        self.drawn.clear();
        self.spectating = own_ship == SPECTATOR;
        self.spec_follow = None;
        self.spec_cam = (8192.0, 8192.0);
        // The radar image always has to be built again; the atlas only when the new
        // map brought a different tileset. Watching a live `?go` showed it being built
        // twice per arena change otherwise — once for the LVZ teardown, then again
        // here for a tileset that had not moved.
        self.lvz.art_changed |= tileset_changed;
        self.map_revision += 1;
        let (arena, map_name) = self
            .net
            .as_ref()
            .map(|n| {
                (
                    n.session.config().arena.clone(),
                    n.map.as_ref().map(|(name, _)| name.clone()),
                )
            })
            .unwrap_or_default();
        let arena = arena.unwrap_or_else(|| "(public)".into());
        log::info!(
            "entered arena {arena}: map {} ({} bytes, crc {:08x}, {} objects, tileset {}), {} player(s), {} ship(s), map revision {}",
            map_name.unwrap_or_else(|| "?".into()),
            map_bytes.len(),
            oss_proto::checksum::crc32(&map_bytes),
            self.objects.len(),
            match &self.tileset {
                Some(t) => format!("{} bytes", t.len()),
                None => "none (bundled tiles)".to_string(),
            },
            self.net.as_ref().map_or(0, |n| n.session.players().count()),
            self.world.ships.len(),
            self.map_revision,
        );
        self.message(format!("Entered arena {arena}."), color::GREEN);
    }

    /// How the login on this game's connection ended: a redirect followed
    /// in the game can end in a refusal from the server it led to. Nothing
    /// for a game with no connection.
    pub fn login_end(&self) -> crate::game::online::LoginEnd {
        self.net
            .as_ref()
            .map(crate::game::online::Online::login_end)
            .unwrap_or_default()
    }

    /// Leaves the zone, when this game is an online one.
    pub fn disconnect(&mut self) {
        if let Some(net) = self.net.as_mut() {
            net.disconnect();
        }
    }

    /// Adds an LVZ file's objects (logged and skipped if it doesn't parse).
    pub fn load_lvz(&mut self, name: &str, data: &[u8]) {
        match self.lvz.add_file(name, data, self.clock) {
            // The shown count is the useful half: an object whose mode is
            // SHOW_ALWAYS or an arena/zone entry is drawn as soon as the file
            // loads, while a SERVER_CONTROLLED one waits to be toggled.
            Ok(n) => {
                // The waiting count is only meaningful after the arena's last file:
                // a pack that defines objects in one `.lvz` and their graphics in
                // another leaves images waiting until the second one lands.
                let waiting = match self.lvz.unresolved_images() {
                    0 => String::new(),
                    n => {
                        let mut names = self.lvz.unresolved_image_names();
                        let more = names.len().saturating_sub(4);
                        names.truncate(4);
                        let more = if more == 0 {
                            String::new()
                        } else {
                            format!(" and {more} more")
                        };
                        format!(", {n} image(s) waiting for {}{more}", names.join(", "))
                    }
                };
                log::info!(
                    "{name}: {n} LVZ objects ({} of {} shown){waiting}",
                    self.lvz.shown().count(),
                    self.lvz.objects().len()
                )
            }
            Err(e) => log::warn!("LVZ {e}"),
        }
    }

    /// Online, keeps the world's tick count on the server's clock: small drift is
    /// corrected by stepping one tick more or less (at most every 10 ticks), a large
    /// jump (a stall, or a clock resync) by moving the clock.
    fn sync_clock(&mut self) -> ClockStep {
        let Some(net) = self.net.as_ref() else {
            return ClockStep::Keep;
        };
        let target = net.session.server_ticks(net.now_ms());
        let behind = target.wrapping_sub(self.world.tick) as i32;
        // What a correction still owes counts as due ([`ticks_pending`]); a nudge
        // or hold is owed and spread over the frames that follow ([`clock_slew`]):
        // taken in one frame, it moved everything on screen by a tick's motion at
        // once, or back on a fast screen.
        let pending = ticks_pending(self.acc, self.slew);
        let since_slew = self.world.tick.wrapping_sub(self.slew_tick);
        let step = clock_step(behind, pending, since_slew);
        match step {
            ClockStep::Nudge | ClockStep::Hold => self.slew_tick = self.world.tick,
            ClockStep::Jump => {
                log::debug!("clock: moved {behind} ticks to the server's");
                self.world.move_clock(target);
                let clock = self.clock;
                if let Some(b) = self.blink.as_mut() {
                    b.log
                        .mark(clock, format!("clock moved {behind} ticks to the server's"));
                }
            }
            ClockStep::Keep | ClockStep::Run(_) => {}
        }
        (self.acc, self.slew) = apply_clock_step(step, self.acc, self.slew);
        step
    }

    /// Eases each shown remote ship's drawn heading a tick toward its reported one,
    /// and springs its drawn place after the world's ([`DrawnShip`]); `events` are
    /// the tick's. A ship not shown is forgotten, and starts again from its report
    /// when it is next shown.
    ///
    /// The ship you ride as a turret takes no new change of speed into its drawn
    /// place: what it had springs out, and it is then drawn where the world has
    /// it, as you are. Dropped at once when you attached, the host moved by its
    /// offset in one frame, and the offset built up meanwhile came back in one
    /// frame when you let go.
    fn ease_remote_ships(&mut self, events: &[Event]) {
        let Self {
            world,
            drawn,
            drawn_ids,
            me_id,
            attached_to,
            ..
        } = self;
        keep_drawn(drawn, drawn_ids, &world.ships, *me_id);
        for ship in world.ships.iter().filter(|s| drawn_apart(s, *me_id)) {
            let turn = world.settings.ships[ship.kind as usize % 8].initial_rotation;
            let step = drawn_step(ship, events, *attached_to == Some(ship.id));
            drawn
                .entry(ship.id)
                .or_insert_with(|| DrawnShip::new(ship.rotation))
                .tick(ship.rotation, turn, step);
        }
    }

    /// Where a ship is drawn, `alpha` of the way through the tick: another
    /// player's sprung place ([`DrawnShip`]), or the world's.
    pub(super) fn drawn_pos(&self, ship: &Ship, alpha: f32) -> (f32, f32) {
        view::drawn_at(ship.prev_pos, ship.pos, self.drawn_of(ship), alpha)
    }

    /// Another player's [`DrawnShip`], which [`Sandbox::drawn_pos`] draws it by;
    /// `None` for your own ship, drawn as the world has it.
    pub(super) fn drawn_of(&self, ship: &Ship) -> Option<&DrawnShip> {
        self.drawn.get(&ship.id).filter(|_| ship.id != self.me_id)
    }

    /// The direction a ship is drawn facing, `alpha` of the way through the tick:
    /// another player's eased heading ([`DrawnShip`]), or the world's.
    pub(super) fn drawn_direction(&self, ship: &Ship, alpha: f32) -> u8 {
        match self.drawn.get(&ship.id).filter(|_| ship.id != self.me_id) {
            Some(d) => view::lerp_direction(d.prev_heading, d.heading, alpha),
            None => view::lerp_direction(ship.prev_rotation, ship.rotation, alpha),
        }
    }

    /// Reports what your ship did this tick (weapons, a warp or respawn, greens,
    /// death) to the server.
    fn report(&mut self, events: &[Event]) {
        let riding_hidden = self.riding_hidden_host();
        let Some(net) = self.net.as_mut() else { return };
        let i = self.world.ship_index(self.me_id).unwrap_or(0);
        let me = &self.world.ships[i];
        let now = net.now_ms();
        // A spectator's own ship is a placeholder: its updates are the camera's
        // (`send_position_if_due`).
        // Riding a host hidden for silence sends no position, as the original
        // client sends none while the host isn't synchronised (nullspace, MIT).
        if !self.spectating && !riding_hidden {
            report_tick(&mut net.session, now, self.world.tick, me, events);
        }
        for e in events {
            if let Event::GreenTaken { ship, x, y, prize } = e
                && *ship == self.me_id
            {
                net.session.send_take_green(now, *x, *y, *prize);
            }
            if let Event::ShipKilled { ship, killer, .. } = e
                && *ship == self.me_id
            {
                net.session
                    .send_death(*killer as i16, me.bounty.min(u16::MAX as u32) as u16);
                net.flush();
            }
        }
    }

    fn send_position_if_due(&mut self) {
        if self.spectating {
            let (x, y) = self.spec_cam;
            if let Some(net) = self.net.as_mut() {
                let now = net.now_ms();
                if net.session.position_due(now) {
                    let pos = oss_session::OwnPosition {
                        x: x as i16,
                        y: y as i16,
                        ..Default::default()
                    };
                    net.session.send_position(now, &pos);
                }
            }
            return;
        }
        // Riding a host hidden for silence: nothing until it is heard from again.
        if self.riding_hidden_host() {
            return;
        }
        let i = self.me_index();
        let Some(net) = self.net.as_mut() else { return };
        let now = net.now_ms();
        if net.session.position_due_at(self.world.tick) {
            net.session.send_position_at(
                now,
                self.world.tick,
                &own_position(&self.world.ships[i], None),
            );
        }
    }

    /// The blink log's look at this frame, when it is on: what is drawn, and
    /// what an LVZ image is drawn over.
    fn watch_blinks(&mut self, c: &view::Canvas, ui: &view::Canvas) {
        use super::blink_log::{Frame, Item, Kind};
        let Some(mut b) = self.blink.take() else {
            return;
        };
        let tiles = view::TileView::of(c);
        // The middle of a tile, in screen pixels.
        let middle = |x: i32, y: i32| {
            let (ux, uy) = c.world_to_ui(x as f32 * 16.0 + 8.0, y as f32 * 16.0 + 8.0);
            (ux * c.scale, uy * c.scale)
        };
        let mut drawn = Vec::new();
        let mut covered = Vec::new();
        // Flags are drawn before the AFTER_TILES layer, prizes after it.
        let flags = view::drawn_flags(self, tiles).map(|f| (Kind::Flag, f.x, f.y));
        let greens = view::drawn_greens(self, tiles).map(|g| (Kind::Prize, g.x as i32, g.y as i32));
        for (kind, x, y) in flags.chain(greens) {
            let item = Item { kind, x, y };
            drawn.push(item);
            let above = match kind {
                Kind::Flag => layer::AFTER_TILES,
                Kind::Prize => layer::AFTER_WEAPONS,
            };
            if let Some(id) = self
                .lvz
                .drawn_over(above, middle(x, y), c, ui, &self.screen_refs)
            {
                covered.push((item, id));
            }
        }
        let quiet_ms = self
            .net
            .as_ref()
            .map(|n| n.session.ms_since_data(n.now_ms()));
        let frame = Frame {
            clock: self.clock,
            quiet_ms,
            drawn: &drawn,
            covered: &covered,
        };
        let lines = b.log.frame(&frame, |i| {
            let margin = match i.kind {
                Kind::Flag => view::FLAG_MARGIN,
                Kind::Prize => 0,
            };
            tiles.contains(i.x, i.y, margin)
        });
        for line in lines {
            b.write(&line);
        }
        self.blink = Some(b);
    }

    // --- Sound and effects -------------------------------------------------------------------

    fn handle_events(&mut self, events: &[Event]) {
        let me = self.me_id;
        // A bomb went off this tick and you took damage: a bomb hit you.
        let bomb = events.iter().any(|e| {
            matches!(
                e,
                Event::Explosion {
                    kind: ProjectileKind::Bomb | ProjectileKind::Mine | ProjectileKind::Thor,
                    ..
                }
            )
        });
        if bomb
            && events
                .iter()
                .any(|e| matches!(e, Event::ShipHit { ship, .. } if *ship == me))
        {
            self.jitter_left = self.jitter_time();
        }
        let ship_pos = |w: &World, id: u16| w.ships.iter().find(|s| s.id == id).map(|s| s.pos);
        for e in events {
            match e {
                Event::FiredGun { ship, level, .. } => {
                    let at = ship_pos(&self.world, *ship);
                    self.sound(&format!("gun{}", (*level).min(3) + 1), 0.8, at);
                }
                Event::FiredBomb { ship, level } => {
                    let at = ship_pos(&self.world, *ship);
                    let emp = self
                        .world
                        .ships
                        .iter()
                        .find(|s| s.id == *ship)
                        .is_some_and(|s| self.world.settings.ships[s.kind as usize].emp_bomb);
                    let name = if emp { "ebomb" } else { "bomb" };
                    self.sound(&format!("{name}{}", (*level).min(3) + 1), 0.9, at);
                }
                Event::LaidMine { ship, level } => {
                    let at = ship_pos(&self.world, *ship);
                    self.sound(&format!("mine{}", (*level).min(3) + 1), 0.9, at);
                }
                Event::BurstFired { ship } => {
                    self.sound("burst", 0.9, ship_pos(&self.world, *ship))
                }
                Event::ThorFired { ship } => self.sound("thor", 0.9, ship_pos(&self.world, *ship)),
                Event::DecoyLaunched { ship } => {
                    self.sound("decoy", 0.9, ship_pos(&self.world, *ship))
                }
                Event::RocketStarted { ship } => {
                    self.sound("rocket1", 0.9, ship_pos(&self.world, *ship));
                    if *ship == me {
                        self.start_rocket_sound();
                    }
                }
                Event::Repelled { ship, pos } => {
                    let (x, y) = pos.to_f32();
                    self.effect(EffectKind::Repel, x, y);
                    self.sound("repel", 0.9, ship_pos(&self.world, *ship));
                }
                Event::BrickDropped { ship, x, y, .. } => {
                    self.map_revision += 1;
                    if *ship == me {
                        match self.net.as_mut() {
                            Some(net) => net.session.send_brick(*x as i16, *y as i16),
                            // Offline there is no server to report the brick, and
                            // it sounds as it goes down.
                            None => {
                                let at = Pos::from_pixels(*x * 16, *y * 16);
                                self.sound("wall", 1.0, Some(at));
                            }
                        }
                    }
                }
                Event::PortalPlaced { ship, .. } if *ship == me => self.sound("warppnt", 0.9, None),
                Event::Warped { ship, from, to } => {
                    let (x, y) = from.to_f32();
                    self.effect(EffectKind::Warp, x, y);
                    if *ship == me {
                        let (x, y) = to.to_f32();
                        self.effect(EffectKind::Warp, x, y);
                        // Warping ends a rocket's burn in the original.
                        self.stop_rocket_sound();
                        self.sound("warp", 1.0, None);
                    }
                }
                Event::Antiwarped { ship } if *ship == me => {
                    self.message("Warp blocked by enemy antiwarp.", color::YELLOW)
                }
                Event::WarpNeedsEnergy { ship } if *ship == me => {
                    self.message("Not enough energy to warp.", color::YELLOW)
                }
                Event::MultifireToggled { on, ship } if *ship == me => {
                    self.sound(if *on { "multion" } else { "multioff" }, 0.8, None);
                }
                Event::Toggled {
                    ship,
                    toggle: t,
                    on,
                } if *ship == me => {
                    let name = match (*on, *t) {
                        (false, _) => "off",
                        (true, toggle::STEALTH) => "stealth",
                        (true, toggle::CLOAK) => "cloak",
                        (true, toggle::XRADAR) => "xradar",
                        (true, _) => "antiwarp",
                    };
                    self.sound(name, 0.8, None);
                }
                Event::PrizeTaken { ship, prize } if *ship == me => {
                    self.sound("prize", 0.8, None);
                    if let Some(p) = Prize::from_id(prize.unsigned_abs().min(255) as u8) {
                        let c = if *prize < 0 {
                            color::YELLOW
                        } else {
                            color::GREEN
                        };
                        self.message(p.message(*prize < 0), c);
                        if p == Prize::Warp && *prize > 0 {
                            self.spawn_warp_effect();
                        }
                    }
                }
                // Continuum only plays the bounce sound for hard hits (>= 3 tiles/s).
                Event::WallBounce { ship, speed } if *ship == me && *speed >= 480 => {
                    self.sound("bounce", 0.7, None);
                }
                Event::Explosion { pos, kind, emp, .. } => {
                    let (x, y) = pos.to_f32();
                    let (effect, name) = match kind {
                        ProjectileKind::Bullet
                        | ProjectileKind::Shrapnel
                        | ProjectileKind::Burst => (EffectKind::BulletExplosion, "explode0"),
                        _ if *emp => (EffectKind::EmpExplosion, "ebombex"),
                        _ => (EffectKind::BombExplosion, "explode2"),
                    };
                    self.effect(effect, x, y);
                    self.sound(name, 0.9, Some(*pos));
                }
                Event::ShipKilled { pos, ship, .. } => {
                    if *ship == me {
                        self.lvz
                            .trigger(oss_proto::objects::mode::DEATH, self.clock);
                    }
                    let (x, y) = pos.to_f32();
                    self.effect(EffectKind::ShipExplosion, x, y);
                    self.sound("explode1", 1.0, Some(*pos));
                }
                Event::Respawned { ship } if *ship == me => self.spawn_warp_effect(),
                Event::DoorsChanged { .. } => self.map_revision += 1,
                _ => {}
            }
        }
    }

    fn spawn_exhaust(&mut self) {
        if !self.world.tick.is_multiple_of(4) {
            return;
        }
        let mut puffs = Vec::new();
        for ship in &self.world.ships {
            if !ship.is_alive() || ship.thrusting == 0 {
                continue;
            }
            let rocket = oss_sim::ship::active(self.world.tick, ship.rocket_end_tick);
            let h = oss_sim::fixed::DIRECTION_HEADINGS[ship.direction() as usize];
            let back = if ship.thrusting > 0 { -1.0 } else { 1.0 };
            let (x, y) = ship.pos.to_f32();
            let one = oss_sim::fixed::UNIT_ONE as f32;
            let (hx, hy) = (h.x as f32 / one, h.y as f32 / one);
            let kind = if rocket {
                EffectKind::RocketExhaust
            } else {
                EffectKind::Exhaust
            };
            puffs.push((kind, x + hx * 14.0 * back, y + hy * 14.0 * back));
        }
        for (kind, x, y) in puffs {
            self.effect(kind, x, y);
        }
    }

    // --- Drawing ----------------------------------------------------------------------------

    /// Queues the whole frame on the renderer and returns the starfield parameters.
    pub fn draw(&mut self, r: &mut Renderer) -> StarParams {
        // Ticks still due (a catch-up its time budget stopped) are not drawn
        // ahead of their running: past the last tick, everything would be flung
        // forward along its velocity by however many there are.
        let alpha = (self.acc.as_secs_f32() / TICK.as_secs_f32()).min(1.0);
        let cam = self.camera(alpha);
        let tints = self.palette.text_tints();
        // Before the canvases below take a copy of `self.atlas`, or they spend the
        // frame drawing the old atlas with the new art's regions.
        self.lvz.upload(r);
        if self.lvz.art_changed {
            self.lvz.art_changed = false;
            self.rebuild_art(r);
        }
        let mut c = Canvas::new(&self.art, self.atlas, r.size(), self.scale, cam);
        c.tints = tints;
        c.cam_step = self.cam_step();
        // The size shown now, in game pixels as at login, for the next arena entry:
        // made larger after connecting, the window's edge was on the zone's slow
        // feed for the rest of the session.
        // Worked out as at connect, over the pixel scale, which can be a middle
        // step such as 1.25.
        let (w, h) = r.size();
        if let Some(net) = self.net.as_mut()
            && w > 0
            && h > 0
        {
            net.set_resolution(crate::app::view_size(w, h, self.scale));
        }
        // The interface (HUD, text, stat box, LVZ screen objects) can be drawn larger
        // than the world for readability.
        let mut ui = Canvas::new(
            &self.art,
            self.atlas,
            r.size(),
            self.scale + self.ui_scale_extra,
            cam,
        );
        ui.tints = tints;
        let chat_top = ui.view_h - 16.0 - self.chat.visible_rows(ui.view_h, false) as f32 * 12.0;
        self.radar_line = hud::radar_text(ui.cam.0, ui.cam.1);
        self.screen_refs = hud::screen_refs(
            &ui,
            self.statbox_corner,
            chat_top,
            self.spectating,
            &self.radar_line,
        );
        self.blank_flags_on_silence(view::TileView::of(&c));
        self.watch_blinks(&c, &ui);
        view::draw_world(self, &c, &ui, r, alpha);
        hud::draw(self, &ui, r);
        let (clock, refs) = (self.clock, self.screen_refs);
        self.lvz.draw(layer::AFTER_GAUGES, &c, &ui, r, clock, &refs);
        self.draw_statbox(&ui, r);
        self.draw_log(&ui, r);
        self.lvz.draw(layer::AFTER_CHAT, &c, &ui, r, clock, &refs);
        self.lvz.draw(layer::TOP_MOST, &c, &ui, r, clock, &refs);
        self.draw_arena_list(&ui, r);
        if self.menu {
            self.draw_menu(&ui, r);
        }
        if self.news_open {
            self.draw_news(&ui, r);
        }
        if self.help_open {
            self.draw_help(&ui, r);
        }
        StarParams {
            camera: [cam.0, cam.1],
            scale: c.scale,
        }
    }

    /// Whose point of view the stat box takes: yours, or the recorder's in a replay.
    fn viewer_pid(&self) -> i16 {
        if self.me_id == REPLAY_VIEWER {
            self.net
                .as_ref()
                .and_then(|n| n.session.pid())
                .unwrap_or(-1)
        } else {
            self.me_id as i16
        }
    }

    /// Whether this is a replay being played back.
    pub(super) fn is_replay(&self) -> bool {
        self.me_id == REPLAY_VIEWER
    }

    /// Recording the visit to a replay file.
    pub(super) fn recording(&self) -> bool {
        self.net.as_ref().is_some_and(|n| n.session.recording())
    }

    /// The players the stat box lists: everyone in the arena online, just you offline.
    fn statbox_entries(&self) -> Vec<statbox::Entry> {
        let Some(net) = self.net.as_ref() else {
            let me = self.me();
            return vec![statbox::Entry {
                pid: self.me_id as i16,
                name: "You".into(),
                freq: me.freq as i16,
                kill_points: me.bounty.min(i32::MAX as u32) as i32,
                ..Default::default()
            }];
        };
        net.session.players().map(statbox_entry).collect()
    }

    /// Whether `entries` are what [`Sandbox::statbox_entries`] would give now,
    /// found without building them: online that is a copy of every name.
    fn statbox_entries_are(&self, entries: &[statbox::Entry]) -> bool {
        let Some(net) = self.net.as_ref() else {
            return entries == self.statbox_entries().as_slice();
        };
        let mut players = net.session.players();
        entries
            .iter()
            .all(|e| players.next().is_some_and(|p| is_statbox_entry(e, p)))
            && players.next().is_none()
    }

    fn draw_statbox(&mut self, c: &Canvas, r: &mut Renderer) {
        self.statbox.fit(c.view_h);
        let viewer = self.viewer_pid();
        // Laid out again only when something it is laid out from has changed.
        let cache = match self.statbox_cache.take() {
            Some(k)
                if k.viewer == viewer
                    && k.before == self.statbox
                    && self.statbox_entries_are(&k.entries) =>
            {
                self.statbox.clone_from(&k.after);
                k
            }
            _ => {
                let entries = self.statbox_entries();
                let before = self.statbox.clone();
                let layout = self.statbox.layout(viewer, &entries);
                StatboxCache {
                    viewer,
                    before,
                    entries,
                    after: self.statbox.clone(),
                    layout,
                }
            }
        };
        self.draw_statbox_layout(cache.layout.as_ref(), c, r);
        self.statbox_cache = Some(cache);
    }

    fn draw_statbox_layout(&mut self, l: Option<&statbox::Layout>, c: &Canvas, r: &mut Renderer) {
        let Some(l) = l else {
            // Measured: with the player list closed Continuum puts reference 3 at the
            // screen origin, on top of reference 0, rather than leaving it where the
            // box last was.
            self.statbox_corner = (0.0, 0.0);
            return;
        };
        let (x, y, w, h) = l.rect;
        self.statbox_corner = (x + w + 3.0, y + h);
        c.rect(r, x, y, w + 3.0, h, [0.0, 0.0, 0.0, 0.75]);
        c.rect(r, x, l.separator, w + 3.0, 1.0, [0.45, 0.45, 0.55, 1.0]);
        for &(mx, my, m) in &l.markers {
            let colour = match m {
                statbox::Marker::Selected => [0.95, 0.85, 0.2, 1.0],
                statbox::Marker::Spectator => [0.5, 0.5, 0.5, 1.0],
                statbox::Marker::SelectedSpectator => [0.95, 0.55, 0.2, 1.0],
            };
            c.rect(r, mx + 1.0, my + 1.0, 5.0, 5.0, colour);
        }
        for t in &l.texts {
            let width = t.text.chars().count() as f32 * 8.0;
            let x = match t.align {
                statbox::Align::Left => t.x,
                statbox::Align::Right => t.x - width,
                statbox::Align::Center => (t.x - width / 2.0).floor(),
            };
            c.text(r, x, t.y, t.color, &t.text);
        }
    }

    fn draw_log(&self, c: &Canvas, r: &mut Renderer) {
        let mut y = c.view_h - 16.0;
        // The log stops short of the radar, as in Continuum, and wraps there.
        let width = chat_width(c);
        let mut rows = self.chat.visible_rows(c.view_h, self.menu);
        if !self.chat.input.is_empty() {
            let line = &self.chat.input;
            // The line being typed wraps too, but cuts at the edge instead of at a
            // space so the cursor stays with the characters (nullspace).
            let colour = chat::input_color(line);
            let wrapped = chat::wrap(line, width, false);
            rows = rows.saturating_sub(wrapped.len());
            y -= 12.0 * (wrapped.len() - 1) as f32;
            for (i, part) in wrapped.iter().enumerate() {
                let cursor = if i + 1 == wrapped.len() && (self.clock * 2.0).fract() < 0.5 {
                    "_"
                } else {
                    ""
                };
                c.text(
                    r,
                    4.0,
                    y + i as f32 * 12.0,
                    colour,
                    &format!("{part}{cursor}"),
                );
            }
            y -= 14.0;
        }
        for line in self.chat.lines_kept(width, rows).iter().rev() {
            if !line.prefix.is_empty() {
                c.text(r, 4.0, y, line.prefix_color, &line.prefix);
            }
            let x = 4.0 + line.prefix.chars().count() as f32 * 8.0;
            c.text(r, x, y, line.color, &line.text);
            y -= 12.0;
        }
        // The spectator line sits where the arena list's box does; the list is
        // what the player has just asked for, so it has the place to itself.
        if self.arena_list.is_some() {
            return;
        }
        // Under the frame-rate line when that is up: its detailed form is long
        // enough to reach the middle of the screen, where this line sits.
        let hint_y = if self.fps_view == hud::FpsView::Off {
            40.0
        } else {
            (hud::fps_line_y(self.statbox_corner.1) + 14.0).max(40.0)
        };
        if self.spectating
            && let Some(ship) = self.followed()
        {
            let name = self
                .net
                .as_ref()
                .and_then(|n| n.session.player(ship.id as i16))
                .map_or_else(|| "?".to_string(), |p| p.name.clone());
            let mut line = format!("Spectating {name}");
            if ship.is_alive() {
                line += &format!("  Engy:{}", ship.energy_points());
            }
            let x = ((c.view_w - line.len() as f32 * 8.0) / 2.0).floor();
            c.text(r, x, hint_y, color::YELLOW, &line);
        } else if self.spectating {
            let msg = "Spectating: arrows move, Ctrl follows the stat box selection";
            c.text(
                r,
                ((c.view_w - msg.len() as f32 * 8.0) / 2.0).floor(),
                hint_y,
                color::YELLOW,
                msg,
            );
        }
    }

    /// The zone's news, as a page over the game. Continuum opens it in a window of
    /// its own; this is our stand-in (Esc or Enter closes it, arrows scroll).
    fn draw_news(&self, c: &Canvas, r: &mut Renderer) {
        let width = ((c.view_w - 32.0) / 8.0).max(16.0) as usize;
        let rows = ((c.view_h - 60.0) / 12.0).max(1.0) as usize;
        let mut lines: Vec<String> = Vec::new();
        for raw in self.news.iter().skip(self.news_scroll) {
            lines.extend(chat::wrap(raw, width, true));
            if lines.len() >= rows {
                break;
            }
        }
        c.rect(
            r,
            8.0,
            8.0,
            c.view_w - 16.0,
            c.view_h - 16.0,
            [0.0, 0.0, 0.0, 0.9],
        );
        c.text(r, 16.0, 16.0, color::YELLOW, "Zone news (Esc closes)");
        for (i, line) in lines.iter().take(rows).enumerate() {
            c.text(r, 16.0, 36.0 + i as f32 * 12.0, color::WHITE, line);
        }
    }

    /// Puts one of the in-game screens up at start, so a screenshot can catch it
    /// (`--screen`, for testing).
    pub fn open_screen(&mut self, screen: Option<crate::app::StartScreen>) {
        match screen {
            Some(crate::app::StartScreen::Menu) => self.menu = true,
            Some(crate::app::StartScreen::Help(page)) => {
                self.help_open = true;
                // A page past the last is shown as the last when it is drawn,
                // since how many pages there are depends on the screen's size.
                self.help_page = page;
            }
            None => {}
        }
    }
}

/// How many characters wide the chat area is: the view minus the radar beside it,
/// as Continuum lays it out (nullspace keeps `surface_dim.x - radar_size` clear).
fn chat_width(c: &Canvas) -> usize {
    ((c.view_w - hud::radar_dim(c) - 12.0) / 8.0).max(16.0) as usize
}

/// `me_id` while playing a replay: no real player, so everyone is a remote ship.
const REPLAY_VIEWER: u16 = u16::MAX - 1;

/// Adds your own ship to an online world; as a spectator it is a hidden placeholder.
/// Where a team spawns, as (centre tile, radius in tiles), following nullspace:
/// `Spawn:Team*` by frequency (an x or y of 0 is the map's middle); without those,
/// `Radar:RadarMode` 1 and 3 split the map into a left and right half by even and
/// odd frequency, and 2 and 4 into quarters. `None`: the middle of the map, within
/// `Misc:WarpRadiusLimit`.
fn spawn_area(cs: &oss_proto::settings::ClientSettings, freq: u16) -> Option<((i32, i32), i32)> {
    let set: Vec<_> = cs
        .spawns
        .iter()
        .filter(|s| s.x() != 0 || s.y() != 0 || s.radius() != 0)
        .collect();
    if !set.is_empty() {
        let sp = set[freq as usize % set.len()];
        let middle = |v: u16| if v == 0 { 512 } else { v as i32 };
        return Some(((middle(sp.x()), middle(sp.y())), sp.radius() as i32));
    }
    // A 256-tile square at the edge of the team's half or quarter.
    let side = |bit: u16| (bit & 1) as i32 * 0x300 + 0x80;
    match cs.radar_mode() {
        1 | 3 => Some(((side(freq), 0x180), 0x80)),
        2 | 4 => Some(((side(freq), side(freq / 2)), 0x80)),
        _ => None,
    }
}

fn add_own_ship(world: &mut World, id: u16, ship: u8, freq: u16) {
    if ship == SPECTATOR {
        let i = world.add_remote_ship(id, 0, freq);
        world.ships[i].takes_damage = false;
    } else {
        world.add_ship(id, ship, freq);
    }
}

#[derive(Default)]
struct FpsCounter {
    window_start: Option<Instant>,
    frames: u32,
    fps: f32,
}

impl FpsCounter {
    fn frame(&mut self, now: Instant) {
        let start = *self.window_start.get_or_insert(now);
        self.frames += 1;
        let elapsed = now.saturating_duration_since(start).as_secs_f32();
        if elapsed >= 0.5 {
            self.fps = self.frames as f32 / elapsed;
            self.frames = 0;
            self.window_start = Some(now);
        }
    }
}

/// [`Sandbox::detach`]: `pid` leaves its host and its turrets leave it, in the
/// turret table (rider to host) and in your own `attached_to`.
fn detach_from(
    attachments: &mut std::collections::BTreeMap<u16, u16>,
    attached_to: &mut Option<u16>,
    me: u16,
    pid: u16,
) {
    attachments.retain(|rider, host| *rider != pid && *host != pid);
    if pid == me || *attached_to == Some(pid) {
        *attached_to = None;
    }
}

/// Sends a chat line the player typed, and says whether it changed their own
/// password at the zone ([`chat::changes_own_password`]). The game sets
/// [`Sandbox::password_changed`] from the answer, and the app deletes the
/// saved password for this name when it sees that.
pub(crate) fn send_chat_line(
    net: &mut Online,
    kind: u8,
    target: i16,
    text: &str,
    sound: u8,
) -> bool {
    net.session.send_chat_with_sound(kind, target, text, sound);
    net.flush();
    chat::changes_own_password(kind, text)
}

#[cfg(test)]
mod tests {
    use super::view::lerp_direction;
    use super::{detach_from, spawn_area};
    use oss_proto::settings::{ClientSettings, SpawnPosition};

    #[test]
    fn team_spawns_and_radar_mode_halves() {
        let mut cs = ClientSettings::default();
        assert_eq!(spawn_area(&cs, 0), None);
        // RadarMode 1: even frequencies on the left, odd on the right.
        cs.set_radar_mode(1);
        assert_eq!(spawn_area(&cs, 0), Some(((0x80, 0x180), 0x80)));
        assert_eq!(spawn_area(&cs, 1), Some(((0x380, 0x180), 0x80)));
        // RadarMode 4: quarters.
        cs.set_radar_mode(4);
        assert_eq!(spawn_area(&cs, 2), Some(((0x80, 0x380), 0x80)));
        assert_eq!(spawn_area(&cs, 3), Some(((0x380, 0x380), 0x80)));
        // Spawn points win, by frequency over those set; x = 0 is the middle.
        cs.spawns[0] = SpawnPosition::new(100, 200, 5);
        cs.spawns[1] = SpawnPosition::new(0, 900, 10);
        assert_eq!(spawn_area(&cs, 0), Some(((100, 200), 5)));
        assert_eq!(spawn_area(&cs, 1), Some(((512, 900), 10)));
        assert_eq!(spawn_area(&cs, 2), Some(((100, 200), 5)));
    }

    /// A player killed or changing ship or freq leaves its host and its turrets
    /// leave it; you leave yours when you are that player or its rider.
    #[test]
    fn detaching_a_player_frees_its_host_and_its_riders() {
        // Rider -> host: 5 rides 7, 6 rides 7, you (1) ride 7, 8 rides 9.
        let table = || std::collections::BTreeMap::from([(5, 7), (6, 7), (1, 7), (8, 9)]);
        let (mut t, mut me) = (table(), Some(7));
        detach_from(&mut t, &mut me, 1, 7);
        assert_eq!(
            t,
            std::collections::BTreeMap::from([(8, 9)]),
            "the host's riders go"
        );
        assert_eq!(me, None);
        let (mut t, mut me) = (table(), Some(7));
        detach_from(&mut t, &mut me, 1, 5);
        assert_eq!(t.len(), 3, "one rider goes");
        assert_eq!(me, Some(7), "you stay on");
        let (mut t, mut me) = (table(), Some(7));
        detach_from(&mut t, &mut me, 1, 1);
        assert_eq!(me, None, "you, killed or changing, let go");
        assert!(!t.contains_key(&1));
    }

    /// The drawn ships kept each tick are exactly those the world's own ship
    /// under each id says to keep, found as before by searching the ships for
    /// it: through ships arriving, leaving, dying, coming back, your own id held
    /// twice as a replay can, and ids across the whole range.
    #[test]
    fn drawn_ships_kept_are_those_the_world_says() {
        use oss_session::sim::{DrawnShip, drawn_apart};
        use oss_sim::{ArenaSettings, ShipState, TileMap, World};
        let (map, _) = TileMap::from_entries(std::iter::empty());
        let mut world = World::new(map, ArenaSettings::sandbox(), 1);
        let me = 40_000u16;
        world.add_remote_ship(me, 0, 0);
        world.add_ship(me, 1, 0);
        let mut drawn = std::collections::HashMap::new();
        let mut ids = Vec::new();
        let mut seed = 99u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 8
        };
        for step in 0..3000 {
            let r = next();
            let id = match r % 4 {
                0 => me,
                1 => (r >> 4) as u16,
                _ => (r >> 4) as u16 % 64,
            };
            match r >> 20 & 3 {
                0 => {
                    world.add_remote_ship(id, 0, 0);
                }
                1 if id != me => world.remove_ship(id),
                _ => {
                    if let Some(i) = world.ship_index(id) {
                        world.ships[i].state = if r & 1 == 0 {
                            ShipState::Alive
                        } else {
                            ShipState::Dead { respawn_tick: 0 }
                        };
                    }
                }
            }
            for _ in 0..3 {
                drawn.insert((next() >> 4) as u16 % 70, DrawnShip::new(0));
            }
            drawn.insert(me, DrawnShip::new(0));
            let mut searched = drawn.clone();
            searched.retain(|id, _| {
                world
                    .ship_index(*id)
                    .is_some_and(|i| drawn_apart(&world.ships[i], me))
            });
            super::keep_drawn(&mut drawn, &mut ids, &world.ships, me);
            let mut kept: Vec<u16> = drawn.keys().copied().collect();
            let mut want: Vec<u16> = searched.keys().copied().collect();
            kept.sort_unstable();
            want.sort_unstable();
            assert_eq!(kept, want, "step {step}");
            assert!(
                ids.iter().all(|&w| w == 0),
                "step {step}: the bits are clear"
            );
        }
        assert!(
            world.ships.iter().filter(|s| s.id == me).count() >= 1,
            "your own id is held"
        );
    }

    /// A frame with ticks still to run draws at the last tick, never past it.
    #[test]
    fn drawing_never_runs_past_the_last_tick() {
        use oss_sim::Pos;
        let (a, b) = (Pos::from_pixels(100, 100), Pos::from_pixels(110, 100));
        assert_eq!(super::view::lerp_pos(a, b, 0.5), (105.0, 100.0));
        assert_eq!(super::view::lerp_pos(a, b, 12.0), (110.0, 100.0));
        assert_eq!(super::view::lerp_pos(a, b, -1.0), (100.0, 100.0));
        assert_eq!(lerp_direction(1_000, 3_000, 9.0), 3);
    }

    /// The clock animations read stood still after a few hours at a high frame
    /// rate, because each frame's step was added to an `f32` that had grown too
    /// large to take it. Summed in a `Duration` it keeps time; only the reading
    /// is an `f32`.
    #[test]
    fn the_animation_clock_keeps_time_after_hours_at_a_high_frame_rate() {
        use std::time::Duration;
        let frame = Duration::from_micros(333); // 3,000 frames a second
        let four_hours = Duration::from_secs(4 * 3600);
        let mut played = four_hours;
        let mut old = four_hours.as_secs_f32();
        for _ in 0..3_000 {
            played += frame;
            old += frame.as_secs_f32();
        }
        let moved = played.as_secs_f32() - four_hours.as_secs_f32();
        assert!(
            (moved - 0.999).abs() < 0.002,
            "a second of frames, {moved}s"
        );
        assert_eq!(old, four_hours.as_secs_f32(), "the old sum stood still");
    }

    #[test]
    fn direction_interpolates_the_short_way() {
        assert_eq!(lerp_direction(39_500, 500, 0.5), 0);
        assert_eq!(lerp_direction(0, 10_000, 0.5), 5);
    }
}
