//! The sprite pass drawn offscreen and read back, at whole and middle scales.
//!
//! These need a GPU adapter, which a software one counts as. Where there is none
//! at all they say so and pass: they are about what the card draws, and a
//! machine with no card has nothing to say about that.

use super::*;

/// One renderer at a time in this process. With several made at once, on the
/// software adapter Windows offers without a card, the test process died of an
/// access violation; one at a time, it never has. So they take turns.
static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// An offscreen renderer, holding the turn until it goes. Fields drop in
/// order, so the renderer is gone before the turn is given up.
struct Turn {
    r: Renderer,
    _turn: std::sync::MutexGuard<'static, ()>,
}

impl std::ops::Deref for Turn {
    type Target = Renderer;
    fn deref(&self) -> &Renderer {
        &self.r
    }
}

impl std::ops::DerefMut for Turn {
    fn deref_mut(&mut self) -> &mut Renderer {
        &mut self.r
    }
}

/// The two middle-scale shaders: each test of a middle scale holds for both,
/// whichever this machine's adapter would be given.
const SHARP: [&str; 2] = ["fs_sharp", "fs_sharp_one"];

/// An offscreen renderer `w` by `h`, or `None`, said aloud, where there is no
/// adapter to make one with.
fn renderer(w: u32, h: u32) -> Option<Turn> {
    renderer_with(w, h, None)
}

/// [`renderer`], drawing middle scales with the shader named.
fn renderer_with(w: u32, h: u32, sharp: Option<&'static str>) -> Option<Turn> {
    // A test that failed while it held the turn leaves nothing to put right.
    let turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    match Renderer::offscreen_with(w, h, sharp) {
        Ok(r) => Some(Turn { r, _turn: turn }),
        Err(e) => {
            eprintln!("skipped: no GPU adapter here ({e})");
            None
        }
    }
}

/// Renders what is queued over black and reads the frame back as RGBA rows.
fn frame(r: &mut Renderer) -> Vec<u8> {
    r.render(None, 0.0).expect("an offscreen frame");
    let (w, h) = (r.config.width, r.config.height);
    let row =
        (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = r.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test readback"),
        size: u64::from(row) * u64::from(h),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let target = r.target.as_ref().expect("an offscreen target");
    let mut encoder = r
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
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
    r.queue.submit([encoder.finish()]);
    buffer.map_async(wgpu::MapMode::Read, .., |_| {});
    r.device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(60)),
        })
        .expect("the readback");
    let data = buffer.get_mapped_range(..).expect("the mapped readback");
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h as usize {
        let line = &data[y * row as usize..y * row as usize + w as usize * 4];
        for px in line.as_chunks::<4>().0 {
            // The offscreen target is BGRA.
            let [b, g, red, a] = *px;
            rgba.extend_from_slice(&[red, g, b, a]);
        }
    }
    rgba
}

/// A texture `n` texels wide and one high: one white texel in every three, the
/// rest black, all opaque. Black on both sides of every white texel means the
/// light found around a white texel's place on the screen is that texel's
/// alone, so it measures how much of the screen each texel was given.
fn stripes(n: u32) -> Vec<u8> {
    (0..n)
        .flat_map(|i| if i % 3 == 0 { [255; 4] } else { [0, 0, 0, 255] })
        .collect()
}

/// How many screen pixels' worth of light each white texel of [`stripes`]
/// came out as, drawn `k` screen pixels to the texel from x = 0, read along
/// row 0 of `rgba` (`w` wide).
fn coverage(rgba: &[u8], w: u32, n: u32, k: f32) -> Vec<f32> {
    let red = |x: i64| -> f32 {
        if x < 0 || x >= i64::from(w) {
            0.0
        } else {
            f32::from(rgba[x as usize * 4]) / 255.0
        }
    };
    (0..n)
        .step_by(3)
        .map(|i| {
            let from = (i as f32 * k).floor() as i64 - 1;
            let to = ((i + 1) as f32 * k).ceil() as i64 + 1;
            (from..to).map(red).sum()
        })
        .collect()
}

/// Draws [`stripes`] at `k` screen pixels to the texel, in a picture at a
/// middle scale or not, with the middle-scale shader named, and measures it.
fn stripe_coverage(k: f32, middle: bool, sharp: &'static str) -> Option<Vec<f32>> {
    let n = 48;
    let w = (n as f32 * k).ceil() as u32 + 4;
    let mut r = renderer_with(w, 4, Some(sharp))?;
    let t = r.create_texture(n, 1, &stripes(n));
    let region = Region {
        x: 0,
        y: 0,
        w: n,
        h: 1,
    };
    r.quad(t, region, 0.0, 0.0, n as f32 * k, 4.0, [1.0; 4], middle);
    let rgba = frame(&mut r);
    Some(coverage(&rgba, w, n, k))
}

