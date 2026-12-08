//! GPU setup and the batched sprite renderer.
//!
//! Everything is drawn as tinted quads in physical pixels. Callers place sprites in
//! "game pixels" multiplied by the pixel scale and snapped to whole physical pixels,
//! which keeps pixel art crisp at any window size or DPI while letting motion between
//! game pixels stay smooth at high scales.
//!
//! A quad drawn at a whole number of pixels to the texel reads the nearest texel.
//! One drawn between whole numbers -- a tile at scale 1.5 -- gives every texel the
//! same width of screen and blends the pixel a texel edge crosses; see
//! `between_texels` and `fs_sharp` in `sprite.wgsl`.

pub mod atlas;
pub mod perf;
#[cfg(test)]
mod scale_tests;

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use winit::window::Window;

pub use atlas::{AtlasBuilder, Region};
pub use perf::{FrameWork, Perf, Stage};

/// One sprite as the card reads it: drawn as an instance of two triangles,
/// whose six corners the vertex shader takes from these numbers.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct Sprite {
    /// Left, top, right and bottom edges, in physical pixels.
    pub rect: [f32; 4],
    /// The texture's left, top, right and bottom, from 0 to 1.
    pub uv: [f32; 4],
    pub color: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Globals {
    screen: [f32; 2],
    camera: [f32; 2],
    scale: f32,
    time: f32,
    _pad: [f32; 2],
}

/// Handle to a texture owned by the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureId {
    slot: u32,
    /// Bumped every time the slot is freed, so a handle kept past
    /// [`Renderer::free_texture`] draws nothing instead of whatever took its place.
    generation: u32,
}

impl TextureId {
    /// A handle to no texture, for tests that don't have a GPU. Drawing with it is
    /// ignored, like any handle to a slot that was never filled.
    #[cfg(test)]
    pub fn for_test(slot: u32) -> Self {
        Self {
            slot,
            generation: 0,
        }
    }
}

struct GpuTexture {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    /// Holds a texel neither wholly clear nor wholly opaque, which the one
    /// filtered read cannot mix (see `fs_sharp_one`): such a texture's middle
    /// quads take the four-read shader on every adapter. Set from what was
    /// uploaded; once a part-update brings one, kept until a whole upload says
    /// otherwise.
    partly_clear: bool,
}

/// One slot in [`Slots`]. A freed slot keeps its generation and is handed out again.
struct Slot<T> {
    generation: u32,
    value: Option<T>,
}

/// The table behind [`TextureId`]: hands out slots, frees them for reuse, and refuses
/// a handle whose slot was freed since it was issued.
///
/// Generic over the payload and free of wgpu so the part that is easy to get subtly
/// wrong — handing a reused slot to a handle that predates the reuse — can be tested
/// without a GPU. See the tests at the bottom of this file.
struct Slots<T> {
    slots: Vec<Slot<T>>,
    /// Slots whose value was freed, reused by the next `insert`.
    free: Vec<usize>,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Slots<T> {
    /// Stores `value` in a free slot, or a new one, and returns a handle to it.
    fn insert(&mut self, value: T) -> TextureId {
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot].value = Some(value);
                log::debug!(
                    "reusing texture slot {slot} as gen {}",
                    self.slots[slot].generation
                );
                slot
            }
            None => {
                self.slots.push(Slot {
                    generation: 0,
                    value: Some(value),
                });
                self.slots.len() - 1
            }
        };
        TextureId {
            slot: slot as u32,
            generation: self.slots[slot].generation,
        }
    }

    /// The value `id` refers to, or `None` if the slot is empty or has been reused
    /// since `id` was issued.
    fn get(&self, id: TextureId) -> Option<&T> {
        self.slots
            .get(id.slot as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.value.as_ref())
    }

    /// [`Slots::get`], to change.
    fn get_mut(&mut self, id: TextureId) -> Option<&mut T> {
        self.slots
            .get_mut(id.slot as usize)
            .filter(|s| s.generation == id.generation)
            .and_then(|s| s.value.as_mut())
    }

    /// Replaces what `id` refers to, keeping the handle valid. Does nothing to a
    /// stale handle.
    fn replace(&mut self, id: TextureId, value: T) -> bool {
        match self.slots.get_mut(id.slot as usize) {
            Some(slot) if slot.generation == id.generation => {
                slot.value = Some(value);
                true
            }
            _ => false,
        }
    }

    /// Drops what `id` refers to and frees its slot. Bumping the generation is what
    /// stops a handle kept past this from reading whatever lands in the slot next.
    fn free(&mut self, id: TextureId) -> bool {
        let Some(slot) = self.slots.get_mut(id.slot as usize) else {
            return false;
        };
        if slot.generation != id.generation || slot.value.is_none() {
            return false;
        }
        slot.value = None;
        slot.generation = slot.generation.wrapping_add(1);
        log::debug!(
            "freed texture slot {} (gen {} -> {})",
            id.slot,
            id.generation,
            slot.generation
        );
        self.free.push(id.slot as usize);
        true
    }
}

/// A run of sprites in the queue drawn from one texture: the first and how many.
struct Batch {
    texture: TextureId,
    start: u32,
    count: u32,
    /// Drawn by the sharp pipeline: see [`between_texels`].
    sharp: bool,
}

/// Whether a quad `len` screen pixels long, showing `texels` texels, draws them
/// at a middle scale: more than one pixel to the texel, and not a whole number.
///
/// In a picture drawn at a middle scale, those quads go through `fs_sharp`,
/// which blends a pixel that a texel edge passes through; every other quad
/// keeps the nearest read of `fs_main` untouched. A picture at a whole scale --
/// 1, 2, 3 ... -- never blends (see [`Renderer::quad`]), so it is the one it
/// always was, pixel for pixel. A quad that is only being shrunk keeps the
/// nearest read too.
fn between_texels(len: f32, texels: u32) -> bool {
    if texels == 0 {
        return false;
    }
    let k = len.abs() / texels as f32;
    k > 1.0 && k.is_finite() && k.fract() != 0.0
}

/// Whether a texel is wholly clear but holds a colour: what [`survey`] looks
/// for, said plainly, and what a test holds it to.
#[cfg(test)]
fn stray(px: &[u8; 4]) -> bool {
    px[3] == 0 && px[..3] != [0, 0, 0]
}

/// Whether a texel is neither wholly clear nor wholly opaque: the other thing
/// [`survey`] looks for.
#[cfg(test)]
fn partly_clear(px: &[u8; 4]) -> bool {
    px[3] != 0 && px[3] != 255
}

/// What an upload holds that the middle-scale reads care about: a clear
/// texel with a colour, and a texel only partly clear. One pass.
///
/// The atlas is millions of texels and is read here on the way into every
/// arena, so the pass is written for the processor to take several texels in
/// an instruction: a texel is read as one number, both questions are asked
/// of it without a branch, and a block's answers are gathered before anything
/// is decided. A texture that has shown both is read no further.
fn survey(rgba: &[u8]) -> (bool, bool) {
    let mut found = (false, false);
    for block in rgba.as_chunks::<4>().0.chunks(4096) {
        let (mut strays, mut partly) = (false, false);
        for px in block {
            // Red in the low byte and opacity in the high one.
            let texel = u32::from_le_bytes(*px);
            let opacity = texel >> 24;
            // Clear, and yet not nothing: what is left is a colour.
            strays |= (opacity == 0) & (texel != 0);
            // From 1 to 254.
            partly |= opacity.wrapping_sub(1) < 254;
        }
        found = (found.0 | strays, found.1 | partly);
        if found == (true, true) {
            break;
        }
    }
    found
}

