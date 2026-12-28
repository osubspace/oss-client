//! The in-game HUD in Continuum's layout: energy gauge and digits (top), item icons
//! (left), weapon/toggle icons and timed effects (right), radar with the map square
//! above it (bottom right), messages (bottom left).

use oss_proto::objects::reference;
use oss_sim::{Ship, TileMap, cap, ship::active, tile, toggle};

use super::art::{Art, anim_frame};
use super::lvz::ScreenRefs;
use super::sandbox::Sandbox;
use super::view::{self, Canvas, color};
use crate::gfx::{Region, Renderer, TextureId};

/// Continuum's default `Radar:MapZoomFactor`.
/// Radar zoom when the arena doesn't say (`Radar:MapZoomFactor`).
const DEFAULT_MAP_ZOOM: u32 = 10;
const RADAR_MARGIN: f32 = 6.0;

/// The whole-map radar image, rebuilt when the view width (and so its zoom) changes.
pub struct RadarCache {
    texture: TextureId,
    full_dim: u32,
    built_for: u32,
    /// Map revision it was built from (doors and bricks change the picture).
    revision: u64,
    /// The image as it was last uploaded.
    pixels: Vec<u8>,
    /// The map's tiles it was drawn from, so that a change to a few of them
    /// redraws and uploads a few pixels rather than the whole image.
    cells: Vec<u8>,
}

pub fn draw(s: &mut Sandbox, c: &Canvas, r: &mut Renderer) {
    if !s.spectating {
        draw_energy(s, c, r);
        draw_items(s, c, r);
    }
    draw_radar(s, c, r);
    draw_messages(s, c, r);
    s.draw_safety(c, r);
}

/// Top of the item icon columns.
/// Measured against Continuum at a client area of 1888x1016: references 4 and 10
/// both sit at y = 460, twenty pixels above what the slope below gives. The twenty
/// is subtracted here rather than folded into the constant so it stays visible as
/// what it is.
const ICONS_TOP_MEASURED_SHIFT: f32 = 20.0;

/// Top of the icon columns: specials down the left, weapons down the right.
///
/// **One measured point, and a slope nobody has been able to check.** Continuum does
/// not re-lay-out when its window is resized — it keeps the size it started at and
/// clips — so only a single view height could be observed (measured against
/// Continuum on 2026-11-11, with screenshots). This is therefore
/// exact at h = 1016 and a guess at every other height: the 0.57 slope is still ours,
/// kept because it is the only one we have any basis for, shifted so it passes
/// through the one point we know. **A second view height would recover the real
/// formula**; until someone runs Continuum at one, do not read the slope as measured.
///
/// The row pitches built on top of this *are* confirmed: references 4 to 5 differ by
/// 175 (7 x 25) and 10 to 11 by 150 (6 x 25), exactly as below.
fn icons_top(c: &Canvas) -> f32 {
    (c.view_h * 0.57 + 1.0 - 100.0).floor() - ICONS_TOP_MEASURED_SHIFT
}

/// Side of the small radar.
pub(super) fn radar_dim(c: &Canvas) -> f32 {
    small_radar_dim(c.view_w)
}

fn small_radar_dim(view_w: f32) -> f32 {
    ((((view_w as u32 / 6) / 4) * 8) / 2) as f32
}

/// Where the radar goes on a screen this size: its side, and its top-left
/// corner.
///
/// Both radars hang from the same bottom-right corner, as in both original
/// clients: holding Alt grows the small radar up and to the left into the
/// whole-zone map, rather than opening a second map in the middle of the
/// screen. The whole-zone map keeps its size rule -- the whole map, as large as
/// the shorter side of the screen allows -- and only its place changed: it was
/// centred.
fn radar_place(view_w: f32, view_h: f32, big: bool) -> (f32, f32, f32) {
    let dim = if big {
        (view_w.min(view_h) - 40.0).floor().max(64.0)
    } else {
        small_radar_dim(view_w)
    };
    (
        dim,
        view_w - dim - RADAR_MARGIN,
        view_h - dim - RADAR_MARGIN,
    )
}

/// The map square a pixel position falls in, as Continuum names it: the map is 20
/// by 20 squares, columns A onwards and rows 1 onwards (nullspace
/// `Radar::RenderTime`, which divides the 1024-tile map by `1024 / 20`).
pub(super) fn map_coordinate(x: f32, y: f32) -> String {
    let cell = |v: f32| (v / 16.0 / (1024.0 / 20.0)).floor().clamp(0.0, 19.0) as u32;
    let col = char::from(b'A' + cell(x) as u8);
    format!("{col}{}", cell(y) + 1)
}

/// The line Continuum draws just above the radar: `"{hour}:{min}{am|pm}  {square}"`
/// (nullspace `Radar::RenderTime`), on the player's own wall clock. `std` has no
/// local time, so the time zone comes from `jiff`, which `env_logger` already brings
/// in; if the system zone can't be read it falls back to UTC rather than failing.
pub(super) fn radar_text(x: f32, y: f32) -> String {
    let (hour, minute) = crate::clock::local_hour_minute();
    format!("{}  {}", clock_text(hour, minute), map_coordinate(x, y))
}

/// A 12-hour clock with no leading zero on the hour, as nullspace's `sprintf` writes
/// it: `"3:07pm"`.
///
/// *One deliberate divergence, as with the sim's other nullspace-derived rules:*
/// nullspace only subtracts 12 when the hour is **above** 12, so between midnight and
/// 1am it prints `0:07am`. Every am/pm clock a player has ever read shows `12:07am`
/// there, so that is what this prints. **Settled by:** one Continuum screenshot taken
/// between midnight and 1am, which would say whether the 0 is Continuum's own.
fn clock_text(hour: i8, minute: i8) -> String {
    let pm = hour >= 12;
    let hour = match hour % 12 {
        0 => 12,
        h => h,
    };
    format!("{hour}:{minute:02}{}", if pm { "pm" } else { "am" })
}

