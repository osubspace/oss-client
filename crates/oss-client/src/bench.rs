//! `--bench <WxH>`: the game's real frame, timed stage by stage, with no window.
//!
//! A replay (or the sandbox) is played through the same `Sandbox::update` and
//! `Sandbox::draw` the window runs, into an offscreen texture of the size asked
//! for. Frames are paced on a fixed clock rather
//! than the wall clock, so the frame drawn at a given point of a recording is the
//! same picture on every run and every build: `--bench-shots` saves frames at
//! fixed points and logs a hash of each, which is how a change to the drawing
//! code is shown to leave the picture as it was. With them it logs a hash of
//! everything the card was handed, frame by frame (`Renderer::watch_input`):
//! where that agrees between two builds with the same shaders, every frame of
//! the run was the same picture, the unsaved ones included.
//!
//! What it reports, per frame, with the distribution `OSS_PERF` keeps:
//! `update` (input, network, simulation), `draw` (the game building its quads),
//! `write` (uniform and vertex buffers), `encode`, `submit`, and `gpu`: the wait
//! for the GPU to finish the frame. The renderer waits for every frame, so the
//! frame total is the whole of one frame's work end to end with nothing
//! overlapped. What it cannot report is the swapchain: `acquire` and `present`
//! belong to a window and are near zero here; `OSS_PERF` measures them in a
//! window.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use oss_assets::AssetDirs;

use crate::app::{Mode, Options};
use crate::game::input::InputState;
use crate::game::online::Online;
use crate::game::sandbox::Sandbox;
use crate::gfx::{FrameError, Perf, Renderer, Stage};

/// What `--bench` and the options beside it asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct Bench {
    /// The size to draw at, in physical pixels.
    pub size: (u32, u32),
    /// Frames a second of the fixed clock: how far the game moves between frames.
    pub fps: u32,
    /// Seconds into the run (after the arena is entered) to start timing; the
    /// frames before it are run but not drawn.
    pub from: f32,
    /// Seconds to time for; `None` runs to the end of the replay.
    pub secs: Option<f32>,
    /// Where to save frames, every `shot_every` seconds of the timed part.
    pub shots: Option<PathBuf>,
    pub shot_every: f32,
}

impl Default for Bench {
    fn default() -> Self {
        Self {
            size: (1920, 1080),
            fps: 300,
            from: 0.0,
            secs: None,
            shots: None,
            shot_every: 10.0,
        }
    }
}

/// Reads `<w>x<h>`.
pub(crate) fn parse_size(v: &str) -> Option<(u32, u32)> {
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((64..=8192).contains(&w) && (64..=8192).contains(&h)).then_some((w, h))
}

/// The longest a replay may take to reach its arena before the bench gives up.
const ENTER_LIMIT: Duration = Duration::from_secs(300);

