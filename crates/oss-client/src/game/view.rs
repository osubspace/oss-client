//! Drawing the world: tiles, map objects, greens, bricks, projectiles, ships, effects.

use oss_session::sim::DrawnShip;
use oss_sim::{Green, Pos, ProjectileKind, Ship, fixed::ROTATION_UNITS, tile, toggle};

use oss_proto::objects::layer;

use super::art::{Art, anim_frame, once_frame};
use super::flags::Flag;
use super::sandbox::{EffectKind, Sandbox};
use crate::gfx::{Region, Renderer, TextureId};

/// Font colours (rows of `tallfont`).
#[allow(dead_code)]
pub mod color {
    pub const WHITE: u32 = 0;
    pub const GREEN: u32 = 1;
    pub const BLUE: u32 = 2;
    pub const DARK_RED: u32 = 3;
    pub const YELLOW: u32 = 4;
    pub const FUCHSIA: u32 = 5;
    pub const RED: u32 = 6;
    pub const PINK: u32 = 7;
}

/// Rows of `colors.bm2`, Continuum's UI palette. The names are nullspace's
/// `ColorType`.
pub mod ui_color {
    /// Innermost and lightest ply of a panel border.
    pub const BORDER1: u32 = 1;
    pub const BORDER2: u32 = 2;
    /// Outermost and darkest ply.
    pub const BORDER3: u32 = 3;
    /// Panel fill: Continuum's near-black green.
    pub const BACKGROUND: u32 = 16;
    /// The next tone of that green up, which the file keeps right beside the fill.
    /// nullspace has no name for it; it is used here for the row a list has picked
    /// out, where a colour of our own would be the only thing on screen that is not
    /// Continuum's.
    pub const HIGHLIGHT: u32 = 17;
}

/// What a panel is drawn in when `colors.bm2` is missing from the asset folder, so
/// a box still reads as a box. These are what Continuum's own file holds.
const FALLBACK: [[f32; 4]; 5] = [
    [0.518, 0.518, 0.518, 1.0],
    [0.420, 0.388, 0.388, 1.0],
    [0.322, 0.322, 0.322, 1.0],
    [0.039, 0.098, 0.039, 1.0],
    [0.094, 0.224, 0.063, 1.0],
];

/// Maps game pixels to physical pixels for one frame.
///
/// **Everything is rounded once, to the screen pixel, and the camera with it.**
/// A world position becomes `round(x * scale)` screen pixels, less the camera's
/// own `round(cam * scale)`; a sprite's size becomes `round(w * scale)`; and a
/// sprite drawn by its centre is moved back by half its size *after* that
/// rounding, as a whole number of screen pixels. So:
///
/// - your own ship, which the camera follows, sits on the same screen pixel
///   whatever the scale, including the middle ones such as 1.25, where its half
///   size is 22.5 screen pixels and rounding that with the position would move
///   it a pixel back and forth;
/// - a ship or a shot moves one screen pixel at a time, as the map does, rather
///   than a whole game pixel (two screen pixels at scale 2) at a time;
/// - something still on the map stays still against the map while you fly.
///
/// At scale 1 this is what both original clients do: whole pixels, the ship and
/// the camera each rounded (nullspace `Game.cpp`, `PlayerManager.cpp`).
///
/// Ships are the exception while they move against the map, and with each ship
/// its name and a ball it carries: see [`Canvas::held`].
pub struct Canvas {
    pub atlas: TextureId,
    pub white: Region,
    pub font: Region,
    /// `colors.bm2`; empty when the asset folder has no such file.
    pub colors: Region,
    pub scale: f32,
    /// Camera centre in game pixels.
    pub cam: (f32, f32),
    /// How far the camera moves in this tick, in game pixels, when it follows a
    /// ship: what [`Canvas::held`] weighs a ship's own movement against. `None`,
    /// the default, draws every ship on the map, as the free spectator camera
    /// does: the keys move that between ticks, so a tick says nothing of it.
    pub cam_step: Option<(f32, f32)>,
    cam_phys: (f32, f32),
    half: (f32, f32),
    /// Screen size in screen pixels.
    screen: (f32, f32),
    /// View size in game pixels.
    pub view_w: f32,
    pub view_h: f32,
    /// Text colours from an accessibility palette (tinting the font's white row);
    /// `None` uses the font's own coloured rows.
    pub tints: Option<[[f32; 4]; 8]>,
}

impl Canvas {
    pub fn new(
        art: &Art,
        atlas: TextureId,
        screen: (u32, u32),
        scale: f32,
        cam: (f32, f32),
    ) -> Self {
        let scale = if scale.is_finite() {
            scale.max(1.0)
        } else {
            1.0
        };
        Self {
            atlas,
            white: art.white,
            font: art.tallfont,
            colors: art.colors,
            scale,
            cam,
            cam_step: None,
            cam_phys: ((cam.0 * scale).round(), (cam.1 * scale).round()),
            half: (
                (screen.0 as f32 / 2.0).floor(),
                (screen.1 as f32 / 2.0).floor(),
            ),
            screen: (screen.0 as f32, screen.1 as f32),
            view_w: screen.0 as f32 / scale,
            view_h: screen.1 as f32 / scale,
            tints: None,
        }
    }

    /// Where to draw a ship at world position (x, y) that moves `step` game
    /// pixels in this tick, so that it moves more evenly on the screen.
    ///
    /// Rounded apart, a ship and the camera each lose up to half a pixel, at
    /// different moments, so another ship that is flying lands up to a pixel off
    /// its line on the screen in either direction: its steps from frame to frame
    /// went 5, 6, 4, 5 where the map's went 5, 5, 5, 5. Measured with two of our
    /// clients chasing each other at an even 60 frames a second, a step more
    /// than two pixels out of line came on 14% of frames; the map's on under 1%.
    /// Another ship is what the eye follows, so it looked less smooth than your
    /// own, which never leaves the centre.
    ///
    /// Rounded once against the camera instead, a ship flying beside you keeps
    /// its pixel on the screen, but a still one then moves a pixel back and forth
    /// against the map as you fly past. So each ship is held to whichever it moves
    /// less against: the camera's rounding is taken into its place in the
    /// proportion `still / (still + moving)`, where `moving` is how fast it moves
    /// against the camera and `still` against the map. A ship still on the map is
    /// drawn exactly as everything else on the map is; one flying with you,
    /// exactly as your own ship is; in that chase, between the two (a step more
    /// than two pixels out of line on 3% of frames, and the ship against the map
    /// on 5%). Below [`HELD_FADE`] in all, the weight fades towards the map with
    /// the speed, rather than jumping there when the last of the speed is gone.
    ///
    /// The place moves by at most half a screen pixel, and only changes the
    /// pixel it is rounded to. Drawing only: the world, hit tests and shots are
    /// not touched, and exhaust and shots are drawn on the map as before.
    /// nullspace rounds the ship and the camera apart (`PlayerManager.cpp`,
    /// `Game.cpp`, MIT); this goes beyond it.
    pub fn held(&self, x: f32, y: f32, step: (f32, f32)) -> (f32, f32) {
        let Some(cam) = self.cam_step else {
            return (x, y);
        };
        let moving = (step.0 - cam.0).hypot(step.1 - cam.1);
        let still = step.0.hypot(step.1);
        let total = moving + still;
        if !total.is_finite() {
            return (x, y);
        }
        let k = still / total.max(HELD_FADE) / self.scale;
        (
            x + k * (self.cam_phys.0 - self.cam.0 * self.scale),
            y + k * (self.cam_phys.1 - self.cam.1 * self.scale),
        )
    }