/// Anchor points for LVZ screen objects, indexed by `oss_proto::objects::reference`
/// (the LVZ format's one-letter codes in brackets).
///
/// Sources: the LVZ format notes give each code's meaning, and nullspace (MIT)
/// implements four of them. **Eleven of the twelve were then measured against the
/// real Continuum** at a client area of 1888x1016, against the local subgame zone
/// (measured against Continuum on 2026-11-11, with screenshots). That run
/// also confirmed the convention this code
/// already used — **drawn top-left = reference point + offset** — by moving every
/// marker exactly -16 in both axes when the LVZ offset went 0 to -16.
///
/// | # | Code | Meaning                         | Status     |
/// |---|------|---------------------------------|------------|
/// | 0 | (none) | screen top-left               | measured   |
/// | 1 | C    | screen centre                   | measured   |
/// | 2 | B    | screen bottom-right             | measured   |
/// | 3 | S    | stat box bottom-right           | measured, both states |
/// | 4 | G    | specials (left items) top-right | measured (x exact; y at one height) |
/// | 5 | F    | specials bottom-right           | measured (pitch confirmed) |
/// | 6 | E    | below the energy bar            | measured (spectating: unverified) |
/// | 7 | T    | chat top-left                   | shape measured, not swept |
/// | 8 | R    | radar top-left                  | measured exactly |
/// | 9 | O    | radar text top-left             | measured, and it moves with the text |
/// | 10 | W   | weapons (right icons) top-left  | measured (x exact; y at one height) |
/// | 11 | V   | weapons bottom-left             | measured (pitch confirmed) |
///
/// Still open, and deliberately not guessed at: every y above comes from a single
/// view height (see [`icons_top`]); reference 7 moved with the number of chat lines
/// but was not swept; reference 6 while spectating was not observed; and nobody has
/// checked whether the Options -> Display gauges move 4, 5, 6, 10 or 11, which they
/// plausibly do — all the numbers here are for "Standard".
///
/// `radar_line` is the text drawn above the radar this frame, which reference 9
/// tracks character for character.
pub fn screen_refs(
    c: &Canvas,
    statbox_corner: (f32, f32),
    chat_top: f32,
    spectating: bool,
    radar_line: &str,
) -> ScreenRefs {
    let (w, h) = (c.view_w, c.view_h);
    let top = icons_top(c);
    let dim = radar_dim(c);
    let (rx, ry) = (w - dim - RADAR_MARGIN, h - dim - RADAR_MARGIN);
    // The icon's width alone. This was 37 ("icon (26) plus the count tab beside it"),
    // which the measurement disagreed with: Continuum puts references 4 and 5 at 26,
    // the same 26 reference 10 already used on the other side.
    let specials_right = 26.0;
    // nullspace: the health bar's height, or below the spectator text lines when
    // spectating (we show no energy bar then; our spectator line is one row).
    let below_energy = if spectating { 12.0 } else { 28.0 };
    [
        (0.0, 0.0),
        ((w / 2.0).floor(), (h / 2.0).floor()),
        (w, h),
        statbox_corner,
        (specials_right, top),
        (specials_right, top + 7.0 * 25.0),
        ((w / 2.0).floor(), below_energy),
        (0.0, chat_top),
        (rx, ry),
        // Not the radar's corner: the top-left of the radar's own text run, which is
        // right-aligned to the radar's right edge, so this slides as the line changes
        // width. Continuum was watched doing exactly that — turning Options -> Radar
        // -> "Show Clock" off dropped six characters and moved the point +48px.
        (
            rx + dim - 8.0 * radar_line.chars().count() as f32,
            ry - 16.0,
        ),
        (w - 26.0, top),
        (w - 26.0, top + 6.0 * 25.0),
    ]
}

/// Half the energy bar, at the client area it was measured on.
///
/// 480 across, centred, measured against Continuum at 1888x1016 -- where it
/// leaves 704 pixels either side and nothing can reach it.
const BAR_HALF: f32 = 240.0;

/// The least the bar is squeezed to while the player list is in its way. Below
/// that it is left out, so what is drawn is still a gauge.
const BAR_HALF_MIN: f32 = 80.0;

/// Half the frame drawn over the middle of the bar (`hlthbar`, 116 across).
const FRAME_HALF: f32 = 58.0;

/// Clear space kept between the player list and the gauge: one glyph.
const STATBOX_GAP: f32 = 8.0;

/// How far right the player list reaches, in game pixels, or 0 while it is closed.
///
/// Read off the list's own anchor (LVZ reference 3, its bottom-right corner, the
/// right edge of the rectangle it draws) rather than worked out here, so the
/// gauge follows whichever view the list is in, at whatever width that view
/// has. It was a constant sized for the default view, and the full view --
/// squad, wins, losses, rating and average -- is 452 across, four times wider;
/// no constant here can stay right as the list gains a view, and this one has
/// nothing to keep in step. The anchor is set when the list is drawn, which is
/// after the HUD, so this is the previous frame's: the gauge catches up with a
/// change of view one frame later.
fn statbox_right(s: &Sandbox) -> f32 {
    s.screen_refs[usize::from(reference::STATS_BOX)].0
}

/// What of the top-centre gauge there is room to draw.
#[derive(Debug, PartialEq)]
struct Gauge {
    /// Half the bar's width, or `None` when the player list leaves no room for one.
    bar_half: Option<f32>,
    /// The frame over the middle of the bar.
    frame: bool,
}

/// What of the gauge fits on a view `view_w` game pixels across when the player
/// list reaches `list_right` (0 while it is closed).
///
/// With nothing in the way the bar is the measured 480, as wide as the view
/// allows and never below [`BAR_HALF_MIN`]: that is every ordinary view, including
/// a fullscreen 1080p view, where the layout was confirmed to look right.
/// Continuum was only ever measured at a view wide enough that its list cannot
/// reach the centre, so it never had to decide what to do when it does, and there
/// is no reference for it; everything below is ours.
///
/// The list is drawn over the HUD, so a gauge that reaches it is a gauge with a
/// hole in it, and a narrow view or a wide list view makes that happen: a
/// twelve-character name at scale 2 on a 1280-wide window did it, and so does the
/// full view on a 1280-wide window at scale 1. So the bar gives way, symmetrically
/// because staying centred is the one thing about it that is not negotiable, down
/// to [`BAR_HALF_MIN`]. When the list reaches so far that even that does not fit,
/// the bar is left out rather than drawn under the list; the energy number at the
/// top right still reads it, and closing the list brings the bar back.
fn gauge(view_w: f32, list_right: f32) -> Gauge {
    let centre = (view_w / 2.0).floor();
    if list_right <= 0.0 {
        return Gauge {
            bar_half: Some(BAR_HALF.min(centre).max(BAR_HALF_MIN)),
            frame: true,
        };
    }
    let room = centre - list_right - STATBOX_GAP;
    Gauge {
        bar_half: (room >= BAR_HALF_MIN).then_some(BAR_HALF.min(room)),
        frame: room >= FRAME_HALF,
    }
}

fn draw_energy(s: &Sandbox, c: &Canvas, r: &mut Renderer) {
    let me = s.me();
    let a = &s.art;
    let settings = &s.world.settings.ships[me.kind as usize];
    let white = [1.0; 4];
    let center_x = (c.view_w / 2.0).floor();
    let center_y = 14.0;
    let g = a.gradient;
    let max_possible = settings.maximum_energy.max(1) as f32;
    let ship_max = me.stats.max_energy.max(1) as f32;
    let energy = me.energy.max(0) as f32 / 1000.0;
    let frac = (energy / ship_max).clamp(0.0, 1.0);

    let fit = gauge(c.view_w, statbox_right(s));
    if g.w > 0
        && let Some(half) = fit.bar_half
    {
        // Background track, current-max track, then the pulsing energy bar.
        let top_w = ship_max / max_possible * half;
        c.ui(
            r,
            g.frame(1, 1, 5),
            center_x - half,
            center_y - 4.0,
            Some((half * 2.0, 2.0)),
            white,
        );
        c.ui(
            r,
            g.frame(1, 1, 0),
            center_x - top_w,
            center_y - 4.0,
            Some((top_w * 2.0, 2.0)),
            white,
        );
        let row = if frac > 0.5 {
            0
        } else if frac > 0.25 {
            1
        } else {
            2
        };
        let bar = anim_frame(g, 1, 1, row * 14, 14, 1.4, s.clock);
        let w = (frac * top_w).round();
        c.ui(r, bar, center_x - w, center_y, Some((w * 2.0, 6.0)), white);
    }
    if a.hlthbar.w > 0 && fit.frame {
        c.ui(
            r,
            a.hlthbar.frame(116, 28, 0),
            center_x - FRAME_HALF,
            0.0,
            None,
            white,
        );
    }

    // Energy number, right-aligned at the top right.
    if a.engyfont.w > 0 {
        let mut value = energy as u32;
        let mut i = 1.0;
        loop {
            c.ui(
                r,
                a.engyfont.frame(16, 24, value % 10),
                c.view_w - i * 16.0,
                0.0,
                None,
                white,
            );
            value /= 10;
            i += 1.0;
            if value == 0 {
                break;
            }
        }
    }
}