/// `rgba` with every wholly clear texel black, borrowed when it already is.
///
/// A clear texel's colour is never seen through a direct read: it is
/// discarded. The filtered read at a middle scale weighs it in, though, and
/// what that read relies on to leave no dark fringe is that a clear texel adds
/// nothing but clearness, which it does when it is black. Art keyed on black
/// is already so; an image with its own transparency may not be.
fn clear_is_black(rgba: &[u8], strays: bool) -> std::borrow::Cow<'_, [u8]> {
    if !strays {
        return std::borrow::Cow::Borrowed(rgba);
    }
    let mut out = rgba.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            *px = [0; 4];
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Which of the two middle-scale shaders, which draw the same picture (to
/// within one step of eight-bit colour) by different reads: `fs_sharp_one`,
/// one filtered read a pixel, on a graphics card; `fs_sharp`, a direct read
/// inside a texel and four at an edge, on a software adapter (`cpu`).
///
/// A card filters a read in its texture unit at the speed it reads one, so
/// one read is the least it can be asked for. A software adapter filters in
/// code: measured on WARP, Windows' own, at 1.5 over a recorded game, one
/// filtered read a pixel took the card time from about 15 ms a frame to
/// about 78, and four direct reads at the edges to 26-31. `OSS_GFX_SHARP=four` or `one` picks
/// either on any machine, so the two can be compared on it.
fn sharp_fs(cpu: bool) -> &'static str {
    match std::env::var("OSS_GFX_SHARP").as_deref() {
        Ok("four") => "fs_sharp",
        Ok("one") => "fs_sharp_one",
        _ if cpu => "fs_sharp",
        _ => "fs_sharp_one",
    }
}

/// `OSS_GFX_FILTER=nearest`: draw every quad with the nearest read, as before
/// middle scales were blended, so the two can be compared on one build.
fn nearest_only() -> bool {
    std::env::var("OSS_GFX_FILTER").as_deref() == Ok("nearest")
}

/// Parameters for the starfield background.
#[derive(Debug, Clone, Copy)]
pub struct StarParams {
    /// Camera centre in game pixels.
    pub camera: [f32; 2],
    pub scale: f32,
}

/// How many frames may be with the GPU, unfinished, before the renderer stops
/// building another one.
///
/// The surface is normally the client's only pacing. `get_current_texture` does
/// not hand back a buffer until the swapchain has one free, and with
/// `desired_maximum_frame_latency` set to 1 that holds the client at two frames:
/// one being drawn, one waiting. Measured on the slowest renderer this project
/// has -- a CPU adapter running the sandbox at 17 frames a second -- the count
/// never moved off two, so three leaves a frame of slack and a client whose
/// surface presents never meets this bound at all.
///
/// A surface that cannot present never holds the client anywhere, and then
/// nothing paces it: it submits as fast as it can encode, measured at 1,000 to
/// 3,700 frames a second against a renderer finishing 18 of them. Every
/// unfinished frame holds its command buffer, the staging memory for its vertex
/// and uniform writes, and about eight GPU handles -- some 326 KB a frame -- so
/// the process reached 3 GB and 14,000 outstanding frames within 13 seconds and
/// was still climbing. Past this bound another frame cannot help: none of them
/// can be shown, and the renderer is already behind.
const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// How long to wait at that bound for the oldest frame to come back before giving
/// up on the frame in hand.
///
/// Longer than a whole frame on the slowest renderer here (about 60 ms), so a
/// merely slow one is paced rather than dropped; short enough that a surface
/// which has stopped finishing work altogether still leaves the event loop
/// pumping input and the network about ten times a second, which is what keeps
/// Esc and the window's close button answering and the zone connection from
/// timing out.
const FRAME_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// The frames handed to the GPU that have not come back yet, oldest first.
///
/// Kept apart from [`Renderer`], and generic over the submission handle, because
/// the rule it holds to is the whole of the fix and none of it needs a GPU: the
/// tests at the foot of this file run on a machine that cannot present a frame at
/// all, which is the machine the fault was found on.
struct InFlight<I> {
    frames: std::collections::VecDeque<I>,
    limit: usize,
}

impl<I> InFlight<I> {
    fn new(limit: usize) -> Self {
        Self {
            frames: std::collections::VecDeque::with_capacity(limit),
            limit,
        }
    }

    /// Whether another frame may be built, given `finish`: a way to wait for the
    /// oldest frame already out, answering whether it is done.
    ///
    /// Below the limit this costs nothing and says yes. At the limit it waits for
    /// the oldest frame and, if that one is done, makes room for exactly one more;
    /// if it is not, the answer is no and the caller drops the frame it was about
    /// to build. Either way the count never rises above the limit, which is the
    /// property the fix rests on: past the limit a frame is only ever added in
    /// place of one that has come back.
    ///
    /// The oldest is the right frame to ask about because submissions finish in
    /// the order they were made.
    fn room_for_another(&mut self, finish: impl FnOnce(&I) -> bool) -> bool {
        if self.frames.len() < self.limit {
            return true;
        }
        let Some(oldest) = self.frames.front() else {
            // Only reachable with a limit of zero, which nothing here asks for.
            return true;
        };
        if finish(oldest) {
            self.frames.pop_front();
            true
        } else {
            false
        }
    }

    fn push(&mut self, frame: I) {
        self.frames.push_back(frame);
    }

    fn len(&self) -> usize {
        self.frames.len()
    }
}

/// The size of one of the staging buffers a frame's globals and sprites are
/// written into on their way to the card: room for some 5,400 sprites, four
/// times what a busy screen at 1920x1080 draws. A frame with more is given a
/// buffer of its own size, which is kept for the next such frame.
///
/// `Queue::write_buffer` makes a staging buffer for every call, copies into
/// it, and frees it once the card has taken the copy: two buffers made and
/// two freed for every frame drawn. The belt keeps its buffers instead, each
/// mapped again when the card has finished with it, so a frame makes none:
/// after the first few frames there are as many as there are frames with the
/// card at once, and they go round. The bytes that reach the globals and the
/// sprite buffer, and the order they arrive in before the frame's pass, are
/// the same.
const BELT_CHUNK: u64 = 256 * 1024;

/// Which fragment entry point the sprite pipeline uses: a direct texel fetch,
/// or `OSS_GFX_SAMPLE=sample` for the filtered read it replaced.
///
/// Reading a texel is the dearest thing a sprite pass does on a software
/// adapter, and the two ways of doing it are not close there: see the comment
/// on `fs_main` in `sprite.wgsl`. The switch exists so the difference can be
/// re-measured on any machine rather than taken on trust.
fn sprite_fs() -> &'static str {
    if std::env::var("OSS_GFX_SAMPLE").as_deref() == Ok("sample") {
        "fs_sampled"
    } else {
        "fs_main"
    }
}

/// `OSS_GFX_SIZE=<w>x<h>`: render at this size whatever the window is, so the
/// pixel count can be swept where the window size is not ours to choose. DXGI
/// stretches a swapchain smaller than its window when it presents, which is what
/// a 1998 client in a window did too.
fn forced_size() -> Option<(u32, u32)> {
    let v = std::env::var("OSS_GFX_SIZE").ok()?;
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    (64..=8192).contains(&w).then_some((w, h))
}