/// At a middle scale every texel is given the same width of screen.
///
/// Read with the nearest texel, as every quad once was, the texels of a 1.5
/// stripe came out 1, 2, 1, 2 ... pixels wide, at 1.25 as 1, 1, 2, 1 and at
/// 1.75 as 2, 2, 2, 1: which is the raggedness the eye sees in a wall or a
/// line of text. Now each is 1.5 (1.25, 1.75) pixels of light, to within the
/// rounding of eight-bit colour. Run with `--nocapture` to see the numbers.
#[test]
fn every_texel_gets_the_same_share_of_the_screen_at_a_middle_scale() {
    for sharp in SHARP {
        for k in [1.25_f32, 1.5, 1.75, 2.5] {
            let Some(cov) = stripe_coverage(k, true, sharp) else {
                return;
            };
            let shown: Vec<String> = cov.iter().map(|c| format!("{c:.2}")).collect();
            eprintln!(
                "{sharp}, scale {k}: screen pixels per texel {}",
                shown.join(" ")
            );
            for (i, c) in cov.iter().enumerate() {
                assert!(
                    (c - k).abs() < 0.02,
                    "{sharp}, scale {k}: white texel {} came out {c} pixels wide",
                    i * 3
                );
            }
        }
    }
}

/// A picture at a whole scale never blends, even where a quad in it is
/// stretched to a size that is not a whole multiple of its texels, as the big
/// radar is: that quad reads the nearest texel exactly as it always did, one
/// whole pixel or two to each texel.
///
/// Stretched by 1.4, because there no pixel's centre falls on the edge between
/// two texels: it is always at least a fourteenth of a texel away. At 1.5 every
/// third one falls exactly there, as near to one texel as to the other, and
/// which of the two it reads is down to the last bit of the card's arithmetic:
/// a Mac's went the other way.
#[test]
fn a_whole_scale_picture_never_blends_a_stretched_quad() {
    let k = 1.4_f32;
    for sharp in SHARP {
        let Some(cov) = stripe_coverage(k, false, sharp) else {
            return;
        };
        for (i, c) in cov.iter().enumerate() {
            let texel = i * 3;
            let want = (0..100)
                .filter(|x| ((*x as f32 + 0.5) / k) as usize == texel)
                .count() as f32;
            assert_eq!(*c, want, "white texel {texel} came out {c} pixels wide");
        }
    }
}

/// A texture of `w` by `h` texels in colours made up from their position,
/// some of them wholly clear.
fn patchwork(w: u32, h: u32) -> Vec<u8> {
    (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            let v = x.wrapping_mul(73) ^ y.wrapping_mul(151);
            if v % 5 == 0 {
                [0, 0, 0, 0]
            } else {
                [
                    (v * 37) as u8,
                    (v * 11 + 40) as u8,
                    (x * 29 + y * 7) as u8,
                    255,
                ]
            }
        })
        .collect()
}

/// At a whole scale the picture is exactly the nearest texel's, pixel for
/// pixel: not one quad goes through the middle-scale shader.
///
/// The expected picture is worked out here, not read from the card: pixel
/// (x, y) of a quad drawn at `k` pixels to the texel from (x0, y0) is texel
/// ((x - x0) / k, (y - y0) / k), and a clear texel leaves the black behind it.
#[test]
fn a_whole_scale_draws_every_texel_exactly_as_the_nearest_read() {
    let (tw, th) = (13, 7);
    let tex = patchwork(tw, th);
    for k in 1..=3u32 {
        let (x0, y0) = (3, 2);
        let (w, h) = (tw * k + 8, th * k + 6);
        let Some(mut r) = renderer(w, h) else {
            return;
        };
        let t = r.create_texture(tw, th, &tex);
        let region = Region {
            x: 0,
            y: 0,
            w: tw,
            h: th,
        };
        let (qw, qh) = ((tw * k) as f32, (th * k) as f32);
        // Whether the picture around it is at a middle scale or not, a quad
        // drawn a whole number of pixels to the texel reads the nearest one.
        r.quad(
            t,
            region,
            x0 as f32,
            y0 as f32,
            qw,
            qh,
            [1.0; 4],
            k % 2 == 0,
        );
        assert!(
            r.batches.iter().all(|b| !b.sharp),
            "scale {k}: a whole ratio never takes the middle-scale shader"
        );
        let got = frame(&mut r);
        for y in 0..h {
            for x in 0..w {
                let inside = (x0..x0 + tw * k).contains(&x) && (y0..y0 + th * k).contains(&y);
                let want = if inside {
                    let (tx, ty) = ((x - x0) / k, (y - y0) / k);
                    let i = ((ty * tw + tx) * 4) as usize;
                    if tex[i + 3] == 0 {
                        [0, 0, 0, 255]
                    } else {
                        [tex[i], tex[i + 1], tex[i + 2], 255]
                    }
                } else {
                    [0, 0, 0, 255]
                };
                let i = ((y * w + x) * 4) as usize;
                assert_eq!(
                    got[i..i + 4],
                    want,
                    "scale {k}: pixel ({x}, {y}) is not the nearest texel's"
                );
            }
        }
    }
}