/// Icon index in `Icons.bm2` for the gun indicator, or `None` without guns.
fn gun_icon(me: &Ship) -> Option<u32> {
    if me.guns == 0 {
        return None;
    }
    let mut start = 0;
    if me.has(cap::MULTIFIRE) {
        start = if me.multifire { 3 } else { 6 };
    }
    if me.has(cap::BOUNCING_BULLETS) {
        start += 9;
    }
    Some(start + me.guns as u32 - 1)
}

fn bomb_icon(me: &Ship) -> Option<u32> {
    if me.bombs == 0 {
        return None;
    }
    let start = 18
        + match (me.has(cap::PROXIMITY), me.shrapnel > 0) {
            (false, false) => 0,
            (true, false) => 3,
            (false, true) => 6,
            (true, true) => 9,
        };
    Some(start + me.bombs as u32 - 1)
}

fn draw_items(s: &Sandbox, c: &Canvas, r: &mut Renderer) {
    let a: &Art = &s.art;
    let me = s.me();
    let white = [1.0; 4];
    if a.icons.w == 0 || !me.is_alive() {
        return;
    }
    let icon = |i: u32| a.icons.frame(26, 24, i);
    // Thin "empty slot" markers cut from the icon sheet.
    let empty_left = a.icons.sub(152, 120, 4, 24);
    let empty_right = a.icons.sub(78, 120, 4, 24);
    let y_top = icons_top(c);

    // Left column: counted items.
    let mut y = y_top;
    let items = &me.items;
    for (count, index) in [
        (items.bursts, 30),
        (items.repels, 31),
        (items.decoys, 40),
        (items.thors, 41),
        (items.bricks, 42),
        (items.rockets, 43),
        (items.portals, 46),
    ] {
        if count > 0 {
            c.ui(r, icon(index), 0.0, y, None, white);
            if count > 1 && a.icondoor.w > 0 {
                c.ui(
                    r,
                    a.icondoor.frame(11, 13, count.min(10) as u32),
                    23.0,
                    y + 5.0,
                    None,
                    white,
                );
            }
        } else {
            c.ui(r, empty_left, 0.0, y, None, white);
        }
        y += 25.0;
    }

    // Right column: guns, bombs, then the four toggles.
    let x = c.view_w - 26.0;
    let mut y = y_top;
    let mut slot = |index: Option<u32>, y: &mut f32| {
        match index {
            Some(i) => c.ui(r, icon(i), x, *y, None, white),
            None => c.ui(r, empty_right, x + 22.0, *y, None, white),
        }
        *y += 25.0;
    };
    slot(gun_icon(me), &mut y);
    slot(bomb_icon(me), &mut y);
    for (capability, bit, on_icon) in [
        (cap::STEALTH, toggle::STEALTH, 32),
        (cap::CLOAK, toggle::CLOAK, 34),
        (cap::XRADAR, toggle::XRADAR, 36),
        (cap::ANTIWARP, toggle::ANTIWARP, 38),
    ] {
        let index = me
            .has(capability)
            .then(|| if me.is_on(bit) { on_icon } else { on_icon + 1 });
        slot(index, &mut y);
    }

    // Timed effects with time left, under the energy digits.
    let tick = s.world.tick;
    let settings = &s.world.settings.ships[me.kind as usize];
    let secs = |end: u32| end.wrapping_sub(tick) as f32 / 100.0;
    let mut timed = |sheet: Region, y: f32, label: String| {
        let n = sheet.frame_count(16, 16);
        if n > 0 {
            c.ui(
                r,
                anim_frame(sheet, 16, 16, 0, n, 1.0, s.clock),
                c.view_w - 16.0,
                y - 8.0,
                None,
                white,
            );
        }
        c.text_right(r, c.view_w - 18.0, y - 4.0, color::YELLOW, &label);
    };
    if active(tick, me.shield_end_tick) {
        let total = settings.shields_time.max(1) as f32 / 100.0;
        timed(
            a.shield,
            85.0,
            format!("{}%", (secs(me.shield_end_tick) / total * 100.0) as u32),
        );
    }
    if active(tick, me.super_end_tick) {
        timed(
            a.superpower,
            101.0,
            format!("{:.1}", secs(me.super_end_tick)),
        );
    }
    if let Some((_, end)) = me.portal {
        timed(a.warppnt, 133.0, format!("{:.1}", secs(end)));
    }
    if active(tick, me.rocket_end_tick) {
        c.text_right(
            r,
            c.view_w - 18.0,
            145.0,
            color::YELLOW,
            &format!("Rocket {:.1}", secs(me.rocket_end_tick)),
        );
    }
    if active(tick, me.shutdown_end_tick) {
        c.text_right(r, c.view_w - 18.0, 157.0, color::RED, "Engines shut down");
    }
}

fn ensure_radar(s: &mut Sandbox, r: &mut Renderer, view_w: u32) {
    let revision = s.map_revision;
    // Radar:MapZoomFactor: the whole map is (screen width * 8 / zoom) pixels across,
    // as in nullspace.
    let zoom = s.map_zoom().unwrap_or(DEFAULT_MAP_ZOOM).max(1);
    let full_dim = (view_w * 8 / zoom).clamp(64, 4096);
    if let Some(rd) = s.radar.as_mut()
        && rd.built_for == view_w
        && rd.full_dim == full_dim
    {
        if rd.revision == revision {
            return;
        }
        // Doors opening and closing are most of what changes the map, and in
        // some arenas they change every tick: redrawing the whole image for them,
        // and sending all of it to the GPU, was most of a frame at 1080p. Only
        // the tiles that changed are redrawn, and only their pixels go.
        let now = s.world.map.cells();
        if let Some(rects) = redraw_changed(&mut rd.pixels, &mut rd.cells, now, full_dim) {
            for rect in rects {
                r.update_texture_rect(rd.texture, &rd.pixels, full_dim, rect);
            }
            rd.revision = revision;
            return;
        }
    }
    let pixels = radar_image(&s.world.map, full_dim);
    let cells = s.world.map.cells().to_vec();
    match &mut s.radar {
        Some(rd) if rd.full_dim == full_dim => {
            r.update_texture(rd.texture, &pixels);
            rd.built_for = view_w;
            rd.revision = revision;
            rd.pixels = pixels;
            rd.cells = cells;
        }
        Some(rd) => {
            r.recreate_texture(rd.texture, full_dim, full_dim, &pixels);
            *rd = RadarCache {
                texture: rd.texture,
                full_dim,
                built_for: view_w,
                revision,
                pixels,
                cells,
            };
        }
        None => {
            let texture = r.create_texture(full_dim, full_dim, &pixels);
            s.radar = Some(RadarCache {
                texture,
                full_dim,
                built_for: view_w,
                revision,
                pixels,
                cells,
            });
        }
    }
}

/// Past this many changed tiles the whole radar image is redrawn instead: an
/// arena change, say, rather than doors.
const RADAR_REDRAW_LIMIT: usize = 16 * 1024;

/// A rectangle of the radar image: x, y, width, height, in pixels.
type Rect = (u32, u32, u32, u32);