pub(crate) fn run(
    options: &Options,
    bench: &Bench,
    dir: &AssetDirs,
    level: &[u8],
) -> Result<(), String> {
    let (w, h) = bench.size;
    if let Some(dir) = &bench.shots {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut r = Renderer::offscreen(w, h)?;
    r.set_middle_scales(options.middle_scales.unwrap_or_default());
    // With the saved frames, a hash of everything the card is handed: see
    // `Renderer::watch_input`. Left off otherwise, so a timed run does not pay
    // for it.
    if bench.shots.is_some() {
        r.watch_input();
    }
    let step = Duration::from_secs_f64(1.0 / f64::from(bench.fps.max(1)));
    let base = Instant::now();
    let mut virt = Duration::ZERO;
    let tick = |virt: &mut Duration| {
        *virt += step;
        crate::clock::fix(Some(base + *virt));
    };
    crate::clock::fix(Some(base));
    // No window, so no display factor: scale 1 unless one is given, held to
    // the quarter steps the game takes.
    let scale = crate::config::to_quarter(options.scale.unwrap_or(1.0))
        .clamp(1.0, crate::config::SCALE_MAX);
    let mut replay_end = None;
    // The arena's own making -- its art read and packed, its map and its
    // textures -- is timed by the wall clock, apart from the frames: a player
    // waits through it once, on the way in.
    let mut making = Instant::now();
    let built = match &options.mode {
        Mode::Replay(path) => {
            let end = oss_session::replay::Player::open(path)?.duration_ms();
            log::info!("bench: the replay runs {:.1}s", f64::from(end) / 1000.0);
            replay_end = Some(Duration::from_millis(u64::from(end)));
            let mut net = Online::open_replay(path)?;
            while !net.ready() {
                if let Some(e) = &net.error {
                    return Err(e.clone());
                }
                if virt > ENTER_LIMIT {
                    return Err("the replay never reached its arena".into());
                }
                tick(&mut virt);
                net.pump();
            }
            making = Instant::now();
            Sandbox::new_online(&mut r, dir, net, scale, None)
        }
        Mode::Sandbox { ship, .. } => Sandbox::new(&mut r, dir, level, *ship, scale, None),
        _ => Err("--bench plays --replay or --sandbox".into()),
    };
    let mut game = match built {
        Ok(g) => g,
        Err(e) => {
            crate::clock::fix(None);
            return Err(e);
        }
    };
    game.blink = crate::app::blink_log(options);
    log::info!(
        "bench: the arena was made in {:.1} ms",
        making.elapsed().as_secs_f64() * 1000.0
    );
    let entered = virt;
    log::info!(
        "bench: {w}x{h} at scale {scale}, middle scales {}, {} frames a second of game time, arena entered {:.2}s in",
        r.middle_scales_said(),
        bench.fps,
        entered.as_secs_f32()
    );
    let mut input = InputState::new(options.bindings.clone());
    // The sandbox never ends by itself.
    let secs = bench.secs.or(replay_end.is_none().then_some(20.0));
    let mut next_shot = bench.from;
    let mut timing = false;
    let mut frames = 0u64;
    loop {
        tick(&mut virt);
        let t = (virt - entered).as_secs_f32();
        if secs.is_some_and(|s| t >= bench.from + s)
            || replay_end.is_some_and(|end| virt >= end + Duration::from_secs(1))
        {
            break;
        }
        if t < bench.from {
            game.update(&mut input);
            continue;
        }
        if !timing {
            timing = true;
            *r.perf() = Perf::recording();
        }
        let frame_at = Instant::now();
        game.update(&mut input);
        r.perf().record(Stage::Update, frame_at.elapsed());
        let at = Instant::now();
        let stars = game.draw(&mut r);
        r.perf().record(Stage::Draw, at.elapsed());
        if let Some(shots) = &bench.shots
            && t >= next_shot
        {
            r.capture = Some(shots.join(format!("frame-{next_shot:07.2}s.png")));
            // Up to the frame before this one, so a difference between two
            // runs can be placed between two saved frames.
            if let Some(hash) = r.input_hash() {
                log::info!("bench: card input {hash:016x} before the frame at {next_shot:.2}s");
            }
            next_shot += bench.shot_every.max(0.01);
        }
        match r.render(Some(stars), 0.0) {
            Ok(()) | Err(FrameError::Skip) => {}
            Err(FrameError::Fatal(e)) => {
                crate::clock::fix(None);
                return Err(e);
            }
        }
        r.finish();
        r.perf().frame_done(frame_at.elapsed());
        frames += 1;
    }
    crate::clock::fix(None);
    if let Some(hash) = r.input_hash() {
        log::info!("bench: card input {hash:016x} over {frames} frames");
    }
    // The report is the recording's own, written when the renderer goes.
    drop(r);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_as_width_by_height() {
        assert_eq!(parse_size("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_size("640X480"), Some((640, 480)));
        assert_eq!(parse_size("1920"), None);
        assert_eq!(parse_size("10x10"), None, "too small to be a screen");
    }
}