    /// [`Canvas::held`] for `ship` as `s` draws it, `alpha` of the way through
    /// the tick.
    fn held_ship(&self, s: &Sandbox, ship: &Ship, alpha: f32) -> (f32, f32) {
        self.held_motion(ship.prev_pos, ship.pos, s.drawn_of(ship), alpha)
    }

    /// [`Canvas::held`] for a ship drawn as [`drawn_at`] has it: its place
    /// `alpha` of the way through the tick, and how far that moves in the tick.
    fn held_motion(&self, prev: Pos, pos: Pos, d: Option<&DrawnShip>, alpha: f32) -> (f32, f32) {
        let (x, y) = drawn_at(prev, pos, d, alpha);
        let (a, b) = (drawn_at(prev, pos, d, 0.0), drawn_at(prev, pos, d, 1.0));
        self.held(x, y, (b.0 - a.0, b.1 - a.1))
    }

    /// Whether this canvas draws at a middle scale, such as 1.5, where a sprite
    /// may blend the pixels its texel edges cross (see `Renderer::quad`).
    fn middle(&self) -> bool {
        self.scale.fract() != 0.0
    }

    fn to_screen(&self, x: f32, y: f32) -> (f32, f32) {
        (
            screen_edge(x, 0.0, self.scale, self.cam_phys.0, self.half.0),
            screen_edge(y, 0.0, self.scale, self.cam_phys.1, self.half.1),
        )
    }

    /// A sprite's size in screen pixels: whole, and the same wherever it is, so
    /// nothing changes shape as it moves.
    fn size_px(&self, region: Region) -> (f32, f32) {
        (
            round(region.w as f32 * self.scale),
            round(region.h as f32 * self.scale),
        )
    }

    /// UI position (game pixels from the top-left of the screen) of world pixel (x, y).
    pub fn world_to_ui(&self, x: f32, y: f32) -> (f32, f32) {
        let (px, py) = self.to_screen(x, y);
        (px / self.scale, py / self.scale)
    }

    /// UI position of the point `dx`, `dy` game pixels from world position
    /// (x, y). The offset is rounded to whole screen pixels on its own and
    /// added after the position is rounded, so the point keeps one distance
    /// from a sprite centred at (x, y): at 1.25, 14 game pixels is 17.5 screen
    /// pixels, and rounding it with the position would move it a pixel back
    /// and forth against the sprite.
    pub fn world_to_ui_offset(&self, x: f32, y: f32, dx: f32, dy: f32) -> (f32, f32) {
        let (px, py) = self.to_screen(x, y);
        (
            (px + round(dx * self.scale)) / self.scale,
            (py + round(dy * self.scale)) / self.scale,
        )
    }

    /// Whether a sprite no larger than `w` by `h` game pixels, drawn centred on
    /// world position (x, y), is certainly off screen: tested before the work of
    /// picking its frame and placing it. Generous by two screen pixels on every
    /// side, more than the rounding in [`Canvas::world_centered`] can move an edge,
    /// so it never says so of a sprite that would show a pixel; what it lets
    /// through and is off screen after all, the renderer drops. NaN is never off
    /// screen, and is drawn as it was.
    pub fn off_screen_centered(&self, x: f32, y: f32, w: f32, h: f32) -> bool {
        let px = x * self.scale - self.cam_phys.0 + self.half.0;
        let py = y * self.scale - self.cam_phys.1 + self.half.1;
        let (hw, hh) = (w * self.scale / 2.0 + 2.0, h * self.scale / 2.0 + 2.0);
        px + hw < 0.0 || py + hh < 0.0 || px - hw > self.screen.0 || py - hh > self.screen.1
    }

    /// Whether `chars` letters of [`Canvas::text`] from UI position (x, y) are
    /// certainly all off screen. Generous by two game pixels on every side; NaN
    /// never is.
    pub fn text_off_screen(&self, x: f32, y: f32, chars: usize) -> bool {
        let w = chars as f32 * 8.0;
        x + w < -2.0 || y + 12.0 < -2.0 || x > self.view_w + 2.0 || y > self.view_h + 2.0
    }

    /// Draws `region` with its top-left at world pixel (x, y).
    pub fn world(&self, r: &mut Renderer, region: Region, x: f32, y: f32) {
        self.world_tint(r, region, x, y, [1.0; 4]);
    }

    pub fn world_tint(&self, r: &mut Renderer, region: Region, x: f32, y: f32, color: [f32; 4]) {
        if region.w == 0 {
            return;
        }
        let (px, py) = self.to_screen(x, y);
        let (w, h) = self.size_px(region);
        r.quad(self.atlas, region, px, py, w, h, color, self.middle());
    }

    /// Draws `region` with its top-left at screen pixel (`px`, `py`), `w` by `h`
    /// screen pixels: [`Canvas::world`] with the place and the size already
    /// worked out, for the tile pass, which works them out once a row, a column
    /// or a tile rather than once a tile drawn.
    fn world_at(&self, r: &mut Renderer, region: Region, px: f32, py: f32, (w, h): (f32, f32)) {
        if region.w == 0 {
            return;
        }
        r.quad(self.atlas, region, px, py, w, h, [1.0; 4], self.middle());
    }

    /// Draws `region` of `texture` with its top-left at world pixel (x, y).
    pub fn world_tex(&self, r: &mut Renderer, texture: TextureId, region: Region, x: f32, y: f32) {
        if region.w == 0 {
            return;
        }
        let (px, py) = self.to_screen(x, y);
        let (w, h) = self.size_px(region);
        r.quad(texture, region, px, py, w, h, [1.0; 4], self.middle());
    }

    /// Draws `region` centred on world position (x, y).
    pub fn world_centered(&self, r: &mut Renderer, region: Region, x: f32, y: f32) {
        self.world_centered_tint(r, region, x, y, [1.0; 4]);
    }

    /// Draws `region` centred on world position (x, y), tinted. The centre is
    /// rounded to the screen pixel and the half size taken off after, in whole
    /// screen pixels: see [`Canvas`].
    pub fn world_centered_tint(
        &self,
        r: &mut Renderer,
        region: Region,
        x: f32,
        y: f32,
        color: [f32; 4],
    ) {
        if region.w == 0 {
            return;
        }
        let (w, h) = self.size_px(region);
        let px = screen_edge(x, w, self.scale, self.cam_phys.0, self.half.0);
        let py = screen_edge(y, h, self.scale, self.cam_phys.1, self.half.1);
        r.quad(self.atlas, region, px, py, w, h, color, self.middle());
    }