/// Brings `pixels`, the radar image `dim` square drawn from `cells`, up to date
/// with the map's tiles `now`, redrawing only the pixels of tiles that changed,
/// exactly as [`radar_image`] would draw them. Returns rectangles of the image
/// that together cover every pixel that may differ from what was uploaded, or
/// `None` if so much changed that the image should be drawn again from scratch.
fn redraw_changed(pixels: &mut [u8], cells: &mut [u8], now: &[u8], dim: u32) -> Option<Vec<Rect>> {
    const N: usize = 1024;
    if cells.len() != N * N || now.len() != N * N || pixels.len() != (dim * dim * 4) as usize {
        return None;
    }
    // Doors are reported as changed every time their timer comes round, even
    // when they come out as they were -- in some arenas every tick, and nothing
    // on the map moves. A straight comparison of the whole map says so fastest.
    if cells == now {
        return Some(Vec::new());
    }
    let mut changed = Vec::new();
    // Compared eight tiles at a time: the whole map is a megabyte, and on a
    // frame where doors moved this is most of the work.
    let (was, is) = (cells.as_chunks::<8>().0, now.as_chunks::<8>().0);
    for (i, (old, new)) in was.iter().zip(is).enumerate() {
        if old != new {
            changed.extend((0..8).filter(|&j| old[j] != new[j]).map(|j| i * 8 + j));
            if changed.len() > RADAR_REDRAW_LIMIT {
                return None;
            }
        }
    }
    cells.copy_from_slice(now);
    let n = dim as usize;
    let mut dirty: Vec<Rect> = Vec::with_capacity(changed.len());
    for i in changed {
        let (tx, ty) = ((i % N) as u32, (i / N) as u32);
        if dim < 1024 {
            // One pixel stands for several tiles and shows the last of them
            // drawn, in the order `radar_image` draws them: so the pixel is
            // worked out again from all of its tiles.
            let (px, py) = (tx * dim / 1024, ty * dim / 1024);
            let (xs, ys) = (radar_tiles_of(px, dim), radar_tiles_of(py, dim));
            let shown = ys
                .rev()
                .flat_map(|y| {
                    let row = &now[y as usize * N..];
                    xs.clone().rev().map(move |x| row[x as usize])
                })
                .find(|&id| !radar_skips(id));
            let rgba = shown.map_or(RADAR_BG, radar_color);
            let at = (py as usize * n + px as usize) * 4;
            pixels[at..at + 4].copy_from_slice(&rgba);
            dirty.push((px, py, 1, 1));
        } else {
            let rgba = radar_color(now[i]);
            let (xs, ys) = (radar_pixels_of(tx, dim), radar_pixels_of(ty, dim));
            for y in ys.clone() {
                for x in xs.clone() {
                    let at = (y as usize * n + x as usize) * 4;
                    pixels[at..at + 4].copy_from_slice(&rgba);
                }
            }
            dirty.push((xs.start, ys.start, xs.len() as u32, ys.len() as u32));
        }
    }
    Some(merge_rows(dirty))
}

/// Joins rectangles into bands of rows: every rectangle whose rows touch or
/// overlap a band's goes into it, and each band becomes one rectangle as wide as
/// what is in it. A handful of uploads rather than one per door, without
/// sending the whole width of the map between two doors far apart.
fn merge_rows(mut rects: Vec<Rect>) -> Vec<Rect> {
    rects.sort_unstable_by_key(|r| (r.1, r.0));
    let mut out: Vec<Rect> = Vec::new();
    for (x, y, w, h) in rects {
        match out.last_mut() {
            Some(b) if y <= b.1 + b.3 => {
                let (x0, x1) = (b.0.min(x), (b.0 + b.2).max(x + w));
                b.3 = (b.1 + b.3).max(y + h) - b.1;
                (b.0, b.2) = (x0, x1 - x0);
            }
            _ => out.push((x, y, w, h)),
        }
    }
    out
}

/// The tiles one pixel of a radar `dim` across (under 1024) stands for, along one
/// axis: those `t` with `t * dim / 1024 == p`.
fn radar_tiles_of(p: u32, dim: u32) -> std::ops::Range<u32> {
    let lo = (p * 1024).div_ceil(dim);
    let hi = ((p + 1) * 1024).div_ceil(dim).min(1024);
    lo..hi
}

/// The pixels one tile covers on a radar `dim` across (1024 or more), along one
/// axis: those `g` with `g * 1024 / dim == t`.
fn radar_pixels_of(t: u32, dim: u32) -> std::ops::Range<u32> {
    let lo = (t * dim).div_ceil(1024);
    let hi = ((t + 1) * dim).div_ceil(1024).min(dim);
    lo..hi
}

/// The radar's background, which empty space, flags and the tiles with no
/// picture are drawn as.
const RADAR_BG: [u8; 4] = [10, 25, 10, 255];

/// A tile the downsampled radar leaves out, so that the wall beside it shows.
fn radar_skips(id: u8) -> bool {
    id == 0 || id == tile::FLAG || id > 241
}

/// A tile's colour on the radar, as Continuum's.
fn radar_color(id: u8) -> [u8; 4] {
    match id {
        0 | tile::FLAG | 242.. => RADAR_BG,
        tile::SAFE => [24, 82, 24, 255],
        tile::GOAL => [255, 57, 8, 255],
        tile::FIRST_DOOR..=tile::LAST_DOOR => [173, 173, 173, 255],
        _ => [90, 90, 90, 255],
    }
}