pub struct Renderer {
    /// The window's surface; `None` for [`Renderer::offscreen`].
    surface: Option<wgpu::Surface<'static>>,
    /// What an offscreen renderer draws into instead of a surface.
    target: Option<wgpu::Texture>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    sprite_pipeline: wgpu::RenderPipeline,
    /// What draws the quads [`between_texels`] picks out: the shader
    /// `sharp_fs` gives this adapter.
    sharp_pipeline: wgpu::RenderPipeline,
    /// `fs_sharp`, for those quads of a texture with a partly clear texel,
    /// on every adapter (see `GpuTexture::partly_clear`).
    four_pipeline: wgpu::RenderPipeline,
    /// The shader `sharp_pipeline` runs, for the bench to say.
    sharp_fs: &'static str,
    star_pipeline: wgpu::RenderPipeline,
    /// Middle scales drawn nearest: by the settings ([`Renderer::set_middle_scales`]) or `OSS_GFX_FILTER=nearest`.
    nearest_only: bool,
    globals_buf: wgpu::Buffer,
    globals_bg: wgpu::BindGroup,
    texture_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// Linear, for `fs_sharp_one`.
    linear: wgpu::Sampler,
    textures: Slots<GpuTexture>,
    vbuf: wgpu::Buffer,
    /// How many sprites `vbuf` holds.
    vbuf_capacity: usize,
    /// What carries each frame's globals and sprites to their buffers: see
    /// [`BELT_CHUNK`].
    belt: wgpu::util::StagingBelt,
    sprites: Vec<Sprite>,
    batches: Vec<Batch>,
    pub present_mode: wgpu::PresentMode,
    /// When set, the next rendered frame is also saved to this PNG file.
    pub capture: Option<std::path::PathBuf>,
    /// Frames given to the GPU that have not come back; see
    /// [`MAX_FRAMES_IN_FLIGHT`].
    in_flight: InFlight<wgpu::SubmissionIndex>,
    /// Per-frame stage timings, off unless `OSS_PERF` is set.
    perf: Perf,
    /// Set by `OSS_GFX_NO_STARS`: leaves the starfield out, which is how its
    /// share of a frame is priced -- a fullscreen procedural pass is the
    /// largest single thing a frame does on a software adapter.
    skip_stars: bool,
    /// Pixels the frame's quads cover, counting overdraw: what the sprite pass
    /// actually asks the rasteriser to fill, which frame rate alone never says.
    quad_px: u64,
    /// Texture bytes handed to the GPU since the last frame: what a frame
    /// re-uploads, which should be nothing on most frames.
    uploaded: u64,
    /// The last frame handed to the GPU, for [`Renderer::finish`].
    last_submission: Option<wgpu::SubmissionIndex>,
    /// A hash of everything handed to the card so far, when one is kept: see
    /// [`Renderer::watch_input`].
    fed: Option<u64>,
    /// What times the card's own work on a frame, on an offscreen renderer
    /// whose card can write timestamps; `None` otherwise.
    pass_timer: Option<PassTimer>,
    /// Screenshots being compressed and written, each on a thread of its own;
    /// waited for when the renderer goes, so a run that ends on a screenshot
    /// still saves it.
    saving: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for Renderer {
    fn drop(&mut self) {
        for save in self.saving.drain(..) {
            let _ = save.join();
        }
    }
}

/// Two timestamps the card writes at the start and the end of the frame's
/// render pass, and the buffers that bring them back: the card's own time for
/// the frame, which the processor's clock cannot see. Only `--bench` has one,
/// so a window's frame is never held up reading it back.
struct PassTimer {
    set: wgpu::QuerySet,
    /// Where the card resolves the two timestamps.
    resolved: wgpu::Buffer,
    /// A copy the processor can map.
    read: wgpu::Buffer,
    /// Nanoseconds per timestamp tick.
    period: f32,
    /// Timestamps were written by the last frame and not yet read.
    pending: bool,
}

impl PassTimer {
    fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Option<Self> {
        if !device.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
            return None;
        }
        let buffer = |label, usage| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: 2 * std::mem::size_of::<u64>() as u64,
                usage,
                mapped_at_creation: false,
            })
        };
        Some(Self {
            set: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("pass timer"),
                ty: wgpu::QueryType::Timestamp,
                count: 2,
            }),
            resolved: buffer(
                "pass timer resolved",
                wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            ),
            read: buffer(
                "pass timer read",
                wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ),
            period: queue.get_timestamp_period(),
            pending: false,
        })
    }

    /// The card's time between the two timestamps of the frame just finished,
    /// once the GPU is done with it; `None` if it wrote none or they make no sense.
    fn read(&mut self, device: &wgpu::Device) -> Option<std::time::Duration> {
        if !std::mem::take(&mut self.pending) {
            return None;
        }
        self.read.map_async(wgpu::MapMode::Read, .., |_| {});
        let wait = wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(2)),
        };
        if device.poll(wait).is_err() {
            // Not mapped in time: unmapping drops the request, so the next
            // frame's times can be copied into the buffer.
            self.read.unmap();
            return None;
        }
        let took = self.read.get_mapped_range(..).ok().and_then(|data| {
            let stamps: &[u64] = bytemuck::cast_slice(&data);
            let ticks = stamps.get(1)?.checked_sub(*stamps.first()?)?;
            let ns = ticks as f64 * f64::from(self.period);
            (ns.is_finite() && ns >= 0.0).then(|| std::time::Duration::from_nanos(ns as u64))
        });
        self.read.unmap();
        took
    }
}

/// Whether an environment variable is set to something other than `0`. Used by
/// the measurement switches, which are all off unless asked for.
fn flag(name: &str) -> bool {
    let v = std::env::var(name).unwrap_or_default();
    !v.is_empty() && v != "0"
}

/// FNV-1a over a frame's pixels: logged with each screenshot so two runs can be
/// compared for an identical picture without comparing the files.
/// Writes `rgba`, `w` by `h`, to `path` as a PNG, and says so in the log with a
/// hash of its pixels.
fn write_screenshot(path: &std::path::Path, w: u32, h: u32, rgba: &[u8]) {
    let result = std::fs::File::create(path)
        .map_err(|e| e.to_string())
        .and_then(|f| {
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w, h);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().map_err(|e| e.to_string())?;
            writer.write_image_data(rgba).map_err(|e| e.to_string())
        });
    match result {
        Ok(()) => log::info!(
            "saved screenshot {} (pixels {:016x})",
            path.display(),
            pixel_hash(rgba)
        ),
        Err(e) => log::warn!("screenshot {}: {e}", path.display()),
    }
}

fn pixel_hash(rgba: &[u8]) -> u64 {
    hash_on(0xcbf2_9ce4_8422_2325, rgba)
}