/// A sprite's clear texels add no colour where they meet its opaque ones, so
/// a white sprite on white stays white all the way to its edges: a clear
/// texel's colour does not seep in as a fringe. Clear black, as keyed art has
/// it, and clear blue, as an image with its own transparency may.
#[test]
fn a_clear_texel_leaves_no_fringe_at_a_middle_scale() {
    for sharp in SHARP {
        for clear in [[0; 4], [0, 0, 255, 0]] {
            no_fringe(sharp, clear);
        }
    }
}

fn no_fringe(sharp: &'static str, clear: [u8; 4]) {
    // White, clear, white, clear ... one row.
    let n = 8;
    let tex: Vec<u8> = (0..n)
        .flat_map(|i| if i % 2 == 0 { [255; 4] } else { clear })
        .collect();
    let Some(mut r) = renderer_with(16, 4, Some(sharp)) else {
        return;
    };
    let t = r.create_texture(n, 1, &tex);
    let white = r.create_texture(1, 1, &[255; 4]);
    let one = Region {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    };
    r.quad(white, one, 0.0, 0.0, 16.0, 4.0, [1.0; 4], true);
    let region = Region {
        x: 0,
        y: 0,
        w: n,
        h: 1,
    };
    r.quad(t, region, 0.0, 0.0, n as f32 * 1.5, 4.0, [1.0; 4], true);
    assert!(r.batches.last().is_some_and(|b| b.sharp));
    let got = frame(&mut r);
    for x in 0..12 {
        let i = x * 4;
        assert_eq!(
            got[i..i + 3],
            [255, 255, 255],
            "{sharp}, clear {clear:?}: pixel {x} tinted"
        );
    }
}

/// A texel only partly clear keeps its own colour and clearness at a middle
/// scale, inside and at its edges: grey at half opacity over black is the
/// same picture drawn sharp as drawn nearest, since every texel is alike.
#[test]
fn a_partly_clear_texel_keeps_its_colour_at_a_middle_scale() {
    let tex = [128u8; 4 * 8 * 4];
    let region = Region {
        x: 0,
        y: 0,
        w: 8,
        h: 4,
    };
    let mut want = None;
    for (middle, sharp) in [(false, SHARP[0]), (true, SHARP[0]), (true, SHARP[1])] {
        let Some(mut r) = renderer_with(16, 8, Some(sharp)) else {
            return;
        };
        let t = r.create_texture(8, 4, &tex);
        r.quad(t, region, 1.0, 1.0, 12.0, 6.0, [1.0; 4], middle);
        let got = frame(&mut r);
        match &want {
            None => want = Some(got),
            Some(w) => {
                for (i, (g, w)) in got.chunks(4).zip(w.chunks(4)).enumerate() {
                    let off = (0..3).map(|c| g[c].abs_diff(w[c])).max().unwrap_or(0);
                    assert!(
                        off <= 1,
                        "{sharp}: pixel {} is {g:?}, drawn nearest {w:?}",
                        i
                    );
                }
            }
        }
    }
}

/// A quad blends only within its own region of the texture: the texels beside
/// it in the atlas, which belong to another sprite, never show at its edges.
#[test]
fn a_middle_scale_never_reads_outside_the_quads_region() {
    for sharp in SHARP {
        inside_the_region(sharp);
    }
}

fn inside_the_region(sharp: &'static str) {
    // A 4x4 white region in the middle of a red 8x8 sheet.
    let tex: Vec<u8> = (0..64)
        .flat_map(|i| {
            let (x, y) = (i % 8, i / 8);
            if (2..6).contains(&x) && (2..6).contains(&y) {
                [255; 4]
            } else {
                [255, 0, 0, 255]
            }
        })
        .collect();
    let Some(mut r) = renderer_with(12, 12, Some(sharp)) else {
        return;
    };
    let t = r.create_texture(8, 8, &tex);
    let region = Region {
        x: 2,
        y: 2,
        w: 4,
        h: 4,
    };
    // Not on a whole pixel either, so the edge pixels are part covered.
    r.quad(t, region, 0.5, 0.5, 6.0, 6.0, [1.0; 4], true);
    let got = frame(&mut r);
    for px in got.chunks(4) {
        assert_eq!(
            px[1], px[0],
            "{sharp}: red from outside the region showed: {px:?}"
        );
    }
}