fn draw_radar(s: &mut Sandbox, c: &Canvas, r: &mut Renderer) {
    ensure_radar(s, r, c.view_w as u32);
    let Some(radar) = s.radar.as_ref() else {
        return;
    };
    let full = radar.full_dim as f32;
    let me = s.me();
    let to_radar = |px: f32| px * full / 16384.0;
    // The whole map while Alt is held; otherwise about a sixth of the screen
    // width, as in Continuum. Both from the bottom-right corner.
    let (dim, x0, y0) = radar_place(c.view_w, c.view_h, s.big_radar);
    let (min_x, min_y) = if s.big_radar {
        (0.0, 0.0)
    } else {
        // Centred on the camera (your ship, or the spectator view).
        let p = oss_sim::Vec2::new(c.cam.0 as i32, c.cam.1 as i32);
        let min_x = (to_radar(p.x as f32) - dim / 2.0)
            .floor()
            .clamp(0.0, (full - dim).max(0.0));
        let min_y = (to_radar(p.y as f32) - dim / 2.0)
            .floor()
            .clamp(0.0, (full - dim).max(0.0));
        (min_x, min_y)
    };
    if dim < 8.0 {
        return;
    }
    // Radar texels per screen pixel (1 for the small radar).
    let k = if s.big_radar { full / dim } else { 1.0 };
    let region = if s.big_radar {
        Region {
            x: 0,
            y: 0,
            w: radar.full_dim,
            h: radar.full_dim,
        }
    } else {
        Region {
            x: min_x as u32,
            y: min_y as u32,
            w: dim as u32,
            h: dim as u32,
        }
    };
    c.ui_tex(r, radar.texture, region, x0, y0, Some((dim, dim)), [1.0; 4]);
    if !s.big_radar {
        // Where Continuum puts it, measured: right-aligned to the radar's own right
        // edge (not the screen's), with the glyph row's top 16px above the radar.
        // This used to be `view_w - 5` and `-14`, which put the run one pixel right
        // and two pixels low; reference 9 is the top-left of this very run, so the
        // two have to agree.
        c.text_right(r, x0 + dim, y0 - 16.0, color::WHITE, &s.radar_line);
    }

    let mut dot = |px: f32, py: f32, size: f32, rgba: [f32; 4]| {
        let (rx, ry) = ((to_radar(px) - min_x) / k, (to_radar(py) - min_y) / k);
        if rx >= 0.0 && ry >= 0.0 && rx < dim - 1.0 && ry < dim - 1.0 {
            c.rect(
                r,
                x0 + view::floor(rx),
                y0 + view::floor(ry),
                size,
                size,
                rgba,
            );
        }
    };
    for g in s.world.greens() {
        dot(
            g.x as f32 * 16.0 + 8.0,
            g.y as f32 * 16.0 + 8.0,
            2.0,
            [0.2, 0.9, 0.2, 1.0],
        );
    }
    // Ships: you blink yellow, team yellow, enemies blue (stealth hides enemies
    // unless your X-radar is on).
    let blink = (s.clock * 2.5).fract() < 0.5;
    let xradar = s.xradar();
    for ship in &s.world.ships {
        // A turret has no mark of its own: its host's is for both.
        if !ship.is_alive() || s.shown_host(ship.id).is_some() {
            continue;
        }
        let is_me = ship.id == me.id;
        // A turret without stealth gives its host away (nullspace `Radar`, MIT).
        let stealthy = |id| {
            let i = s.world.ship_index(id);
            i.is_none_or(|i| s.world.ships[i].is_on(toggle::STEALTH))
        };
        let hidden =
            ship.freq != me.freq && !xradar && stealthy(ship.id) && s.riders(ship.id).all(stealthy);
        if (is_me && !blink) || hidden {
            continue;
        }
        let (x, y) = ship.pos.to_f32();
        let marks = s.palette.marks();
        let rgba = if s.radar_flagger(ship.id) {
            marks.flagger
        } else if ship.freq == me.freq {
            marks.team
        } else {
            marks.enemy
        };
        dot(x, y, 2.0, rgba);
    }
    // Ship:SeeBombLevel / SeeMines: bombs and mines your ship can see on radar.
    if !s.spectating {
        let ship = &s.world.settings.ships[me.kind as usize % 8];
        for pr in &s.world.projectiles {
            let seen = match pr.kind {
                oss_sim::ProjectileKind::Bomb => {
                    ship.see_bomb_level > 0 && pr.level + 1 >= ship.see_bomb_level
                }
                oss_sim::ProjectileKind::Mine => ship.see_mines,
                _ => false,
            };
            if seen {
                let (x, y) = pr.pos.to_f32();
                dot(x, y, 2.0, s.palette.marks().weapon);
            }
        }
    }
    // Soccer:BallLocation: free balls always show.
    if s.world.settings.soccer.ball_location {
        for b in s.balls.balls.iter().flatten() {
            if b.state != super::balls::BallState::Carried {
                let (x, y) = b.pixels();
                dot(x as f32, y as f32, 2.0, s.palette.marks().ball);
            }
        }
    }

    // Border.
    let b = [0.45, 0.45, 0.5, 1.0];
    c.rect(r, x0 - 1.0, y0 - 1.0, dim + 2.0, 1.0, b);
    c.rect(r, x0 - 1.0, y0 + dim, dim + 2.0, 1.0, b);
    c.rect(r, x0 - 1.0, y0, 1.0, dim, b);
    c.rect(r, x0 + dim, y0, 1.0, dim, b);
}

fn draw_messages(s: &Sandbox, c: &Canvas, r: &mut Renderer) {
    let me = s.me();
    // Flags: what you carry (and when they drop), and what your team holds.
    let carried = s.carried_flags();
    let held = s.flags.owned_by(me.freq);
    let mut flag_line = String::new();
    if carried > 0 {
        flag_line = format!("Flags:{carried}");
        if let Some(left) = s.flag_time_left() {
            flag_line += &format!(" {}:{:02}", left as u32 / 60, left as u32 % 60);
        }
    } else if held > 0 && !s.spectating {
        flag_line = format!("Team flags:{held}");
    }
    if !flag_line.is_empty() {
        c.text_right(r, c.view_w - 4.0, 26.0, color::YELLOW, &flag_line);
    }
    if s.recording() {
        c.text_right(r, c.view_w - 4.0, 50.0, color::RED, "REC");
    }
    if s.is_replay() {
        c.text_right(r, c.view_w - 4.0, 50.0, color::GREEN, "REPLAY");
    }
    if let Some(left) = s.crown_time_left() {
        let line = format!("Crown {}:{:02}", left as u32 / 60, left as u32 % 60);
        c.text_right(r, c.view_w - 4.0, 38.0, color::YELLOW, &line);
    }
    if !me.is_alive() && !s.spectating {
        let msg = "You have been destroyed";
        c.text(
            r,
            ((c.view_w - msg.len() as f32 * 8.0) / 2.0).floor(),
            (c.view_h / 2.0 - 40.0).floor(),
            color::RED,
            msg,
        );
    }
    // Off by default: nothing is put into words for a line that is not shown.
    if s.fps_view == FpsView::Off {
        return;
    }
    let present = format!("{:?}", r.present_mode);
    if let Some(line) = fps_line(
        s.fps_view,
        s.fps(),
        s.ping_ms(),
        c.scale,
        &present,
        s.world.tick,
    ) {
        c.text(r, 4.0, fps_line_y(s.statbox_corner.1), color::WHITE, &line);
    }
}

/// What the frame-rate key shows. Each press moves to the next.
///
/// The line used to be one thing: `260 fps  scale 1x  Mailbox  tick 842498`.
/// Two of those four words are renderer internals, and a player reading the
/// line has no way to know what "Mailbox tick" means. So a
/// first press now shows what a player can act on -- how smooth the game is
/// running and how far away the zone is -- and the rest waits behind a second
/// press, where whoever is chasing a fault will look for it. A key rather than
/// a settings box, because the people who want the detail are the ones who
/// will press a key twice, and nobody else meets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FpsView {
    /// Nothing on screen.
    #[default]
    Off,
    /// Frames per second, and the ping online.
    Plain,
    /// The plain line, then the pixel scale, how frames reach the screen, and
    /// the game's tick count.
    Detail,
}

impl FpsView {
    /// The view the next press of the key shows.
    pub fn next(self) -> Self {
        match self {
            FpsView::Off => FpsView::Plain,
            FpsView::Plain => FpsView::Detail,
            FpsView::Detail => FpsView::Off,
        }
    }
}

/// The frame-rate line for `view`, or `None` when it is off.
///
/// `ping_ms` is `None` offline and while no round trip has been measured, and
/// is then left out rather than shown as a guess. It is measured to 10 ms, so
/// anything quicker is shown as under that rather than as nought. `present` is how finished frames reach the screen (vsync, or
/// one of the modes that do not wait for it), which is what decides whether
/// the frame rate is capped at the display's.
fn fps_line(
    view: FpsView,
    fps: f32,
    ping_ms: Option<u64>,
    scale: f32,
    present: &str,
    tick: u32,
) -> Option<String> {
    let mut line = format!("{fps:.0} fps");
    match ping_ms {
        Some(ms) if ms < 10 => line += "  ping <10 ms",
        Some(ms) => line += &format!("  ping {ms} ms"),
        None => {}
    }
    match view {
        FpsView::Off => None,
        FpsView::Plain => Some(line),
        FpsView::Detail => Some(format!(
            "{line}  scale {scale}x  present {present}  tick {tick}"
        )),
    }
}