    /// Draws `region` at UI position (game pixels from the top-left), optionally
    /// stretched to `size` game pixels and tinted.
    pub fn ui(
        &self,
        r: &mut Renderer,
        region: Region,
        x: f32,
        y: f32,
        size: Option<(f32, f32)>,
        color: [f32; 4],
    ) {
        self.ui_tex(r, self.atlas, region, x, y, size, color);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ui_tex(
        &self,
        r: &mut Renderer,
        texture: TextureId,
        region: Region,
        x: f32,
        y: f32,
        size: Option<(f32, f32)>,
        color: [f32; 4],
    ) {
        if region.w == 0 {
            return;
        }
        let s = self.scale;
        let (w, h) = size.unwrap_or((region.w as f32, region.h as f32));
        // Both edges rounded and the size taken between them, so that pieces
        // laid edge to edge -- a panel's three one-pixel plies, a row of glyphs
        // -- still meet at a middle scale, where rounding a position and a size
        // apart leaves a gap or an overlap of a pixel.
        let (x0, w) = ui_span(x, w, s);
        let (y0, h) = ui_span(y, h, s);
        r.quad(texture, region, x0, y0, w, h, color, self.middle());
    }

    pub fn rect(&self, r: &mut Renderer, x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) {
        self.ui(r, self.white, x, y, Some((w, h)), color);
    }

    /// Fills a rectangle with one row of `colors.bm2`.
    pub fn color_rect(&self, r: &mut Renderer, row: u32, x: f32, y: f32, w: f32, h: f32) {
        if self.colors.w == 0 {
            let fallback = match row {
                ui_color::BORDER1 => FALLBACK[0],
                ui_color::BORDER2 => FALLBACK[1],
                ui_color::BORDER3 => FALLBACK[2],
                ui_color::HIGHLIGHT => FALLBACK[4],
                _ => FALLBACK[3],
            };
            self.rect(r, x, y, w, h, fallback);
            return;
        }
        // One texel of a row, stretched: the row is a flat colour, so this is the
        // colour. (nullspace `Colors::GetRenderable` takes the same single texel.)
        let texel = self.colors.frame(1, 1, row * self.colors.w);
        self.ui(r, texel, x, y, Some((w, h)), [1.0; 4]);
    }

    /// A panel in Continuum's own colours: its near-black green fill inside the
    /// three-ply border every box in the game wears. `x`, `y`, `w` and `h` are the
    /// inside of the panel; the border is drawn in the three pixels around it, so
    /// leave room. Ported from nullspace's `Graphics::DrawBorder`, which is where
    /// the ply order and the one-pixel steps come from.
    pub fn panel(&self, r: &mut Renderer, x: f32, y: f32, w: f32, h: f32) {
        self.color_rect(r, ui_color::BACKGROUND, x, y, w, h);
        // The first two plies are whole rectangles, one pixel apart. The third is
        // the same again but stops short of the corners, which is what rounds them.
        for (d, row) in [(1.0, ui_color::BORDER1), (2.0, ui_color::BORDER2)] {
            self.color_rect(r, row, x - d, y - d, 1.0, h + d * 2.0);
            self.color_rect(r, row, x + w + d - 1.0, y - d, 1.0, h + d * 2.0);
            self.color_rect(r, row, x - d, y - d, w + d * 2.0, 1.0);
            self.color_rect(r, row, x - d, y + h + d - 1.0, w + d * 2.0, 1.0);
        }
        let b3 = ui_color::BORDER3;
        self.color_rect(r, b3, x - 3.0, y - 1.0, 1.0, h + 2.0);
        self.color_rect(r, b3, x + w + 2.0, y - 1.0, 1.0, h + 2.0);
        self.color_rect(r, b3, x - 1.0, y - 3.0, w + 2.0, 1.0);
        self.color_rect(r, b3, x - 1.0, y + h + 2.0, w + 2.0, 1.0);
    }

    /// A one-pixel rule across a panel, as Continuum draws under a title.
    pub fn separator(&self, r: &mut Renderer, x: f32, y: f32, w: f32) {
        self.color_rect(r, ui_color::BORDER1, x, y, w, 1.0);
    }

    /// Text centred on `cx`.
    pub fn text_center(&self, r: &mut Renderer, cx: f32, y: f32, color: u32, s: &str) {
        let w = s.chars().count() as f32 * 8.0;
        self.text(r, (cx - w / 2.0).floor(), y, color, s);
    }

    /// Draws text with Continuum's 8×12 font in one of the [`color`] rows.
    pub fn text(&self, r: &mut Renderer, x: f32, y: f32, color: u32, s: &str) {
        if self.font.w == 0 {
            return;
        }
        for (i, ch) in s.chars().enumerate() {
            let c = ch as u32;
            if !(32..128).contains(&c) {
                continue;
            }
            let (row, tint) = match self.tints {
                Some(t) => (0, t[(color % 8) as usize]),
                None => (color % 8, [1.0; 4]),
            };
            let glyph = self.font.frame(8, 12, row * 96 + (c - 32));
            self.ui(r, glyph, x + i as f32 * 8.0, y, None, tint);
        }
    }

    /// Text right-aligned so it ends at `right`.
    pub fn text_right(&self, r: &mut Renderer, right: f32, y: f32, color: u32, s: &str) {
        self.text(r, right - s.chars().count() as f32 * 8.0, y, color, s);
    }
}

/// The screen pixel at which something `size_px` screen pixels across starts,
/// when its centre is at world coordinate `at` (for `size_px` 0, where world
/// coordinate `at` lands). One axis; `cam_phys` is the camera already rounded
/// to the screen pixel and `half` the screen's centre.
///
/// The position is rounded once, the half size is taken off after as a whole
/// number of pixels, and the camera is rounded the same way as the position:
/// so the ship the camera follows is at the same screen pixel in every frame.
fn screen_edge(at: f32, size_px: f32, scale: f32, cam_phys: f32, half: f32) -> f32 {
    round(at * scale) - cam_phys + half - floor(size_px / 2.0)
}

/// Where an interface piece from `at` to `at + len` game pixels lands at
/// `scale`: its first screen pixel and how many it covers. One axis.
fn ui_span(at: f32, len: f32, scale: f32) -> (f32, f32) {
    let start = round(at * scale);
    (start, round((at + len) * scale) - start)
}

/// Below this size every `f32` is whole or has a fraction an integer
/// conversion can take off exactly.
const EXACT_BELOW: f32 = 8_388_608.0; // 2^23

/// `x.round()`, bit for bit, without the call into the C library that a
/// build for any x86-64 processor makes for it: such a processor has no
/// rounding instruction, and every quad drawn passes through two to four of
/// these. Below 2^23 the whole part comes from the integer conversion and the
/// fraction it leaves is exact, so the half-way test is the true one; taking
/// the sign of `x` last gives the same signed zero. Anything larger, and
/// NaN, goes to `round` itself.
#[inline]
pub(super) fn round(x: f32) -> f32 {
    if x.abs() < EXACT_BELOW {
        let whole = (x as i32) as f32;
        let fraction = x - whole;
        let r = if fraction >= 0.5 {
            whole + 1.0
        } else if fraction <= -0.5 {
            whole - 1.0
        } else {
            whole
        };
        r.copysign(x)
    } else {
        x.round()
    }
}

/// `x.floor()`, bit for bit, the same way as [`round`].
#[inline]
pub(super) fn floor(x: f32) -> f32 {
    if x.abs() < EXACT_BELOW {
        let whole = (x as i32) as f32;
        let r = if whole > x { whole - 1.0 } else { whole };
        r.copysign(x)
    } else {
        x.floor()
    }
}

/// Tiles drawn in the main tile pass (animated objects and fly-under tiles are drawn
/// separately; ids above 190 have no tileset image).
fn base_layer_tile(id: u8) -> bool {
    matches!(id, 1..=169 | tile::SAFE | tile::FIRST_FLY_OVER..=tile::LAST_FLY_OVER)
}

/// Game pixels a tick, five game pixels a second (a third of a tile): below
/// this much movement in all, against the camera and the map together,
/// [`Canvas::held`] fades a ship's weight towards the map with its speed.
pub const HELD_FADE: f32 = 0.05;

/// Where a ship moving from `prev` to `pos` in this tick is drawn, `alpha` of
/// the way through it: with `d`, another player's sprung place ([`DrawnShip`]),
/// or else the world's.
pub fn drawn_at(prev: Pos, pos: Pos, d: Option<&DrawnShip>, alpha: f32) -> (f32, f32) {
    let (x, y) = lerp_pos(prev, pos, alpha);
    match d {
        Some(d) => {
            let (dx, dy) = d.offset_at(alpha);
            (x + dx, y + dy)
        }
        None => (x, y),
    }
}

/// Between the last two ticks' positions, `t` of the way (0 to 1). Past 1 there is
/// no position to draw yet, only a guess: a frame that leaves ticks still to run
/// (a catch-up stopped by its time budget) draws at the last one.
pub fn lerp_pos(a: Pos, b: Pos, t: f32) -> (f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let (ax, ay) = a.to_f32();
    let (bx, by) = b.to_f32();
    // Large jumps (respawn, warp) snap instead of sliding across the map.
    if (bx - ax).abs() > 200.0 || (by - ay).abs() > 200.0 {
        return (bx, by);
    }
    (ax + (bx - ax) * t, ay + (by - ay) * t)
}

pub fn lerp_direction(prev: u32, cur: u32, t: f32) -> u8 {
    let t = t.clamp(0.0, 1.0);
    let n = ROTATION_UNITS as i64;
    let mut d = cur as i64 - prev as i64;
    if d > n / 2 {
        d -= n;
    } else if d < -n / 2 {
        d += n;
    }
    let r = (prev as i64 + (d as f32 * t) as i64).rem_euclid(n);
    (r / 1000) as u8
}

/// The tiles a frame draws: the view's tile rectangle with one tile spare on
/// each side, in tile coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileView {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

/// How far left of and above [`TileView`] a flag still counts as in view (tiles).
pub const FLAG_MARGIN: i32 = 1;

impl TileView {
    /// The tiles `c`'s view covers.
    pub fn of(c: &Canvas) -> Self {
        Self {
            x0: ((c.cam.0 - c.view_w / 2.0) / 16.0).floor() as i32 - 1,
            y0: ((c.cam.1 - c.view_h / 2.0) / 16.0).floor() as i32 - 1,
            x1: ((c.cam.0 + c.view_w / 2.0) / 16.0).ceil() as i32 + 1,
            y1: ((c.cam.1 + c.view_h / 2.0) / 16.0).ceil() as i32 + 1,
        }
    }