/// FNV-1a carried on from `h` over `bytes`.
fn hash_on(h: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(h, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Carries the card-input hash, when one is kept, on over `parts`: see
/// [`Renderer::watch_input`].
fn feed(fed: &mut Option<u64>, parts: &[&[u8]]) {
    if let Some(h) = fed.as_mut() {
        *h = parts.iter().fold(*h, |h, part| hash_on(h, part));
    }
}

/// `words` as bytes, for [`feed`].
fn words<const N: usize>(words: [u32; N]) -> [[u8; 4]; N] {
    words.map(u32::to_le_bytes)
}

#[derive(Debug)]
pub enum FrameError {
    /// Skip this frame (minimised, timeout); try again next frame.
    Skip,
    /// Unrecoverable surface/device failure.
    Fatal(String),
}

impl Renderer {
    pub fn new(window: Arc<Window>, vsync: bool) -> Result<Self, String> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| e.to_string())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("no suitable GPU adapter: {e}"))?;
        if flag("OSS_GFX_ADAPTERS") {
            for a in pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all())) {
                let info = a.get_info();
                log::info!(
                    "adapter: {:?} backend, {:?}, {:?}, driver {:?} {:?}, presents here: {}",
                    info.backend,
                    info.device_type,
                    info.name,
                    info.driver,
                    info.driver_info,
                    a.is_surface_supported(&surface),
                );
            }
        }
        log::info!("GPU: {:?}", adapter.get_info());
        let (device, queue) = Self::device(&adapter, wgpu::Features::empty())?;

        let size = window.inner_size();
        let forced_px = forced_size();
        log::info!(
            "window inner size {}x{} physical, scale factor {}",
            size.width,
            size.height,
            window.scale_factor()
        );
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("surface has no formats")?;
        let forced = std::env::var("OSS_GFX_PRESENT").ok().and_then(|v| {
            let m = match v.to_ascii_lowercase().as_str() {
                "fifo" => wgpu::PresentMode::Fifo,
                "fiforelaxed" | "fifo-relaxed" => wgpu::PresentMode::FifoRelaxed,
                "mailbox" => wgpu::PresentMode::Mailbox,
                "immediate" => wgpu::PresentMode::Immediate,
                other => {
                    log::warn!("OSS_GFX_PRESENT: no present mode called {other:?}");
                    return None;
                }
            };
            if caps.present_modes.contains(&m) {
                Some(m)
            } else {
                log::warn!("OSS_GFX_PRESENT: this surface has no {m:?}");
                None
            }
        });
        let latency = std::env::var("OSS_GFX_LATENCY")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(1);
        let present_mode = if let Some(m) = forced {
            m
        } else if vsync {
            wgpu::PresentMode::Fifo
        } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else {
            wgpu::PresentMode::Fifo
        };
        log::info!(
            "surface format {format:?}, present mode {present_mode:?} of {:?}, frame latency {latency}",
            caps.present_modes
        );
        let config = wgpu::SurfaceConfiguration {
            usage: if caps.usages.contains(wgpu::TextureUsages::COPY_SRC) {
                wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
            } else {
                wgpu::TextureUsages::RENDER_ATTACHMENT
            },
            format,
            width: forced_px.map_or(size.width, |(w, _)| w).max(1),
            height: forced_px.map_or(size.height, |(_, h)| h).max(1),
            present_mode,
            desired_maximum_frame_latency: latency,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        let sharp = sharp_fs(adapter.get_info().device_type == wgpu::DeviceType::Cpu);
        Ok(Self::build(
            device,
            queue,
            config,
            Some(surface),
            None,
            sharp,
        ))
    }

    /// A renderer with no window: it draws into a texture of its own, `width` by
    /// `height`, with exactly the pipelines, shaders and format a window's
    /// renderer would use, and presents nothing.
    ///
    /// This is what `--bench` times the game's drawing with, and what it reads
    /// frames back from to compare them pixel for pixel. `render` works as it does
    /// for a window, minus the swapchain; [`Renderer::finish`] then waits for the
    /// GPU, which a presenting surface would otherwise have paced.
    pub fn offscreen(width: u32, height: u32) -> Result<Self, String> {
        Self::offscreen_with(width, height, None)
    }

    /// [`Renderer::offscreen`], drawing middle scales with the shader named,
    /// or the one this adapter would be given when `None`.
    fn offscreen_with(
        width: u32,
        height: u32,
        sharp: Option<&'static str>,
    ) -> Result<Self, String> {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("no suitable GPU adapter: {e}"))?;
        log::info!("GPU: {:?}", adapter.get_info());
        // The card's own time per frame, where it can say.
        let timestamps = adapter.features() & wgpu::Features::TIMESTAMP_QUERY;
        if timestamps.is_empty() {
            log::info!("this adapter cannot time its own work: no card time per frame");
        }
        let (device, queue) = Self::device(&adapter, timestamps)?;
        // The first non-sRGB format a Windows surface offers, which is the one
        // `new` picks there: the pipelines blend in it, so it must be the same.
        let format = wgpu::TextureFormat::Bgra8Unorm;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 1,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d {
                width: config.width,
                height: config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: config.usage,
            view_formats: &[],
        });
        let sharp = sharp
            .unwrap_or_else(|| sharp_fs(adapter.get_info().device_type == wgpu::DeviceType::Cpu));
        Ok(Self::build(
            device,
            queue,
            config,
            None,
            Some(target),
            sharp,
        ))
    }

    fn device(
        adapter: &wgpu::Adapter,
        features: wgpu::Features,
    ) -> Result<(wgpu::Device, wgpu::Queue), String> {
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("oss-client"),
            required_features: features,
            required_limits:
                wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .map_err(|e| e.to_string())
    }

    /// The pipelines and buffers, the same for a window and for [`Renderer::offscreen`].
    fn build(
        device: wgpu::Device,
        queue: wgpu::Queue,
        config: wgpu::SurfaceConfiguration,
        surface: Option<wgpu::Surface<'static>>,
        offscreen: Option<wgpu::Texture>,
        sharp: &'static str,
    ) -> Self {
        let format = config.format;
        let present_mode = config.present_mode;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sprite.wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("sprite.wgsl").into()),
        });

        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("globals"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("texture"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let globals_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("globals"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals_buf.as_entire_binding(),
            }],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nearest"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let linear = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let sprite_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sprite"),
            bind_group_layouts: &[Some(&globals_layout), Some(&texture_layout)],
            immediate_size: 0,
        });
        let star_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stars"),
            bind_group_layouts: &[Some(&globals_layout)],
            immediate_size: 0,
        });
        let target = [Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        })];
        let sprite_attrs = wgpu::vertex_attr_array![0 => Float32x4, 1 => Float32x4, 2 => Float32x4];
        let sprite_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("sprite"),
            layout: Some(&sprite_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Sprite>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &sprite_attrs,
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some(sprite_fs()),
                compilation_options: Default::default(),
                targets: &target,
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let middle_pipeline = |entry: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(entry),
                layout: Some(&sprite_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_sharp"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Sprite>() as u64,
                        step_mode: wgpu::VertexStepMode::Instance,
                        attributes: &sprite_attrs,
                    })],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &target,
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        let sharp_pipeline = middle_pipeline(sharp);
        let four_pipeline = middle_pipeline("fs_sharp");
        let star_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("stars"),
            layout: Some(&star_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fullscreen"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_stars"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let pass_timer = offscreen
            .as_ref()
            .and_then(|_| PassTimer::new(&device, &queue));
        let vbuf_capacity = 4 * 1024;
        let vbuf = Self::make_vbuf(&device, vbuf_capacity);
        let belt = wgpu::util::StagingBelt::new(device.clone(), BELT_CHUNK);

        Self {
            surface,
            target: offscreen,
            device,
            queue,
            config,
            sprite_pipeline,
            sharp_pipeline,
            four_pipeline,
            sharp_fs: sharp,
            star_pipeline,
            nearest_only: nearest_only(),
            globals_buf,
            globals_bg,
            texture_layout,
            sampler,
            linear,
            textures: Slots::default(),
            vbuf,
            vbuf_capacity,
            belt,
            sprites: Vec::new(),
            batches: Vec::new(),
            present_mode,
            capture: None,
            in_flight: InFlight::new(MAX_FRAMES_IN_FLIGHT),
            perf: Perf::from_env(),
            skip_stars: flag("OSS_GFX_NO_STARS"),
            quad_px: 0,
            uploaded: 0,
            last_submission: None,
            fed: None,
            pass_timer,
            saving: Vec::new(),
        }
    }

    fn make_vbuf(device: &wgpu::Device, sprites: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sprites"),
            size: (sprites * std::mem::size_of::<Sprite>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// Surface size in physical pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 || forced_size().is_some() {
            return;
        }
        let Some(surface) = &self.surface else {
            return;
        };
        self.config.width = width;
        self.config.height = height;
        surface.configure(&self.device, &self.config);
    }

    /// How the middle scales draw, from the settings (see
    /// [`crate::config::MiddleScales`]). `OSS_GFX_FILTER=nearest` in the
    /// environment still makes it nearest whatever the settings say.
    pub fn set_middle_scales(&mut self, look: crate::config::MiddleScales) {
        self.nearest_only = look == crate::config::MiddleScales::Nearest || nearest_only();
    }

    /// How middle scales are being drawn, in words, for a log line:
    /// `nearest`, or `sharp` and the shader that does it.
    pub fn middle_scales_said(&self) -> String {
        if self.nearest_only {
            "nearest".into()
        } else {
            format!("sharp, by {}", self.sharp_fs)
        }
    }

    /// Keeps a hash, from now on, of everything this renderer hands the card:
    /// every texture made, freed and uploaded, with its pixels as sent, and for
    /// every frame its globals, its sprites, and each draw's texture, range and
    /// shader. Two runs whose hashes agree gave the card the same work in the
    /// same order, so with the same shaders they drew the same pictures: on
    /// any card, and for every frame rather than the ones saved. `--bench-shots`
    /// turns it on, to show that a change to the game's own code leaves the
    /// card's input as it was.
    pub fn watch_input(&mut self) {
        self.fed.get_or_insert(0xcbf2_9ce4_8422_2325);
    }

    /// The hash [`Renderer::watch_input`] keeps, if it was asked for.
    pub fn input_hash(&self) -> Option<u64> {
        self.fed
    }

    /// Uploads an RGBA8 texture and returns its handle.
    pub fn create_texture(&mut self, width: u32, height: u32, rgba: &[u8]) -> TextureId {
        let t = self.make_texture(width, height);
        let id = self.textures.insert(t);
        feed(
            &mut self.fed,
            &[
                b"new",
                words([id.slot, id.generation, width, height]).as_flattened(),
            ],
        );
        self.update_texture(id, rgba);
        id
    }

    /// Drops a texture's GPU memory and frees its slot for reuse. Handles to it stop
    /// drawing anything; the arena change that freed them drops them in the same
    /// breath.
    pub fn free_texture(&mut self, id: TextureId) {
        if self.textures.free(id) {
            feed(
                &mut self.fed,
                &[b"free", words([id.slot, id.generation]).as_flattened()],
            );
        }
    }

    /// Replaces a texture with a new one of a different size, keeping its handle.
    pub fn recreate_texture(&mut self, id: TextureId, width: u32, height: u32, rgba: &[u8]) {
        let t = self.make_texture(width, height);
        if self.textures.replace(id, t) {
            feed(
                &mut self.fed,
                &[
                    b"resized",
                    words([id.slot, id.generation, width, height]).as_flattened(),
                ],
            );
            self.update_texture(id, rgba);
        }
    }

    fn gpu(&self, id: TextureId) -> Option<&GpuTexture> {
        self.textures.get(id)
    }

    fn make_texture(&self, width: u32, height: u32) -> GpuTexture {
        log::debug!(
            "texture {width}x{height} ({} KB)",
            width * height * 4 / 1024
        );
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.linear),
                },
            ],
        });
        GpuTexture {
            texture,
            bind_group,
            width,
            height,
            partly_clear: false,
        }
    }

    /// Replaces a texture's contents (same size).
    pub fn update_texture(&mut self, id: TextureId, rgba: &[u8]) {
        let Some(t) = self.gpu(id) else {
            return;
        };
        if rgba.len() != (t.width * t.height * 4) as usize {
            log::warn!("texture update with wrong size ignored");
            return;
        }
        let (strays, partly) = survey(rgba);
        let rgba = clear_is_black(rgba, strays);
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(t.width * 4),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: t.width,
                height: t.height,
                depth_or_array_layers: 1,
            },
        );
        self.uploaded += rgba.len() as u64;
        feed(
            &mut self.fed,
            &[
                b"whole",
                words([id.slot, id.generation, u32::from(partly)]).as_flattened(),
                &rgba,
            ],
        );
        if let Some(t) = self.textures.get_mut(id) {
            t.partly_clear = partly;
        }
    }

    /// Replaces one rectangle of a texture, `rect` as (x, y, w, h) in texels,
    /// from `rgba`: the whole texture's pixels, `width` texels to a row, of
    /// which only that rectangle is sent. A rectangle that does not fit in the
    /// texture, or pixels too short to hold it, are ignored.
    pub fn update_texture_rect(
        &mut self,
        id: TextureId,
        rgba: &[u8],
        width: u32,
        (x, y, w, h): (u32, u32, u32, u32),
    ) {
        let Some(t) = self.gpu(id) else {
            return;
        };
        let fits = w > 0
            && h > 0
            && width == t.width
            && x.checked_add(w).is_some_and(|r| r <= t.width)
            && y.checked_add(h).is_some_and(|b| b <= t.height)
            && rgba.len() >= (t.width * t.height * 4) as usize;
        if !fits {
            log::warn!("texture rectangle update out of bounds ignored");
            return;
        }
        // The rectangle's rows; sent from where they are unless a clear
        // texel in them holds a colour (see `clear_is_black`), when the
        // rectangle alone is copied out and put right.
        let rows = (y..y + h).map(|row| {
            let at = ((row * width + x) * 4) as usize;
            &rgba[at..at + (w * 4) as usize]
        });
        let (strays, partly) = rows.clone().fold((false, false), |(s, p), line| {
            let (ls, lp) = survey(line);
            (s || ls, p || lp)
        });
        let fixed: Option<Vec<u8>> = strays.then(|| {
            rows.flat_map(|line| clear_is_black(line, true).into_owned())
                .collect()
        });
        let (data, offset, stride) = match &fixed {
            Some(packed) => (packed.as_slice(), 0, w * 4),
            None => (rgba, u64::from(y * width + x) * 4, width * 4),
        };
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &t.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            data,
            wgpu::TexelCopyBufferLayout {
                offset,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.uploaded += u64::from(w * h * 4);
        if self.fed.is_some() {
            feed(
                &mut self.fed,
                &[
                    b"part",
                    words([id.slot, id.generation, x, y, w, h, u32::from(partly)]).as_flattened(),
                ],
            );
            // The rows as they were sent, whichever of the two forms that was.
            for row in 0..h {
                let at = match &fixed {
                    Some(_) => (row * w * 4) as usize,
                    None => offset as usize + (row * stride) as usize,
                };
                feed(&mut self.fed, &[&data[at..at + (w * 4) as usize]]);
            }
        }
        if partly && let Some(t) = self.textures.get_mut(id) {
            t.partly_clear = true;
        }
    }

    /// Queues a quad at physical-pixel rectangle (x, y, w, h) showing `region` of
    /// `texture`, tinted by `color` (multiplied).
    ///
    /// `middle` says the picture it belongs to is drawn at a middle scale, such
    /// as 1.5: only then may a quad blend its texels (see `between_texels`). At
    /// a whole scale every quad reads the nearest texel, as it always has,
    /// whatever size it is stretched to -- the big radar, for one, is not a
    /// whole multiple of its texture at any scale.
    #[allow(clippy::too_many_arguments)]
    pub fn quad(
        &mut self,
        texture: TextureId,
        region: Region,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
        middle: bool,
    ) {
        // A rectangle wholly off the target covers no pixel centre and so draws
        // nothing: leaving it out is the same picture. Written so that NaN, which
        // fails every comparison, is queued as before.
        let (x0, x1) = if w < 0.0 { (x + w, x) } else { (x, x + w) };
        let (y0, y1) = if h < 0.0 { (y + h, y) } else { (y, y + h) };
        let (sw, sh) = (self.config.width as f32, self.config.height as f32);
        if x1 <= 0.0 || y1 <= 0.0 || x0 >= sw || y0 >= sh {
            return;
        }
        let Some(t) = self.gpu(texture) else {
            return;
        };
        let (tw, th) = (t.width as f32, t.height as f32);
        let u0 = region.x as f32 / tw;
        let v0 = region.y as f32 / th;
        let u1 = (region.x + region.w) as f32 / tw;
        let v1 = (region.y + region.h) as f32 / th;
        let sharp = middle
            && !self.nearest_only
            && (between_texels(w, region.w) || between_texels(h, region.h));
        // The edges are the sums the six corners were once made of, so the card
        // is given the same numbers for them.
        let start = self.sprites.len() as u32;
        self.sprites.push(Sprite {
            rect: [x, y, x + w, y + h],
            uv: [u0, v0, u1, v1],
            color,
        });
        self.quad_px += (w.max(0.0) * h.max(0.0)) as u64;
        match self.batches.last_mut() {
            Some(b) if b.texture == texture && b.sharp == sharp && b.start + b.count == start => {
                b.count += 1
            }
            _ => self.batches.push(Batch {
                texture,
                start,
                count: 1,
                sharp,
            }),
        }
    }

    /// Draws everything queued since the last frame, over a starfield (or black).
    pub fn render(&mut self, stars: Option<StarParams>, time: f32) -> Result<(), FrameError> {
        self.perf.begin();
        // Nothing past here is worth doing while the GPU is this far behind: the
        // frame could not be shown, and building it would only add to what is
        // already waiting. See [`MAX_FRAMES_IN_FLIGHT`].
        if !self.wait_for_room() {
            log::debug!("frame dropped ({} still unfinished)", self.in_flight.len());
            self.perf.end(Stage::Wait);
            self.perf.skipped();
            self.clear_queue();
            return Err(FrameError::Skip);
        }
        self.perf.end(Stage::Wait);
        let (frame, texture) = match (&self.surface, &self.target) {
            (Some(surface), _) => match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(f) => {
                    let t = f.texture.clone();
                    (Some(f), t)
                }
                wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                    surface.configure(&self.device, &self.config);
                    let t = f.texture.clone();
                    (Some(f), t)
                }
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    log::debug!("frame skipped (timeout/occluded)");
                    self.perf.end(Stage::Acquire);
                    self.perf.skipped();
                    self.clear_queue();
                    return Err(FrameError::Skip);
                }
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    log::debug!("frame skipped (surface outdated/lost)");
                    surface.configure(&self.device, &self.config);
                    self.perf.end(Stage::Acquire);
                    self.perf.skipped();
                    self.clear_queue();
                    return Err(FrameError::Skip);
                }
                other => {
                    self.clear_queue();
                    return Err(FrameError::Fatal(format!("surface error: {other:?}")));
                }
            },
            (None, Some(target)) => (None, target.clone()),
            (None, None) => {
                self.clear_queue();
                return Err(FrameError::Fatal("nothing to draw into".into()));
            }
        };
        self.perf.end(Stage::Acquire);

        let globals = Globals {
            screen: [self.config.width as f32, self.config.height as f32],
            camera: stars.map(|s| s.camera).unwrap_or([0.0, 0.0]),
            scale: stars.map(|s| s.scale).unwrap_or(1.0),
            time,
            _pad: [0.0; 2],
        };
        if self.sprites.len() > self.vbuf_capacity {
            self.vbuf_capacity = self.sprites.len().next_power_of_two();
            self.vbuf = Self::make_vbuf(&self.device, self.vbuf_capacity);
        }
        // The globals and the sprites go to their buffers as copies at the
        // head of the frame's own commands, from staging buffers that are
        // kept from frame to frame: see [`BELT_CHUNK`].
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        for (buffer, bytes) in [
            (&self.globals_buf, bytemuck::bytes_of(&globals)),
            (&self.vbuf, bytemuck::cast_slice(&self.sprites)),
        ] {
            if let Some(size) = wgpu::BufferSize::new(bytes.len() as u64) {
                self.belt
                    .write_buffer(&mut encoder, buffer, 0, size)
                    .copy_from_slice(bytes);
            }
        }
        self.belt.finish();
        feed(
            &mut self.fed,
            &[
                b"frame",
                bytemuck::bytes_of(&globals),
                bytemuck::cast_slice(&self.sprites),
            ],
        );

        self.perf.end(Stage::Write);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut drawn = 0u32;
        let stars_drawn;
        // A copy, carried through the pass and put back after it.
        let mut fed = self.fed;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("main"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: self.pass_timer.as_ref().map(|t| {
                    wgpu::RenderPassTimestampWrites {
                        query_set: &t.set,
                        beginning_of_pass_write_index: Some(0),
                        end_of_pass_write_index: Some(1),
                    }
                }),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.globals_bg, &[]);
            let starred = stars.is_some() && !self.skip_stars;
            feed(
                &mut fed,
                &[
                    words([self.config.width, self.config.height, u32::from(starred)])
                        .as_flattened(),
                ],
            );
            if starred {
                pass.set_pipeline(&self.star_pipeline);
                pass.draw(0..3, 0..1);
            }
            if !self.batches.is_empty() {
                let stride = std::mem::size_of::<Sprite>() as u64;
                // 0 nearest, 1 the adapter's middle-scale shader, 2 four reads.
                let mut set = None;
                for b in &self.batches {
                    if let Some(t) = self.gpu(b.texture) {
                        let which = match (b.sharp, t.partly_clear) {
                            (false, _) => 0,
                            (true, false) => 1,
                            (true, true) => 2,
                        };
                        if set != Some(which) {
                            set = Some(which);
                            pass.set_pipeline(match which {
                                0 => &self.sprite_pipeline,
                                1 => &self.sharp_pipeline,
                                _ => &self.four_pipeline,
                            });
                        }
                        pass.set_bind_group(1, &t.bind_group, &[]);
                        // The batch's own slice of the buffer, drawn from instance
                        // 0, rather than a first instance other than 0, which not
                        // every backend can take.
                        let from = u64::from(b.start) * stride;
                        let to = from + u64::from(b.count) * stride;
                        pass.set_vertex_buffer(0, self.vbuf.slice(from..to));
                        pass.draw(0..6, 0..b.count);
                        drawn += 1;
                        let texture = [b.texture.slot, b.texture.generation];
                        feed(
                            &mut fed,
                            &[words([texture[0], texture[1], b.start, b.count, which])
                                .as_flattened()],
                        );
                    }
                }
            }
            stars_drawn = starred;
        }
        self.fed = fed;
        if let Some(t) = self.pass_timer.as_mut() {
            encoder.resolve_query_set(&t.set, 0..2, &t.resolved, 0);
            encoder.copy_buffer_to_buffer(&t.resolved, 0, &t.read, 0, t.read.size());
            t.pending = true;
        }
        let readback = self.capture.take().and_then(|path| {
            if !self.config.usage.contains(wgpu::TextureUsages::COPY_SRC) {
                log::warn!("screen capture unsupported on this surface");
                return None;
            }
            let (w, h) = (self.config.width, self.config.height);
            let row = (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("capture"),
                size: row as u64 * h as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(row),
                        rows_per_image: None,
                    },
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
            Some((path, buffer, row))
        });
        self.perf.end(Stage::Encode);
        let submission = self.queue.submit([encoder.finish()]);
        // Asks for this frame's staging buffers back once the card has
        // finished with them.
        self.belt.recall();
        self.in_flight.push(submission.clone());
        self.last_submission = Some(submission);
        self.perf.end(Stage::Submit);
        if let Some((path, buffer, row)) = readback {
            self.save_capture(&path, &buffer, row);
            self.perf.begin();
        }
        if let Some(frame) = frame {
            self.queue.present(frame);
        }
        self.perf.end(Stage::Present);
        if self.perf.on() {
            self.perf.work(FrameWork {
                sprites: self.sprites.len() as u32,
                draws: drawn,
                pixels: FrameWork::size(self.config.width, self.config.height),
                quad_px: self.quad_px,
                stars: stars_drawn,
                uploaded: self.uploaded,
            });
        }
        self.uploaded = 0;
        self.clear_queue();
        Ok(())
    }

    /// Whether the GPU is far enough ahead to be handed another frame, waiting up
    /// to [`FRAME_WAIT`] for the oldest one out if it is not.
    ///
    /// This is what paces the client when the surface does not. A surface that can
    /// present paces it already -- `get_current_texture` holds the client there
    /// until the swapchain has a buffer free -- and then this never waits, because
    /// the frame it asks about finished long ago: 3 to 7 microseconds a frame,
    /// measured against a 60 ms frame. A surface that cannot present holds the
    /// client nowhere, and then this is the only thing that does.
    fn wait_for_room(&mut self) -> bool {
        let Self {
            device, in_flight, ..
        } = self;
        in_flight.room_for_another(|oldest| {
            device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(oldest.clone()),
                    timeout: Some(FRAME_WAIT),
                })
                .is_ok()
        })
    }

    /// Waits until the GPU has finished the last frame handed to it, and
    /// records how long that took as [`Stage::Gpu`].
    ///
    /// For [`Renderer::offscreen`], which has no swapchain to pace it: called
    /// after each `render`, the wait is the part of the GPU's work on that frame
    /// that the CPU did not overlap with, which is all of it once the CPU has
    /// nothing else to do.
    pub fn finish(&mut self) {
        self.perf.begin();
        if let Some(last) = self.last_submission.take() {
            let wait = wgpu::PollType::Wait {
                submission_index: Some(last),
                timeout: Some(std::time::Duration::from_secs(10)),
            };
            if let Err(e) = self.device.poll(wait) {
                log::warn!("waiting for the GPU: {e}");
            }
        }
        self.perf.end(Stage::Gpu);
        if let Some(took) = self.pass_timer.as_mut().and_then(|t| t.read(&self.device)) {
            self.perf.record(Stage::Card, took);
        }
    }

    fn save_capture(&mut self, path: &std::path::Path, buffer: &wgpu::Buffer, row: u32) {
        let (w, h) = (self.config.width, self.config.height);
        buffer.map_async(wgpu::MapMode::Read, .., |_| {});
        // Never hang the game on a capture (e.g. if the display is asleep).
        let wait = wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(2)),
        };
        if let Err(e) = self.device.poll(wait) {
            log::warn!("capture failed: {e}");
            return;
        }
        let data = match buffer.get_mapped_range(..) {
            Ok(d) => d,
            Err(e) => {
                log::warn!("capture failed: {e:?}");
                return;
            }
        };
        let bgra = matches!(
            self.config.format,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
        );
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h as usize {
            let line = &data[y * row as usize..y * row as usize + w as usize * 4];
            for px in line.as_chunks::<4>().0 {
                let [a, b, c, _] = *px;
                rgba.extend_from_slice(&if bgra { [c, b, a, 255] } else { [a, b, c, 255] });
            }
        }
        drop(data);
        // The picture is copied out; compressing it, hashing it and writing the
        // file, a tenth of a second at 1920x1080, happen away from the game.
        self.saving.retain(|save| !save.is_finished());
        // The picture goes to the thread once it has started, so that without
        // one it is still here to save as before.
        let (give, take) = std::sync::mpsc::channel::<Vec<u8>>();
        let at = path.to_path_buf();
        let save = move || {
            if let Ok(rgba) = take.recv() {
                write_screenshot(&at, w, h, &rgba);
            }
        };
        match std::thread::Builder::new()
            .name("screenshot".into())
            .spawn(save)
        {
            Ok(handle) => {
                let _ = give.send(rgba);
                self.saving.push(handle);
            }
            Err(_) => write_screenshot(path, w, h, &rgba),
        }
    }

    /// The frame-timing probe, for the stages measured outside this module.
    pub fn perf(&mut self) -> &mut Perf {
        &mut self.perf
    }

    fn clear_queue(&mut self) {
        self.sprites.clear();
        self.batches.clear();
        self.quad_px = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hash logged with a saved frame is FNV-1a, as it has been, and the
    /// card-input hash is the same hash carried on from part to part: over
    /// "ab" and then "c", "" and "d" it is the hash of "abcd". Left off, it
    /// stays off.
    #[test]
    fn the_card_input_hash_carries_on_from_part_to_part() {
        assert_eq!(
            pixel_hash(b"a"),
            0xaf63_dc4c_8601_ec8c,
            "FNV-1a's own vector"
        );
        let mut fed = Some(pixel_hash(b"ab"));
        feed(&mut fed, &[b"c", b"", b"d"]);
        assert_eq!(fed, Some(pixel_hash(b"abcd")));
        let mut off = None;
        feed(&mut off, &[b"x"]);
        assert_eq!(off, None);
        assert_eq!(
            words([1, 0x0403_0201]).as_flattened(),
            [1, 0, 0, 0, 1, 2, 3, 4]
        );
    }

    /// The quick survey of an upload answers as the plain questions do: for
    /// one texel of every opacity, with and without a colour; for either kind
    /// of texel alone at each place in a long run of plain ones, across the
    /// blocks it is read in; with both kinds, in either order, which is where
    /// it stops reading; and for no texels at all.
    #[test]
    fn the_survey_of_an_upload_is_the_plain_one() {
        let plain = |rgba: &[u8]| {
            let texels = rgba.as_chunks::<4>().0;
            (texels.iter().any(stray), texels.iter().any(partly_clear))
        };
        for opacity in 0..=255u8 {
            for colour in [[0, 0, 0], [0, 0, 1], [0, 1, 0], [1, 0, 0], [255, 255, 255]] {
                let px = [colour[0], colour[1], colour[2], opacity];
                assert_eq!(survey(&px), plain(&px), "{px:?}");
            }
        }
        assert_eq!(survey(&[]), (false, false));
        let opaque = [9, 9, 9, 255];
        let clear = [0, 0, 0, 0];
        let stray_one = [0, 7, 0, 0];
        let partly_one = [7, 7, 7, 128];
        let run: Vec<u8> = (0..9000)
            .flat_map(|i| if i % 2 == 0 { opaque } else { clear })
            .collect();
        assert_eq!(survey(&run), (false, false));
        for at in [0, 1, 4095, 4096, 4097, 8191, 8192, 8999] {
            for (odd, wanted) in [(stray_one, (true, false)), (partly_one, (false, true))] {
                let mut rgba = run.clone();
                rgba[at * 4..at * 4 + 4].copy_from_slice(&odd);
                assert_eq!(survey(&rgba), wanted, "texel {at}");
                assert_eq!(survey(&rgba), plain(&rgba), "texel {at}");
            }
        }
        for (first, second) in [(stray_one, partly_one), (partly_one, stray_one)] {
            let mut rgba = run.clone();
            rgba[40..44].copy_from_slice(&first);
            rgba[8500 * 4..8500 * 4 + 4].copy_from_slice(&second);
            assert_eq!(survey(&rgba), (true, true));
        }
    }

    /// The frame that would not stop.
    ///
    /// The surface had always done the refusing, so nothing in the client did.
    /// Point it at a surface that can never present -- a CPU adapter with no
    /// desktop to present to, which is what the machine this was found on
    /// becomes when its session has no display -- and `get_current_texture`
    /// stops holding the client back. It then submitted frames at 1,000 to
    /// 3,700 a second against a renderer finishing 18 of them, and every
    /// unfinished frame kept its command buffer, its staging memory and about
    /// eight GPU handles alive: 14,342 frames outstanding and a 3 GB working
    /// set 13 seconds in, 9.7 GB by 40 s, with nothing anywhere to stop it.
    ///
    /// What follows is that rule with the GPU taken out of it: a renderer that
    /// never finishes anything is offered ten thousand frames and must be given
    /// three.
    #[test]
    fn a_gpu_that_finishes_nothing_is_never_given_more_than_the_bound() {
        let mut out = InFlight::new(MAX_FRAMES_IN_FLIGHT);
        let mut built = 0;
        for frame in 0..10_000u32 {
            if out.room_for_another(|_| false) {
                out.push(frame);
                built += 1;
            }
        }
        assert_eq!(
            built, MAX_FRAMES_IN_FLIGHT,
            "every frame after the bound must be dropped, not queued"
        );
        assert_eq!(
            out.len(),
            MAX_FRAMES_IN_FLIGHT,
            "and nothing may accumulate: this is the whole fault"
        );
    }

    /// The bound must not cost anything when the GPU is keeping up, which is
    /// every ordinary run. It is only asked about a frame once the queue is
    /// full, and the answer then is always yes.
    #[test]
    fn a_gpu_that_keeps_up_is_never_held_back() {
        let mut out = InFlight::new(MAX_FRAMES_IN_FLIGHT);
        let mut asked = 0;
        for frame in 0..1_000u32 {
            let room = out.room_for_another(|_| {
                asked += 1;
                true
            });
            assert!(room, "frame {frame} refused by a GPU that is keeping up");
            out.push(frame);
        }
        assert_eq!(
            asked,
            1_000 - MAX_FRAMES_IN_FLIGHT,
            "the GPU is only asked once there is a full queue to ask about"
        );
        assert_eq!(out.len(), MAX_FRAMES_IN_FLIGHT);
    }

    /// Falling behind is not a one-way door: a renderer that catches up is given
    /// frames again, one for one, never a backlog in a burst.
    #[test]
    fn a_gpu_that_catches_up_is_given_frames_again_one_at_a_time() {
        let mut out = InFlight::new(MAX_FRAMES_IN_FLIGHT);
        for frame in 0..MAX_FRAMES_IN_FLIGHT as u32 {
            assert!(out.room_for_another(|_| false));
            out.push(frame);
        }
        assert!(
            !out.room_for_another(|_| false),
            "full, and nothing has come back"
        );

        assert!(out.room_for_another(|_| true), "the oldest frame came back");
        out.push(99);
        assert_eq!(out.len(), MAX_FRAMES_IN_FLIGHT, "one went out, one went in");
        assert!(
            !out.room_for_another(|_| false),
            "and the next frame asks again from scratch"
        );
    }

    /// Submissions finish in order, so the oldest frame is the one that can be
    /// done and the only one worth waiting on. Waiting on a later one would say
    /// the queue is stuck while the frame in front of it had long since landed.
    #[test]
    fn the_frame_waited_on_is_the_oldest_one() {
        let mut out = InFlight::new(MAX_FRAMES_IN_FLIGHT);
        for frame in [10u32, 11, 12] {
            assert!(out.room_for_another(|_| false));
            out.push(frame);
        }
        let mut waited_on = None;
        assert!(out.room_for_another(|frame| {
            waited_on = Some(*frame);
            true
        }));
        assert_eq!(waited_on, Some(10), "the oldest frame, not the newest");
    }

    /// The reason [`TextureId`] carries a generation at all. An arena change frees
    /// every texture the old arena uploaded and the next arena's textures are handed
    /// the same slots; a handle that outlived the free must read as empty rather than
    /// as whatever took its place. Nothing on screen can show this — a stale handle
    /// that wrongly resolved would draw a plausible-looking wrong image — so it is
    /// checked here, where the slot table is free of wgpu.
    #[test]
    fn a_handle_kept_past_a_free_never_reads_the_slot_that_replaced_it() {
        let mut slots = Slots::<&str>::default();
        let ships = slots.insert("old arena's ships");
        let banner = slots.insert("old arena's banner");
        assert_eq!(slots.get(ships), Some(&"old arena's ships"));

        // The arena changes: everything it uploaded goes.
        assert!(slots.free(ships));
        assert!(slots.free(banner));
        assert_eq!(slots.get(ships), None, "freed, so it reads as empty");

        // The new arena's textures land in the same slots, newest free first.
        let new_banner = slots.insert("new arena's banner");
        let new_ships = slots.insert("new arena's ships");
        assert_eq!(new_banner.slot, banner.slot, "the slot really is reused");
        assert_eq!(new_ships.slot, ships.slot);

        // The point of the whole exercise.
        assert_eq!(slots.get(ships), None, "stale handle, reused slot");
        assert_eq!(slots.get(banner), None);
        assert_eq!(slots.get(new_ships), Some(&"new arena's ships"));
        assert_eq!(slots.get(new_banner), Some(&"new arena's banner"));
    }

    #[test]
    fn a_stale_handle_cannot_free_or_overwrite_the_slot_that_replaced_it() {
        let mut slots = Slots::<u32>::default();
        let old = slots.insert(1);
        assert!(slots.free(old));
        let new = slots.insert(2);
        assert_eq!(new.slot, old.slot);

        assert!(
            !slots.free(old),
            "a stale handle must not free the new value"
        );
        assert_eq!(slots.get(new), Some(&2), "which is still there");
        assert!(!slots.replace(old, 3), "nor overwrite it");
        assert_eq!(slots.get(new), Some(&2));

        // Double-freeing a live handle is refused too, so the slot is not queued twice.
        assert!(slots.free(new));
        assert!(!slots.free(new));
        assert_eq!(slots.free.len(), 1, "the slot is queued for reuse once");
    }

    #[test]
    fn replace_keeps_the_handle_and_an_unknown_slot_is_refused() {
        let mut slots = Slots::<u32>::default();
        let id = slots.insert(7);
        assert!(slots.replace(id, 8));
        assert_eq!(slots.get(id), Some(&8), "the handle still points at it");

        let never_filled = TextureId::for_test(99);
        assert_eq!(slots.get(never_filled), None);
        assert!(!slots.free(never_filled));
        assert!(!slots.replace(never_filled, 1));
    }
}