/// Where the F12 frame-rate line is drawn, given the bottom edge of the player
/// list (`0.0` while the list is hidden).
///
/// It used to be a fixed `y = 30`, which is **exactly** the second row of the
/// player list: `BORDER + HEADER_HEIGHT + 1 + ROW` in [`super::statbox`] is
/// `3 + 14 + 1 + 12`. The list is drawn after this, so online -- where there is
/// always more than one player -- the second name was painted straight over the
/// frame rate, and F12 looked as though it did nothing. Measured on 2026-11-17
/// against a local zone with three other players: "122 fps" came out as "bot2ps".
/// Offline there is only ever one row, so the sandbox showed it perfectly, which
/// is why reading the code twice did not find this.
pub(super) fn fps_line_y(statbox_bottom: f32) -> f32 {
    /// Where it sits with no player list under it: the old place.
    const TOP: f32 = 30.0;
    /// Clear of the list's bottom border.
    const GAP: f32 = 4.0;
    if statbox_bottom > 0.0 {
        statbox_bottom + GAP
    } else {
        TOP
    }
}

/// Builds the whole-map radar image, `dim`×`dim` RGBA. Colours match Continuum's radar.
///
/// Shrunk (`dim` under 1024), a pixel stands for several tiles and shows the
/// last of them that is not left out, so a thin wall is never lost. Grown, the
/// pixel at (gx, gy) shows the tile at (gx * 1024 / dim, gy * 1024 / dim).
///
/// That is a million tiles or up to sixteen million pixels, on the frame an
/// arena is entered, so neither is worked out a pixel at a time: which pixel
/// (or tile) a column lands on is worked out once for the column, a tile's
/// colour once for the tile id, and, grown, a row of pixels is drawn once for
/// each row of tiles and copied to the pixel rows below it that show the same
/// tiles. The image is the one the plain reading gives, byte for byte (see
/// `the_radar_image_is_the_plain_one` below).
pub fn radar_image(map: &TileMap, dim: u32) -> Vec<u8> {
    const N: usize = 1024;
    let n = dim as usize;
    let cells = map.cells();
    let colors: [[u8; 4]; 256] = std::array::from_fn(|id| radar_color(id as u8));
    if cells.len() != N * N {
        // Never so; and then the plain reading, which asks the map tile by tile.
        return radar_image_plain(map, dim);
    }
    let mut out = vec![0u8; n * n * 4];
    if n < N {
        for px in out.as_chunks_mut::<4>().0 {
            *px = RADAR_BG;
        }
        // Downsampling: draw every non-empty tile so thin walls are never lost.
        let columns: Vec<usize> = (0..N).map(|x| x * n / N * 4).collect();
        for (y, tiles) in cells.as_chunks::<N>().0.iter().enumerate() {
            let row = &mut out[(y * n / N) * n * 4..][..n * 4];
            for (&id, &at) in tiles.iter().zip(&columns) {
                if !radar_skips(id) {
                    row[at..at + 4].copy_from_slice(&colors[usize::from(id)]);
                }
            }
        }
    } else {
        let columns: Vec<usize> = (0..n).map(|gx| gx * N / n).collect();
        // The row of tiles last drawn, and the pixel row it was drawn on.
        let mut drawn: Option<(usize, usize)> = None;
        for gy in 0..n {
            let y = gy * N / n;
            let at = gy * n * 4;
            match drawn {
                Some((tiles, from)) if tiles == y => out.copy_within(from..from + n * 4, at),
                _ => {
                    let tiles = &cells[y * N..][..N];
                    let row = out[at..at + n * 4].as_chunks_mut::<4>().0;
                    for (px, &tx) in row.iter_mut().zip(&columns) {
                        *px = colors[usize::from(tiles[tx])];
                    }
                    drawn = Some((y, at));
                }
            }
        }
    }
    out
}