    /// Whether tile (x, y) is drawn, with `margin` more tiles to the left and above
    /// for things that reach into the view from there.
    pub fn contains(&self, x: i32, y: i32, margin: i32) -> bool {
        x >= self.x0 - margin && x <= self.x1 && y >= self.y0 - margin && y <= self.y1
    }
}

/// The flags [`draw_world`] draws this frame in `view` (and the blink log
/// watches): lying on the map, not hidden or blanked, in view with
/// [`FLAG_MARGIN`], and only when there is a flag sheet to draw them from.
pub fn drawn_flags(s: &Sandbox, view: TileView) -> impl Iterator<Item = &Flag> {
    let hidden = s.flags_hidden() || s.art.flag.frame_count(16, 16) / 2 == 0;
    let clock = s.clock;
    s.flags
        .flags
        .iter()
        .filter(move |f| !hidden && f.visible(clock) && view.contains(f.x, f.y, FLAG_MARGIN))
}

/// The prizes (greens) [`draw_world`] draws this frame in `view`.
pub fn drawn_greens(s: &Sandbox, view: TileView) -> impl Iterator<Item = &Green> {
    s.world
        .greens()
        .iter()
        .filter(move |g| view.contains(g.x as i32, g.y as i32, 0))
}

/// Draws everything in world space.
pub fn draw_world(s: &Sandbox, c: &Canvas, ui: &Canvas, r: &mut Renderer, alpha: f32) {
    let a = &s.art;
    let t = s.clock;
    let world = &s.world;
    let me = s.me();

    // LVZ below everything (the starfield is drawn separately, underneath).
    for layer in [layer::BELOW_ALL, layer::AFTER_BACKGROUND] {
        s.lvz.draw(layer, c, ui, r, t, &s.screen_refs);
    }

    // --- Tiles -------------------------------------------------------------------------
    let view = TileView::of(c);
    let (tx0, ty0, tx1, ty1) = (view.x0, view.y0, view.x1, view.y1);
    let tile_at = |x: i32, y: i32| -> u8 {
        if (-1..=1024).contains(&x) && (-1..=1024).contains(&y) {
            world.map.get(x, y)
        } else {
            0
        }
    };
    let door_frame = ((t / 0.4).fract() * 4.0) as u8 % 4;
    // One pass over the tiles in view. Every tile in a column has the same
    // screen x, every tile in a row the same screen y, and a tile id the same
    // region and size wherever it is, so each is worked out once rather than
    // once a tile; the fly-under tiles met on the way are kept, in the order
    // met, and drawn over the ships further down.
    let (x0, x1) = (tx0.max(-1), tx1.min(1024));
    let mut columns = [0.0f32; 1026];
    for tx in x0..=x1 {
        columns[(tx - x0) as usize] = c.to_screen((tx * 16) as f32, 0.0).0;
    }
    let mut sized: [Option<(Region, (f32, f32))>; 256] = [None; 256];
    let mut sized_tile = |id: u8| {
        *sized[usize::from(id)].get_or_insert_with(|| {
            let region = a.tile(id);
            (region, c.size_px(region))
        })
    };
    let mut fly_under = s.fly_under.take();
    fly_under.clear();
    for ty in ty0.max(-1)..=ty1.min(1024) {
        let py = c.to_screen(0.0, (ty * 16) as f32).1;
        for tx in x0..=x1 {
            let id = tile_at(tx, ty);
            let px = columns[(tx - x0) as usize];
            if base_layer_tile(id) {
                let shown = if (tile::FIRST_DOOR..=tile::LAST_DOOR).contains(&id) {
                    // Closed doors cycle through their group of four tiles.
                    tile::FIRST_DOOR + (id - tile::FIRST_DOOR) / 4 * 4 + door_frame
                } else {
                    id
                };
                let (region, size) = sized_tile(shown);
                c.world_at(r, region, px, py, size);
            } else if (tile::FIRST_FLY_UNDER..=tile::LAST_FLY_UNDER).contains(&id) {
                fly_under.push((px, py, id));
            }
        }
    }
    let visible = |x: i32, y: i32, margin: i32| view.contains(x, y, margin);

    // --- Bricks ------------------------------------------------------------------------
    let half = a.wall.frame_count(16, 16) / 2;
    for (&(x, y), b) in world.bricks() {
        if visible(x, y, 0) {
            let first = if b.freq == me.freq { half } else { 0 };
            c.world(
                r,
                anim_frame(a.wall, 16, 16, first, half, 1.0, t),
                (x * 16) as f32,
                (y * 16) as f32,
            );
        }
    }

    // --- Animated map objects ----------------------------------------------------------
    for obj in &s.objects {
        let (ox, oy) = (obj.x as i32, obj.y as i32);
        if !visible(ox, oy, 6) {
            continue;
        }
        let region = match obj.id {
            tile::ASTEROID_SMALL_1 => {
                anim_frame(a.over1, 16, 16, 0, a.over1.frame_count(16, 16), 1.5, t)
            }
            tile::ASTEROID_LARGE => {
                anim_frame(a.over2, 32, 32, 0, a.over2.frame_count(32, 32), 1.5, t)
            }
            tile::ASTEROID_SMALL_2 => {
                anim_frame(a.over3, 16, 16, 0, a.over3.frame_count(16, 16), 1.5, t)
            }
            tile::SPACE_STATION => {
                anim_frame(a.over4, 96, 96, 0, a.over4.frame_count(96, 96), 1.0, t)
            }
            tile::WORMHOLE => anim_frame(a.over5, 80, 80, 0, a.over5.frame_count(80, 80), 2.5, t),
            tile::GOAL => {
                let n = a.goal.frame_count(16, 16) / 2;
                anim_frame(a.goal, 16, 16, n, n, 0.5, t)
            }
            _ => continue,
        };
        c.world(r, region, (ox * 16) as f32, (oy * 16) as f32);
    }

    // --- Flags (yours in the sheet's second half) -------------------------------------
    let flag_frames = a.flag.frame_count(16, 16) / 2;
    for f in drawn_flags(s, view) {
        let first = if f.owner == me.freq { flag_frames } else { 0 };
        let region = anim_frame(a.flag, 16, 16, first, flag_frames, 1.0, t);
        c.world(r, region, (f.x * 16) as f32, (f.y * 16) as f32);
    }

    s.lvz.draw(layer::AFTER_TILES, c, ui, r, t, &s.screen_refs);

    // --- Greens ------------------------------------------------------------------------
    let prize_frames = a.prizes.frame_count(16, 16);
    for g in drawn_greens(s, view) {
        c.world(
            r,
            anim_frame(a.prizes, 16, 16, 0, prize_frames, 1.0, t),
            g.x as f32 * 16.0,
            g.y as f32 * 16.0,
        );
    }

    // --- Portal (yours) ----------------------------------------------------------------
    if let Some((p, _)) = me.portal {
        let (x, y) = p.to_f32();
        c.world_centered(
            r,
            anim_frame(a.warppnt, 16, 16, 0, a.warppnt.frame_count(16, 16), 1.0, t),
            x,
            y,
        );
    }

    // --- Projectiles -------------------------------------------------------------------
    for pr in &world.projectiles {
        let (x, y) = lerp_pos(pr.prev_pos, pr.pos, alpha);
        // The frame size of each kind below; a decoy is its owner's ship, of
        // whatever size that is, and is left to the renderer.
        let size = match pr.kind {
            ProjectileKind::Bullet | ProjectileKind::Burst => 5.0,
            ProjectileKind::Shrapnel => 8.0,
            ProjectileKind::Bomb | ProjectileKind::Mine | ProjectileKind::Thor => 16.0,
            ProjectileKind::Decoy => f32::INFINITY,
        };
        if c.off_screen_centered(x, y, size, size) {
            continue;
        }
        let lvl = pr.level.min(3) as u32;
        let region = match pr.kind {
            ProjectileKind::Bullet => anim_frame(
                a.bullets,
                5,
                5,
                lvl * 4 + if pr.bouncing { 20 } else { 0 },
                4,
                0.15,
                t,
            ),
            ProjectileKind::Burst => {
                let n = a.bullets.frame_count(5, 5);
                let first = if pr.armed { n.saturating_sub(4) } else { 16 };
                anim_frame(a.bullets, 5, 5, first, 4, 0.15, t)
            }
            ProjectileKind::Shrapnel => {
                let first = lvl.min(2) * 10 + if pr.bouncing { 30 } else { 0 };
                anim_frame(a.shrapnel, 8, 8, first, 10, 0.6, t)
            }
            ProjectileKind::Bomb => {
                let first = if pr.emp {
                    40
                } else if pr.bounces_left > 0 {
                    80
                } else {
                    0
                } + lvl * 10;
                anim_frame(a.bombs, 16, 16, first, 10, 1.0, t)
            }
            ProjectileKind::Mine => anim_frame(
                a.mines,
                16,
                16,
                lvl * 10 + if pr.emp { 40 } else { 0 },
                10,
                1.0,
                t,
            ),
            ProjectileKind::Thor => anim_frame(a.bombs, 16, 16, 120, 10, 1.0, t),
            ProjectileKind::Decoy => {
                let Some(owner) = world.ships.iter().find(|s| s.id == pr.owner) else {
                    continue;
                };
                // Decoys mirror their owner's turning.
                let rot = (2 * pr.launch_rotation as i64 - owner.rotation as i64)
                    .rem_euclid(ROTATION_UNITS as i64);
                a.ship(owner.kind, (rot / 1000) as u8)
            }
        };
        c.world_centered(r, region, x, y);
    }

    // --- Balls ---------------------------------------------------------------------------
    let ball_frames = a.powerb.frame_count(16, 16) / 3;
    if ball_frames > 0 {
        let ship_at = |pid: i16| {
            world
                .ships
                .iter()
                .find(|sh| sh.id == pid as u16 && sh.is_alive())
                .map(|sh| {
                    // With its carrier's picture ([`Canvas::held`]).
                    let (x, y) = c.held_ship(s, sh, alpha);
                    let radius = world.settings.ships[sh.kind as usize % 8].radius_pixels();
                    (x, y, s.drawn_direction(sh, alpha), radius)
                })
        };
        for (_, (x, y), phased) in s.balls.visible(world.tick, &s.ball_rules, alpha, ship_at) {
            let first = if phased { ball_frames } else { 0 };
            let region = anim_frame(a.powerb, 16, 16, first, ball_frames, 1.0, t);
            c.world_centered(r, region, x, y);
        }
    }

    s.lvz
        .draw(layer::AFTER_WEAPONS, c, ui, r, t, &s.screen_refs);

    // --- Exhaust (under ships) -----------------------------------------------------------
    for e in s
        .effects
        .iter()
        .filter(|e| matches!(e.kind, EffectKind::Exhaust | EffectKind::RocketExhaust))
    {
        let (fw, _, _) = e.kind.params();
        if c.off_screen_centered(e.x, e.y, fw as f32, fw as f32) {
            continue;
        }
        let (sheet, fw, n, dur) = match e.kind {
            EffectKind::RocketExhaust => (a.rocket, 24, a.rocket.frame_count(24, 24), 0.3),
            _ => (a.exhaust, 16, a.exhaust.frame_count(16, 16) / 2, 0.3),
        };
        let dt = t - e.start;
        if n > 0 && dt < dur {
            let i = ((dt / dur * n as f32) as u32).min(n - 1);
            c.world_centered(r, sheet.frame(fw, fw, i), e.x, e.y);
        }
    }

    // --- Ships ---------------------------------------------------------------------------
    let xradar = s.xradar();
    let mut labels = s.labels.take();
    labels.at.clear();
    labels.text.clear();
    // Draws a ship, or the gun it is while it rides another as a turret, centred
    // on a place, and keeps its name to draw that many rows down.
    let mut draw_ship = |ship: &Ship, (x, y): (f32, f32), row: u32| {
        let is_me = ship.id == me.id;
        let cloaked = ship.is_on(toggle::CLOAK);
        if cloaked && !is_me && !xradar {
            return;
        }
        let dir = s.drawn_direction(ship, alpha);
        let alpha_tint = if cloaked { 0.35 } else { 1.0 };
        let region = s
            .shown_host(ship.id)
            .and_then(|_| a.turret(is_me, dir))
            .unwrap_or_else(|| a.ship(ship.kind, dir));
        let start = labels.text.len();
        if !is_me && s.write_player_label(ship, &mut labels.text) {
            // Continuum puts the name and bounty at the ship's lower right, in team
            // colour (yellow for your team, blue for enemies).
            let (ux, uy) = c.world_to_ui_offset(x, y, 14.0, 10.0);
            let uy = uy + row as f32 * 12.0;
            let col = if ship.freq == me.freq {
                color::YELLOW
            } else {
                color::BLUE
            };
            if c.text_off_screen(ux, uy, labels.text[start..].chars().count()) {
                labels.text.truncate(start);
            } else {
                labels.at.push((ux, uy, col, start..labels.text.len()));
            }
        }
        c.world_centered_tint(r, region, x, y, [1.0, 1.0, 1.0, alpha_tint]);
    };
    for ship in &world.ships {
        // A turret is drawn with its host.
        if !ship.is_alive() || s.shown_host(ship.id).is_some() {
            continue;
        }
        let at = c.held_ship(s, ship, alpha);
        draw_ship(ship, at, 0);
        // Its turrets, on it and facing their own way, with their names in rows
        // under its own (nullspace `PlayerManager::Render`, MIT).
        let mut row = 0;
        for id in s.riders(ship.id) {
            if let Some(rider) = world.ship_index(id).map(|i| &world.ships[i])
                && rider.is_alive()
            {
                row += u32::from(id != me.id);
                draw_ship(rider, at, row);
            }
        }
    }

    // Not rounded here: the place is already a whole screen pixel, and
    // rounding it again in game pixels would move the name a whole game pixel
    // at a time while its ship moves a screen pixel at a time.
    for (ux, uy, col, range) in labels.at.iter().cloned() {
        c.text(r, ux, uy, col, &labels.text[range]);
    }
    s.labels.set(labels);

    // --- Fly-under tiles (drawn over ships) ------------------------------------------------
    for &(px, py, id) in &fly_under {
        let (region, size) = sized_tile(id);
        c.world_at(r, region, px, py, size);
    }
    s.fly_under.set(fly_under);

    // --- Effects ---------------------------------------------------------------------------
    for e in &s.effects {
        let sheet = match e.kind {
            EffectKind::BulletExplosion => a.explode0,
            EffectKind::BombExplosion => a.explode2,
            EffectKind::EmpExplosion => a.empburst,
            EffectKind::ShipExplosion => a.explode1,
            EffectKind::Warp => a.warp,
            EffectKind::Repel => a.repel,
            EffectKind::Exhaust | EffectKind::RocketExhaust => continue,
        };
        let (fw, fh, dur) = e.kind.params();
        if c.off_screen_centered(e.x, e.y, fw as f32, fh as f32) {
            continue;
        }
        if let Some(region) = once_frame(sheet, fw, fh, dur, t - e.start) {
            c.world_centered(r, region, e.x, e.y);
        }
    }

    s.lvz.draw(layer::AFTER_SHIPS, c, ui, r, t, &s.screen_refs);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`round`] and [`floor`] give exactly what `f32::round` and `f32::floor`
    /// give, to the bit and the sign of zero: at every half and whole number
    /// a screen can reach and the four values either side of each, and across
    /// every magnitude in steps, past the size where they hand over to the
    /// library and on to the infinities and NaN.
    #[test]
    fn rounding_in_code_matches_the_library_exactly() {
        let check = |x: f32| {
            assert_eq!(round(x).to_bits(), x.round().to_bits(), "round {x:e}");
            assert_eq!(floor(x).to_bits(), x.floor().to_bits(), "floor {x:e}");
        };
        let mut n = 0u64;
        for i in -40_000i32..=40_000 {
            let at = i as f32 * 0.5;
            let (mut below, mut above) = (at, at);
            for _ in 0..5 {
                check(below);
                check(above);
                below = below.next_down();
                above = above.next_up();
                n += 2;
            }
        }
        let mut bits = 0u32;
        while bits < 0x7F80_0000 {
            let x = f32::from_bits(bits);
            check(x);
            check(-x);
            bits += 1021;
            n += 2;
        }
        for x in [
            0.0,
            -0.0,
            8_388_607.5,
            -8_388_607.5,
            8_388_608.0,
            -8_388_608.0,
            8_388_609.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            check(x);
        }
        assert!(round(f32::NAN).is_nan() && floor(f32::NAN).is_nan());
        assert!(n > 4_000_000);
    }