/// `middle_scales = nearest` in the settings draws a middle scale the old
/// way: no quad takes a middle-scale shader, and `sharp` puts it back.
#[test]
fn the_nearest_setting_turns_the_middle_scale_shader_off() {
    let Some(mut r) = renderer(32, 4) else {
        return;
    };
    let t = r.create_texture(16, 1, &stripes(16));
    let region = Region {
        x: 0,
        y: 0,
        w: 16,
        h: 1,
    };
    r.set_middle_scales(crate::config::MiddleScales::Nearest);
    r.quad(t, region, 0.0, 0.0, 24.0, 4.0, [1.0; 4], true);
    assert!(r.batches.iter().all(|b| !b.sharp), "nearest");
    r.clear_queue();
    r.set_middle_scales(crate::config::MiddleScales::Sharp);
    r.quad(t, region, 0.0, 0.0, 24.0, 4.0, [1.0; 4], true);
    assert!(r.batches.iter().all(|b| b.sharp), "sharp");
}

/// The selector, without a card: which quads take the middle-scale shader.
#[test]
fn only_a_quad_between_whole_scales_takes_the_middle_scale_shader() {
    assert!(!between_texels(16.0, 16), "scale 1");
    assert!(!between_texels(32.0, 16), "scale 2");
    assert!(!between_texels(-48.0, 16), "scale 3, drawn flipped");
    assert!(!between_texels(37.0, 1), "one texel stretched any width");
    assert!(!between_texels(8.0, 16), "shrunk");
    assert!(!between_texels(12.0, 16), "shrunk, not by a whole factor");
    assert!(!between_texels(10.0, 0), "no texels");
    assert!(!between_texels(f32::NAN, 16));
    assert!(!between_texels(f32::INFINITY, 16));
    assert!(between_texels(24.0, 16), "scale 1.5");
    assert!(between_texels(20.0, 16), "scale 1.25");
    assert!(between_texels(-12.0, 8), "scale 1.5, flipped");
    assert!(between_texels(40.0, 16), "scale 2.5");
}

/// How many staging buffers the belt holds, in all its lists.
fn staging_buffers(r: &Renderer) -> usize {
    let said = format!("{:?}", r.belt);
    ["active_chunks: ", "closed_chunks: ", "free_chunks: "]
        .iter()
        .map(|name| {
            let rest = &said[said.find(name).expect("the belt's lists") + name.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<usize>().expect("a count")
        })
        .sum()
}

/// A window never waits for the card after a frame, as `--bench` does: it goes
/// straight on to the next. Drawn that way, three hundred frames one after
/// another, each frame's sprites still reach the card as that frame's own --
/// the last frame shows its own square where it put it and nothing of the
/// frames before -- and the staging buffers they travel in go round rather than
/// pile up: there are never more of them than frames the card may have at once,
/// and one being filled.
#[test]
fn frames_drawn_without_waiting_reuse_their_staging_buffers() {
    let Some(mut r) = renderer(64, 8) else {
        return;
    };
    let t = r.create_texture(1, 1, &[255; 4]);
    let texel = Region {
        x: 0,
        y: 0,
        w: 1,
        h: 1,
    };
    let mut most = 0;
    for i in 0..300u32 {
        // A square that moves along the row, and a different number of
        // sprites from frame to frame.
        for _ in 0..=i % 7 {
            r.quad(t, texel, (i % 56) as f32, 0.0, 8.0, 8.0, [1.0; 4], false);
        }
        match r.render(None, 0.0) {
            Ok(()) | Err(FrameError::Skip) => {}
            Err(FrameError::Fatal(e)) => panic!("frame {i}: {e}"),
        }
        most = most.max(staging_buffers(&r));
    }
    assert!(
        most <= MAX_FRAMES_IN_FLIGHT + 1,
        "{most} staging buffers for {MAX_FRAMES_IN_FLIGHT} frames in flight"
    );
    r.quad(t, texel, 40.0, 0.0, 8.0, 8.0, [1.0; 4], false);
    let rgba = frame(&mut r);
    for x in 0..64usize {
        let lit = rgba[x * 4] == 255;
        assert_eq!(lit, (40..48).contains(&x), "pixel {x} of the last frame");
    }
}