/// [`radar_image`] as it is defined, a tile and a pixel at a time: what the
/// quick form is held to.
fn radar_image_plain(map: &TileMap, dim: u32) -> Vec<u8> {
    let n = dim as usize;
    let mut out = vec![0u8; n * n * 4];
    for px in out.as_chunks_mut::<4>().0 {
        *px = RADAR_BG;
    }
    if dim < 1024 {
        for y in 0..1024u32 {
            let dy = (y * dim / 1024) as usize;
            for x in 0..1024u32 {
                let id = map.get(x as i32, y as i32);
                if radar_skips(id) {
                    continue;
                }
                let i = (dy * n + (x * dim / 1024) as usize) * 4;
                out[i..i + 4].copy_from_slice(&radar_color(id));
            }
        }
    } else {
        for gy in 0..dim {
            let y = gy * 1024 / dim;
            for gx in 0..dim {
                let id = map.get((gx * 1024 / dim) as i32, y as i32);
                let i = (gy as usize * n + gx as usize) * 4;
                out[i..i + 4].copy_from_slice(&radar_color(id));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game::statbox;

    /// Every view the player list can be in, laid out the way the game lays it out,
    /// each with the right edge the game would publish for it (`statbox_right`).
    ///
    /// The players are the worst case for width: the longest names, a squad that
    /// fills its column, and scores of every length up to ten digits.
    fn every_list_view() -> Vec<(statbox::View, f32)> {
        let players: Vec<statbox::Entry> = (0..4)
            .map(|i| statbox::Entry {
                pid: i,
                name: "LongNamedPilot".into(),
                squad: "LongSquad10".into(),
                freq: i % 2,
                kill_points: 10i32.pow(i as u32 * 3),
                flag_points: 1_000_000_000,
                wins: 12_345,
                losses: 6_789,
                flags: 1_234,
                ..Default::default()
            })
            .collect();
        let mut views = Vec::new();
        let mut list = statbox::StatBox::default();
        // F2 walks the views and ends on Hidden, which has no width.
        loop {
            if let Some(l) = list.layout(0, &players) {
                // `Sandbox::draw_statbox`: the corner is the rectangle's right
                // edge, which is `x + w` plus the three pixels it is drawn wider by.
                let (x, _, w, _) = l.rect;
                views.push((list.view, x + w + 3.0));
            }
            list.cycle();
            if list.view == statbox::View::default() {
                break;
            }
        }
        views
    }

    /// "A tiny bit of overlap with the energy bar and the player name/score/
    /// squad area." The first time it was a long name on a narrow view; the second
    /// time it was the full view, 452 across, on a window of the ordinary size. The
    /// rule that holds both, and every list view added later: **whatever the list
    /// is, and however wide the view, the gauge does not reach it.** Swept over
    /// every view at every width from nothing to 8K, because a fix for the cases
    /// somebody has seen is how this came back.
    #[test]
    fn the_energy_gauge_never_reaches_the_player_list() {
        let views = every_list_view();
        assert!(views.len() >= 6, "every view but the hidden one: {views:?}");
        for (view, right) in views {
            for width in 0..=7680 {
                let view_w = width as f32;
                let centre = (view_w / 2.0).floor();
                let fit = gauge(view_w, right);
                if let Some(half) = fit.bar_half {
                    assert!(
                        centre - half >= right,
                        "{view:?} on a {width}-wide view: the bar starts at {} and the list ends at {right}",
                        centre - half
                    );
                    assert!(
                        (BAR_HALF_MIN..=BAR_HALF).contains(&half),
                        "{view:?} {width}"
                    );
                }
                if fit.frame {
                    assert!(
                        centre - FRAME_HALF >= right,
                        "{view:?} on a {width}-wide view: the frame starts at {} and the list ends at {right}",
                        centre - FRAME_HALF
                    );
                }
            }
        }
    }

    /// The other half of the rule, which the sweep above cannot say: the gauge
    /// gives way only where it has to. The measured 480 stays on every view and
    /// every list that leave room for it, and a list wider than the room is the
    /// only thing that makes the bar leave.
    #[test]
    fn the_energy_gauge_keeps_its_measured_width_wherever_it_fits() {
        for (view, right) in every_list_view() {
            // The client area it was measured at, and fullscreen 1080p: every
            // view, the widest included, leaves the bar alone.
            for width in [1888.0, 1920.0, 2560.0] {
                assert_eq!(
                    gauge(width, right),
                    Gauge {
                        bar_half: Some(BAR_HALF),
                        frame: true
                    },
                    "{view:?} on {width}"
                );
            }
        }
        // Nothing open, nothing in the way: the measured bar however small the
        // window, which is what it always was.
        for width in [1920.0, 960.0, 640.0, 200.0, 0.0] {
            let fit = gauge(width, 0.0);
            assert!(fit.frame, "{width}");
            assert!(fit.bar_half.is_some_and(|h| h >= BAR_HALF_MIN), "{width}");
        }
        assert_eq!(gauge(1280.0, 0.0).bar_half, Some(BAR_HALF));
        assert_eq!(gauge(0.0, 0.0).bar_half, Some(BAR_HALF_MIN));
    }

    /// The two reproductions, by the numbers they were seen at.
    #[test]
    fn the_two_ways_the_energy_bar_met_the_player_list() {
        let views = every_list_view();
        let right_of = |v| views.iter().find(|(w, _)| *w == v).expect("view").1;

        // Seen: a long name, 1280 at scale 2 -- a 640-pixel view -- in the default
        // view. The bar is squeezed, not dropped.
        let names = gauge(640.0, right_of(statbox::View::Names));
        assert!(names.bar_half.is_some_and(|h| h < BAR_HALF), "{names:?}");
        assert!(names.frame);

        // Seen: the full view on the default 1280-wide window at scale 1. The
        // bar ran from 400 to 880 and the list ends at 458. It is squeezed and
        // still there, still centred, and now clear.
        let full = right_of(statbox::View::Full);
        assert_eq!(full, 458.0, "the full view is 452 across plus its border");
        let half = gauge(1280.0, full)
            .bar_half
            .expect("room for a smaller bar");
        assert!(half < BAR_HALF);
        assert!(640.0 - half >= full + STATBOX_GAP);

        // And at scale 2 the full view reaches past the middle of the screen, so
        // there is no honest place for a centred bar: it is left out, not drawn
        // under the list.
        let squeezed = gauge(640.0, full);
        assert_eq!(squeezed.bar_half, None);
        assert!(!squeezed.frame);
    }

    /// Holding Alt drew the whole-zone map in the middle of the screen. Both
    /// original clients grow it out of the small radar instead, so its
    /// bottom-right corner is the small radar's, on every screen size.
    #[test]
    fn the_whole_zone_map_grows_from_the_small_radars_corner() {
        for (w, h) in [
            (640.0, 480.0),
            (1024.0, 768.0),
            (1280.0, 800.0),
            (1920.0, 1080.0),
        ] {
            let (small, sx, sy) = radar_place(w, h, false);
            let (big, bx, by) = radar_place(w, h, true);
            assert_eq!((bx + big, by + big), (sx + small, sy + small), "{w}x{h}");
            assert!(big > small, "{w}x{h}: it grows");
            assert!(bx >= 0.0 && by >= 0.0, "{w}x{h}: and stays on the screen");
            assert_eq!(
                big,
                (w.min(h) - 40.0).floor(),
                "{w}x{h}: the same size as before"
            );
        }
    }

    #[test]
    fn radar_keeps_thin_walls_when_downsampling() {
        let mut map = TileMap::empty();
        map.set(500, 500, 1);
        let img = radar_image(&map, 512);
        let i = (250 * 512 + 250) * 4;
        assert_eq!(&img[i..i + 4], &[90, 90, 90, 255]);
    }

    /// The quick drawing of the radar image gives the plain one's bytes: at
    /// every size the radar takes, shrunk and grown, the smallest and the
    /// largest allowed, sizes that divide 1024 and sizes that do not, over an
    /// arena with every kind of tile the radar tells apart and over an empty
    /// one.
    #[test]
    fn the_radar_image_is_the_plain_one() {
        let (arena, _) = arena_with_doors(7);
        for map in [&arena, &TileMap::empty()] {
            for dim in [
                64, 65, 312, 640, 1000, 1023, 1024, 1025, 1280, 1536, 1920, 2048, 2560, 4096,
            ] {
                assert!(
                    radar_image(map, dim) == radar_image_plain(map, dim),
                    "radar {dim} across"
                );
            }
        }
    }

    /// A made-up arena: walls, safe zone, goals, flags and a scattering of doors,
    /// some of them open (an open door is a flag tile, as the sim leaves it).
    fn arena_with_doors(seed: u32) -> (TileMap, Vec<(i32, i32)>) {
        let mut rng = seed;
        let mut next = move || {
            rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            rng >> 8
        };
        let mut map = TileMap::empty();
        let mut doors = Vec::new();
        for _ in 0..40_000 {
            let (x, y) = ((next() % 1024) as i32, (next() % 1024) as i32);
            let id = match next() % 10 {
                0 => tile::SAFE,
                1 => tile::GOAL,
                2 => tile::FLAG,
                3 => 250,
                4 | 5 => {
                    doors.push((x, y));
                    tile::FIRST_DOOR + (next() % 8) as u8
                }
                _ => 1 + (next() % 160) as u8,
            };
            map.set(x, y, id);
        }
        (map, doors)
    }

    /// Doors opening and closing redraw only their own pixels, and the picture
    /// that results is exactly the one drawn from scratch -- at every radar size,
    /// shrunk (where one pixel stands for several tiles and shows the last one
    /// drawn) or grown -- and the rectangles sent to the GPU cover every pixel
    /// that changed.
    #[test]
    fn a_door_changing_redraws_the_radar_exactly_as_from_scratch() {
        for dim in [64, 312, 640, 1000, 1024, 1536, 1920] {
            let (mut map, doors) = arena_with_doors(dim);
            let mut pixels = radar_image(&map, dim);
            let mut cells = map.cells().to_vec();
            for round in 0..6u32 {
                let mut uploaded = pixels.clone();
                for (k, &(x, y)) in doors.iter().enumerate() {
                    if (k as u32 + round).is_multiple_of(3) {
                        let shut = map.get(x, y) == tile::FLAG;
                        let id = tile::FIRST_DOOR + (k % 8) as u8;
                        map.set(x, y, if shut { id } else { tile::FLAG });
                    }
                }
                let rects = redraw_changed(&mut pixels, &mut cells, map.cells(), dim)
                    .expect("a few thousand doors are redrawn in place");
                let fresh = radar_image(&map, dim);
                assert!(pixels == fresh, "radar {dim}, round {round}: the picture");
                let n = dim as usize;
                for (x, y, w, h) in rects {
                    for row in y..y + h {
                        let at = (row as usize * n + x as usize) * 4;
                        let len = w as usize * 4;
                        uploaded[at..at + len].copy_from_slice(&pixels[at..at + len]);
                    }
                }
                assert!(uploaded == fresh, "radar {dim}, round {round}: the uploads");
            }
        }
    }

    /// An arena change is not redrawn tile by tile: past a limit the whole
    /// image is drawn again.
    #[test]
    fn a_whole_new_map_is_drawn_from_scratch() {
        let (old, _) = arena_with_doors(1);
        let (new, _) = arena_with_doors(2);
        let mut pixels = radar_image(&old, 312);
        let mut cells = old.cells().to_vec();
        assert_eq!(
            redraw_changed(&mut pixels, &mut cells, new.cells(), 312),
            None
        );
        assert_eq!(
            redraw_changed(&mut pixels, &mut cells, old.cells(), 312),
            Some(Vec::new()),
            "and nothing changed is nothing to send"
        );
    }

    #[test]
    fn the_clock_above_the_radar_reads_like_continuum() {
        assert_eq!(clock_text(15, 7), "3:07pm");
        assert_eq!(clock_text(9, 30), "9:30am");
        assert_eq!(clock_text(12, 0), "12:00pm", "noon is 12pm, not 0pm");
        assert_eq!(clock_text(23, 59), "11:59pm");
        // nullspace prints "0:07am" here; see `clock_text`.
        assert_eq!(clock_text(0, 7), "12:07am", "midnight is 12am, not 0am");
    }

    #[test]
    fn the_radar_line_is_the_clock_then_the_map_square() {
        // Two spaces between them, as nullspace's format string has.
        let line = radar_text(0.0, 0.0);
        let (clock, square) = line.split_once("  ").expect("clock then square");
        assert!(clock.ends_with("am") || clock.ends_with("pm"), "{clock}");
        assert!(clock.contains(':'), "{clock}");
        assert_eq!(square, "A1");
    }

    /// Every number here comes from watching the real Continuum at a client area of
    /// 1888x1016 against the local subgame zone, flying a Warbird with `Show Clock`
    /// on: measured on 2026-11-11, with screenshots. If one of these ever has to
    /// change, it should be
    /// because a new observation says so, not because the formula behind it moved.
    #[test]
    fn the_lvz_anchors_match_continuum_at_1888x1016() {
        let art = crate::game::art::Art::default();
        let c = Canvas::new(&art, TextureId::for_test(0), (1888, 1016), 1.0, (0.0, 0.0));
        assert_eq!((c.view_w, c.view_h), (1888.0, 1016.0));
        // The radar's own geometry, which reference 8 landing exactly confirms.
        assert_eq!(radar_dim(&c), 312.0);
        let (rx, ry) = (1570.0, 698.0);

        // "4:53pm  A1" was the line in the capture: ten characters.
        let refs = screen_refs(&c, (109.0, 29.0), 992.0, false, "4:53pm  A1");

        assert_eq!(refs[0], (0.0, 0.0), "0 N normal");
        assert_eq!(refs[1], (944.0, 508.0), "1 C centre");
        assert_eq!(refs[2], (1888.0, 1016.0), "2 B bottom-right");
        assert_eq!(refs[3], (109.0, 29.0), "3 S stat box, open");
        assert_eq!(refs[4], (26.0, 460.0), "4 G specials top-right");
        assert_eq!(refs[5], (26.0, 635.0), "5 F specials bottom-right");
        assert_eq!(refs[6], (944.0, 28.0), "6 E below the energy bar");
        assert_eq!(refs[7], (0.0, 992.0), "7 T chat top-left");
        assert_eq!(refs[8], (rx, ry), "8 R radar top-left");
        assert_eq!(refs[9], (1802.0, 682.0), "9 O radar text top-left");
        assert_eq!(refs[10], (1862.0, 460.0), "10 W weapons top-left");
        assert_eq!(refs[11], (1862.0, 610.0), "11 V weapons bottom-left");

        // Turning the clock off in Continuum dropped six characters and moved
        // reference 9 right by exactly 48px; the two spaces before the square stay.
        let no_clock = screen_refs(&c, (109.0, 29.0), 992.0, false, "  A1");
        assert_eq!(no_clock[9], (1850.0, 682.0), "9 O with the clock off");
        assert_eq!(no_clock[9].0 - refs[9].0, 48.0);

        // Measured: with the player list closed, reference 3 is the screen origin.
        let hidden = screen_refs(&c, (0.0, 0.0), 992.0, false, "4:53pm  A1");
        assert_eq!(hidden[3], (0.0, 0.0), "3 S stat box, hidden");
    }

    /// "260 fps scale 1x Mailbox tick 842498": a player cannot tell what a
    /// mailbox tick is. The first press is for a player; the detail is the second.
    #[test]
    fn the_frame_rate_line_is_plain_until_pressed_again() {
        use super::{FpsView, fps_line};

        // A player's first press shows nothing they would have to ask about.
        let plain = fps_line(FpsView::Plain, 259.6, Some(42), 1.0, "Mailbox", 842_498).expect("on");
        assert_eq!(plain, "260 fps  ping 42 ms");
        // The detail is one press further, and still all there.
        let detail =
            fps_line(FpsView::Detail, 259.6, Some(42), 1.0, "Mailbox", 842_498).expect("on");
        for part in [
            "260 fps",
            "ping 42 ms",
            "scale 1x",
            "Mailbox",
            "tick 842498",
        ] {
            assert!(detail.contains(part), "{part} missing from {detail}");
        }
        // Offline, or before a round trip is measured, there is no ping to show.
        assert_eq!(
            fps_line(FpsView::Plain, 60.0, None, 2.0, "Fifo", 1).as_deref(),
            Some("60 fps")
        );
        // A zone on the same machine answers inside the 10 ms it is measured in.
        assert_eq!(
            fps_line(FpsView::Plain, 60.0, Some(0), 2.0, "Fifo", 1).as_deref(),
            Some("60 fps  ping <10 ms")
        );
        assert_eq!(fps_line(FpsView::Off, 60.0, None, 2.0, "Fifo", 1), None);
        // Three presses go round to off.
        assert_eq!(FpsView::Off.next().next().next(), FpsView::Off);
    }

    /// F12 was reported twice as doing nothing. It worked; the line was drawn at
    /// the second row of the player list and the list was drawn on top of it.
    #[test]
    fn the_frame_rate_line_clears_the_player_list() {
        use super::fps_line_y;

        // The row pitch the collision came from: statbox's BORDER + HEADER_HEIGHT
        // + 1 + ROW. If any of those move, this is the number to re-measure.
        let second_row = 3.0 + 14.0 + 1.0 + 12.0;
        assert_eq!(
            second_row, 30.0,
            "the old fixed y, which is the row it was hiding under"
        );
        // A list four rows tall ends at 18 + 4*12 = 66.
        let bottom = 66.0;
        assert!(
            fps_line_y(bottom) >= bottom,
            "the line must start below the list, not inside it"
        );
        // Hidden list: back to where it has always been.
        assert_eq!(fps_line_y(0.0), 30.0);
    }

    #[test]
    fn weapon_icons() {
        let mut s = Ship::new(0, 0, 0, &oss_sim::STOCK_SHIP);
        assert_eq!(gun_icon(&s), None);
        s.guns = 2;
        assert_eq!(gun_icon(&s), Some(1));
        s.caps |= cap::MULTIFIRE | cap::BOUNCING_BULLETS;
        s.multifire = true;
        assert_eq!(gun_icon(&s), Some(13));
        s.bombs = 3;
        s.shrapnel = 4;
        s.caps |= cap::PROXIMITY;
        assert_eq!(bomb_icon(&s), Some(29));
    }
}