    /// Every scale the settings offer, the middle ones among them.
    const SCALES: [f32; 7] = [1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];

    /// The camera rounded as [`Canvas::new`] rounds it.
    fn cam_phys(cam: f32, scale: f32) -> f32 {
        (cam * scale).round()
    }

    /// Your own ship, which the camera follows, never leaves its screen pixel
    /// as it flies -- at the middle scales too, where its half size is not a
    /// whole number of screen pixels (36 x 1.25 = 45, half of it 22.5). Before,
    /// at scale 2 it sat in three places a pixel apart.
    #[test]
    fn your_own_ship_stays_on_one_screen_pixel() {
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let mut seen = Vec::new();
            for i in 0..4000 {
                let cam = 8192.0 + i as f32 * 0.037;
                let x = screen_edge(cam, w, scale, cam_phys(cam, scale), 960.0);
                if !seen.contains(&x) {
                    seen.push(x);
                }
            }
            assert_eq!(seen.len(), 1, "scale {scale}: {seen:?}");
        }
    }

    /// Tiles laid side by side meet exactly, with no seam and no overlap,
    /// wherever the camera is: a tile is a whole number of screen pixels at
    /// every scale offered, and each lands where the last one ended.
    #[test]
    fn tiles_meet_at_every_scale() {
        for scale in SCALES {
            let w = (16.0 * scale).round();
            assert_eq!(w, 16.0 * scale, "scale {scale} gives a whole tile");
            for i in 0..500 {
                let cam = 3000.0 + i as f32 * 0.11;
                let c = cam_phys(cam, scale);
                for t in 180..200 {
                    let here = screen_edge(t as f32 * 16.0, 0.0, scale, c, 960.0);
                    let next = screen_edge((t + 1) as f32 * 16.0, 0.0, scale, c, 960.0);
                    assert_eq!(next - here, w, "scale {scale}, camera {cam}, tile {t}");
                }
            }
        }
    }

    /// A ship that is not moving stays still against the map while the camera
    /// moves: both are rounded the same way, once.
    #[test]
    fn something_still_stays_still_against_the_map() {
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let mut gaps = Vec::new();
            for i in 0..2000 {
                let cam = 5000.0 + i as f32 * 0.053;
                let c = cam_phys(cam, scale);
                let ship = screen_edge(5123.4, w, scale, c, 960.0);
                let tile = screen_edge(5120.0, 0.0, scale, c, 960.0);
                if !gaps.contains(&(ship - tile)) {
                    gaps.push(ship - tile);
                }
            }
            assert_eq!(gaps.len(), 1, "scale {scale}: {gaps:?}");
        }
    }

    /// A canvas at `scale` whose camera is at `cam` and moves `cam_step` in this
    /// tick.
    fn moving_canvas(
        art: &crate::game::art::Art,
        scale: f32,
        cam: (f32, f32),
        cam_step: (f32, f32),
    ) -> Canvas {
        let mut c = Canvas::new(
            art,
            crate::gfx::TextureId::for_test(0),
            (1920, 1080),
            scale,
            cam,
        );
        c.cam_step = Some(cam_step);
        c
    }

    /// Where `at` lands on the screen, against the screen's centre, for a ship
    /// `w` screen pixels wide: x, then y.
    fn on_screen(c: &Canvas, at: (f32, f32), w: f32) -> (f32, f32) {
        (
            screen_edge(at.0, w, c.scale, c.cam_phys.0, c.half.0) - c.half.0,
            screen_edge(at.1, w, c.scale, c.cam_phys.1, c.half.1) - c.half.1,
        )
    }

    /// Another ship flying beside you, as fast as you, keeps its pixel on the
    /// screen as your own ship does, on both axes. Rounded apart from the
    /// camera, it sat on two pixels and stepped between them as the two
    /// roundings fell apart.
    #[test]
    fn a_ship_flying_beside_you_keeps_its_place_on_screen() {
        let art = crate::game::art::Art::default();
        let v = (2.373, -1.119);
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let (mut held, mut apart) = (Vec::new(), Vec::new());
            for i in 0..3000 {
                let cam = (6000.0 + i as f32 * v.0, 7000.0 + i as f32 * v.1);
                let c = moving_canvas(&art, scale, cam, v);
                let at = (cam.0 + 123.37, cam.1 - 61.81);
                for (seen, at) in [(&mut held, c.held(at.0, at.1, v)), (&mut apart, at)] {
                    let px = on_screen(&c, at, w);
                    if !seen.contains(&px) {
                        seen.push(px);
                    }
                }
            }
            assert_eq!(held.len(), 1, "scale {scale}: {held:?}");
            assert!(apart.len() > 1, "scale {scale}: rounded apart, {apart:?}");
        }
    }

    /// A ship that is not moving is drawn exactly where everything else on the
    /// map is, so it stays still against the map while you fly past.
    #[test]
    fn a_still_ship_is_held_to_the_map() {
        let art = crate::game::art::Art::default();
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let mut gaps = Vec::new();
            for i in 0..2000 {
                let cam = (5000.0 + i as f32 * 0.53, 5000.0 - i as f32 * 0.29);
                let c = moving_canvas(&art, scale, cam, (0.53, -0.29));
                let at = c.held(5123.4, 4987.6, (0.0, 0.0));
                assert_eq!(at, (5123.4, 4987.6));
                let ship = on_screen(&c, at, w);
                let tile = on_screen(&c, (5120.0, 4976.0), 0.0);
                let gap = (ship.0 - tile.0, ship.1 - tile.1);
                if !gaps.contains(&gap) {
                    gaps.push(gap);
                }
            }
            assert_eq!(gaps.len(), 1, "scale {scale}: {gaps:?}");
        }
    }

    /// A ship moving against both the camera and the map takes the camera's
    /// rounding in proportion: here 2 game pixels a tick against the map and
    /// 2.5 against the camera, so four ninths of it, on each axis.
    #[test]
    fn a_ship_moving_against_both_is_held_in_proportion() {
        let art = crate::game::art::Art::default();
        let c = moving_canvas(&art, 1.0, (5000.3, 6000.2), (0.0, 1.5));
        let (x, y) = c.held(5100.0, 6100.0, (2.0, 0.0));
        let k = 2.0 / (2.0 + 2.5);
        assert!((x - (5100.0 + k * (5000.0 - 5000.3))).abs() < 1e-3, "{x}");
        assert!((y - (6100.0 + k * (6000.0 - 6000.2))).abs() < 1e-3, "{y}");
        // The camera's movement on the other axis gives a different weight.
        let c = moving_canvas(&art, 1.0, (5000.3, 6000.2), (1.5, 0.0));
        let (x, _) = c.held(5100.0, 6100.0, (2.0, 0.0));
        let k = 2.0 / (2.0 + 0.5);
        assert!((x - (5100.0 + k * (5000.0 - 5000.3))).abs() < 1e-3, "{x}");
    }

    /// As a ship and the camera both come to a stop, the ship's place moves
    /// smoothly onto the map instead of jumping there when the last of the
    /// speed is gone.
    #[test]
    fn a_ship_coming_to_rest_fades_onto_the_map() {
        let art = crate::game::art::Art::default();
        let mut last: Option<f32> = None;
        for i in 0..=200 {
            // Down by a tenth a step, the last one still.
            let v = if i == 200 { 0.0 } else { 0.9f32.powi(i) };
            let c = moving_canvas(&art, 1.0, (5000.4, 5000.4), (0.0, 0.0));
            let (x, _) = c.held(5100.0, 5100.0, (v, v));
            if let Some(was) = last {
                assert!((x - was).abs() < 0.05, "{was} -> {x} at {v}");
            }
            last = Some(x);
        }
        assert_eq!(last, Some(5100.0));
    }

    /// The free spectator camera, or a canvas nobody gave a camera step, draws
    /// every ship on the map.
    #[test]
    fn without_a_camera_step_ships_are_on_the_map() {
        let art = crate::game::art::Art::default();
        let mut c = moving_canvas(&art, 1.0, (5000.4, 5000.4), (2.0, 2.0));
        c.cam_step = None;
        assert_eq!(c.held(5100.0, 5100.0, (2.0, 2.0)), (5100.0, 5100.0));
    }

    /// Holding a ship moves it by at most half a screen pixel, whatever it and
    /// the camera are doing, so it only ever changes which pixel the ship is
    /// rounded to; and nothing that is not a number gets in.
    #[test]
    fn holding_a_ship_moves_it_at_most_half_a_screen_pixel() {
        let art = crate::game::art::Art::default();
        let mut seed = 0x2545_f491_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as f32 / u32::MAX as f32
        };
        for scale in SCALES {
            for _ in 0..5000 {
                let cam = (100.0 + next() * 16000.0, 100.0 + next() * 16000.0);
                let cam_step = (next() * 8.0 - 4.0, next() * 8.0 - 4.0);
                let c = moving_canvas(&art, scale, cam, cam_step);
                let (x, y) = (100.0 + next() * 16000.0, 100.0 + next() * 16000.0);
                let step = (next() * 8.0 - 4.0, next() * 8.0 - 4.0);
                let (hx, hy) = c.held(x, y, step);
                assert!(hx.is_finite() && hy.is_finite());
                assert!(
                    (hx - x).abs() * scale <= 0.5 + 0.01,
                    "{x} -> {hx} at {scale}"
                );
                assert!(
                    (hy - y).abs() * scale <= 0.5 + 0.01,
                    "{y} -> {hy} at {scale}"
                );
            }
        }
        let c = moving_canvas(&art, 1.0, (5000.3, 5000.3), (0.0, 0.0));
        assert_eq!(c.held(5000.0, 5000.0, (0.0, 0.0)), (5000.0, 5000.0));
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(c.held(5000.0, 5000.0, (bad, 1.0)), (5000.0, 5000.0));
            assert_eq!(c.held(5000.0, 5000.0, (1.0, bad)), (5000.0, 5000.0));
        }
    }

    /// Another player's ship is held by its sprung place and that place's own
    /// movement in the tick, the spring's included: flying beside you while its
    /// spring settles, it keeps its pixel on the screen.
    #[test]
    fn a_sprung_ship_beside_you_keeps_its_place_on_screen() {
        let art = crate::game::art::Art::default();
        let mut d = DrawnShip::new(0);
        let (v, spring) = (Pos::from_pixels(3, -1), (-0.37f32, 0.21f32));
        let step = (3.0 + spring.0, -1.0 + spring.1);
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let mut seen = Vec::new();
            for i in 0..1500i32 {
                let prev = Pos::from_pixels(5000 + 3 * i, 6000 - i);
                let pos = Pos::new(prev.x + v.x, prev.y + v.y);
                d.prev_offset = (4.0 + spring.0 * i as f32, -2.0 + spring.1 * i as f32);
                d.offset = (d.prev_offset.0 + spring.0, d.prev_offset.1 + spring.1);
                for alpha in [0.0, 0.31, 0.77] {
                    let at = drawn_at(prev, pos, Some(&d), alpha);
                    let cam = (at.0 - 211.3, at.1 + 87.9);
                    let c = moving_canvas(&art, scale, cam, step);
                    let held = c.held_motion(prev, pos, Some(&d), alpha);
                    // Weighed by the drawn place's own step, the spring's in it.
                    let want = c.held(at.0, at.1, step);
                    assert!(
                        (held.0 - want.0).abs() < 2e-3 && (held.1 - want.1).abs() < 2e-3,
                        "{held:?} against {want:?}"
                    );
                    let px = on_screen(&c, held, w);
                    if !seen.contains(&px) {
                        seen.push(px);
                    }
                }
            }
            assert_eq!(seen.len(), 1, "scale {scale}: {seen:?}");
        }
    }

    /// At scale 1 a ship lands where it always has: `round(x - 18)` less the
    /// camera, which is what both original clients do.
    #[test]
    fn scale_one_puts_a_ship_where_it_was() {
        for i in 0..5000 {
            let (x, cam) = (4000.0 + i as f32 * 0.173, 4100.0 + i as f32 * 0.061);
            let c = cam_phys(cam, 1.0);
            let before = (x - 18.0).round() - c + 960.0;
            assert_eq!(screen_edge(x, 36.0, 1.0, c, 960.0), before, "x {x}");
        }
    }

    /// A name keeps one distance from its ship as the ship flies, at every
    /// scale: the offset to the ship's lower right is rounded apart from the
    /// ship's position, as the ship's half size is.
    #[test]
    fn a_name_keeps_its_place_beside_its_ship() {
        let art = crate::game::art::Art::default();
        for scale in SCALES {
            let w = (36.0 * scale).round();
            let mut gaps = Vec::new();
            for i in 0..3000 {
                let cam = 6000.0 + i as f32 * 0.071;
                let x = 6100.0 + i as f32 * 0.113;
                let c = Canvas::new(
                    &art,
                    crate::gfx::TextureId::for_test(0),
                    (1920, 1080),
                    scale,
                    (cam, cam),
                );
                let ship = screen_edge(x, w, scale, c.cam_phys.0, c.half.0);
                let (ux, _) = c.world_to_ui_offset(x, x, 14.0, 10.0);
                // Where the glyphs land: the interface rounds to the pixel.
                let (label, _) = ui_span(ux, 8.0, scale);
                if !gaps.contains(&(label - ship)) {
                    gaps.push(label - ship);
                }
            }
            assert_eq!(gaps.len(), 1, "scale {scale}: {gaps:?}");
        }
    }

    /// The interface's pieces meet edge to edge at a middle scale. A panel's
    /// border is three one-pixel plies side by side; rounding each one's place
    /// and size apart left a gap of a screen pixel between two of them at 1.25.
    #[test]
    fn interface_pieces_meet_at_a_middle_scale() {
        for scale in SCALES {
            for x in [100.0, 101.0, 37.0, 0.0] {
                let mut end = None;
                for ply in 0..3 {
                    let (start, len) = ui_span(x + ply as f32, 1.0, scale);
                    assert!(len >= 1.0, "scale {scale}: a ply vanished");
                    if let Some(end) = end {
                        assert_eq!(start, end, "scale {scale}, x {x}, ply {ply}");
                    }
                    end = Some(start + len);
                }
            }
            // A glyph is a whole number of pixels at every scale offered, so a
            // line of text keeps an even pitch.
            let (_, glyph) = ui_span(3.0, 8.0, scale);
            assert_eq!(glyph, 8.0 * scale, "scale {scale}");
        }
    }

    /// What the drawing leaves out as off screen really is: whenever
    /// [`Canvas::off_screen_centered`] says so, the rectangle
    /// [`Canvas::world_centered`] would have drawn, for any frame up to that size,
    /// has no pixel on the screen; and whenever [`Canvas::text_off_screen`] says
    /// so, neither has any letter. Swept across every edge, at every scale, with a
    /// camera between pixels and a screen of odd size.
    #[test]
    fn what_is_left_out_is_off_screen() {
        let art = crate::game::art::Art::default();
        let screen = (641, 479);
        let (sw, sh) = (screen.0 as f32, screen.1 as f32);
        let mut left_out = 0;
        for scale in SCALES {
            let cam = (5000.3, 7000.7);
            let c = Canvas::new(&art, crate::gfx::TextureId::for_test(0), screen, scale, cam);
            for size in [1.0f32, 5.0, 8.0, 16.0, 24.0, 48.0, 80.0, 96.0] {
                for i in -900..900 {
                    let d = i as f32 * 0.37;
                    for (x, y) in [
                        (cam.0 - c.view_w / 2.0 + d, cam.1),
                        (cam.0 + c.view_w / 2.0 + d, cam.1),
                        (cam.0, cam.1 - c.view_h / 2.0 + d),
                        (cam.0, cam.1 + c.view_h / 2.0 + d),
                    ] {
                        if !c.off_screen_centered(x, y, size, size) {
                            continue;
                        }
                        left_out += 1;
                        for frame in [size, (size - 1.0).max(1.0), (size / 2.0).ceil()] {
                            let region = Region {
                                x: 0,
                                y: 0,
                                w: frame as u32,
                                h: frame as u32,
                            };
                            let (w, h) = c.size_px(region);
                            let px = screen_edge(x, w, scale, c.cam_phys.0, c.half.0);
                            let py = screen_edge(y, h, scale, c.cam_phys.1, c.half.1);
                            assert!(
                                px + w <= 0.0 || py + h <= 0.0 || px >= sw || py >= sh,
                                "scale {scale}, size {size}, frame {frame} at ({x}, {y})"
                            );
                        }
                    }
                }
            }
            for chars in [1usize, 5, 20, 40] {
                for i in -900..900 {
                    let d = i as f32 * 0.29;
                    for (ux, uy) in [
                        (d - chars as f32 * 8.0, 50.0),
                        (c.view_w + d, 50.0),
                        (50.0, d - 12.0),
                        (50.0, c.view_h + d),
                    ] {
                        if !c.text_off_screen(ux, uy, chars) {
                            continue;
                        }
                        left_out += 1;
                        let (y0, h) = ui_span(uy, 12.0, scale);
                        for k in 0..chars {
                            let (x0, w) = ui_span(ux + k as f32 * 8.0, 8.0, scale);
                            assert!(
                                x0 + w <= 0.0 || y0 + h <= 0.0 || x0 >= sw || y0 >= sh,
                                "scale {scale}, letter {k} of {chars} at ({ux}, {uy})"
                            );
                        }
                    }
                }
            }
        }
        assert!(left_out > 10_000, "the sweep reaches past every edge");
        // NaN is never left out, so it is drawn as it was.
        let c = Canvas::new(
            &art,
            crate::gfx::TextureId::for_test(0),
            screen,
            1.0,
            (0.0, 0.0),
        );
        assert!(!c.off_screen_centered(f32::NAN, 0.0, 16.0, 16.0));
        assert!(!c.text_off_screen(f32::NAN, 0.0, 4));
    }
}
