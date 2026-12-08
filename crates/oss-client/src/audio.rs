//! Minimal sound mixer on cpal: one-shot effects plus a few channels, each holding
//! one sound that loops or plays once.
//!
//! Sounds are decoded once, mixed down to mono and resampled to the device rate at
//! load time. The audio callback owns all voices and receives commands over a channel,
//! so it never blocks on the game thread.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use oss_assets::{AssetDirs, Sound};

/// Most simultaneous one-shot voices; the oldest is dropped beyond this.
const MAX_VOICES: usize = 48;
/// Channels: one sound each, looping or played once, which a new one replaces.
pub const LOOP_CHANNELS: usize = 6;
/// The engine's idle hum.
pub const HUM_CHANNEL: usize = 0;
/// The engine under ordinary thrust (`rev`).
pub const REV_CHANNEL: usize = 1;
/// The engine under afterburner (`thrust`).
pub const THRUST_CHANNEL: usize = 2;
/// A rocket's burn (`rocket2`).
pub const ROCKET_CHANNEL: usize = 3;
/// The zone's music: the flag game's loop and the chat codes that play it.
pub const MUSIC_CHANNEL: usize = 4;
/// A chat message's sound: a new one cuts the last one off.
pub const CHAT_CHANNEL: usize = 5;

type Samples = Arc<[f32]>;

enum Command {
    Play {
        samples: Samples,
        gain: f32,
        pan: f32,
    },
    Loop {
        channel: usize,
        samples: Option<Samples>,
        gain: f32,
        looping: bool,
    },
    Volume(f32),
}

struct Voice {
    samples: Samples,
    pos: usize,
    gain: f32,
    pan: f32,
}

#[derive(Default)]
struct LoopVoice {
    samples: Option<Samples>,
    pos: usize,
    gain: f32,
    /// Plays over and over; otherwise once, and the channel then falls silent.
    looping: bool,
}

struct Mixer {
    rx: Receiver<Command>,
    voices: Vec<Voice>,
    loops: [LoopVoice; LOOP_CHANNELS],
    volume: f32,
}

impl Mixer {
    fn drain(&mut self) {
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                Command::Play { samples, gain, pan } => {
                    if self.voices.len() >= MAX_VOICES {
                        self.voices.remove(0);
                    }
                    self.voices.push(Voice {
                        samples,
                        pos: 0,
                        gain,
                        pan,
                    });
                }
                Command::Volume(v) => self.volume = v,
                Command::Loop {
                    channel,
                    samples,
                    gain,
                    looping,
                } => {
                    if let Some(l) = self.loops.get_mut(channel) {
                        let same = match (&l.samples, &samples) {
                            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                            _ => false,
                        };
                        // The original's sound buffers: one already looping is left
                        // to run, whether asked to loop again or to play once; any
                        // other start begins the sound again.
                        if same && l.looping {
                            continue;
                        }
                        l.pos = 0;
                        l.samples = samples;
                        l.gain = gain;
                        l.looping = looping;
                    }
                }
            }
        }
    }

    fn fill<T: SizedSample + FromSample<f32>>(&mut self, out: &mut [T], channels: usize) {
        self.drain();
        let channels = channels.max(1);
        for frame in out.chunks_mut(channels) {
            let (mut l, mut r) = (0.0f32, 0.0f32);
            for v in &mut self.voices {
                if let Some(&s) = v.samples.get(v.pos) {
                    let s = s * v.gain;
                    l += s * (1.0 - v.pan.max(0.0));
                    r += s * (1.0 + v.pan.min(0.0));
                    v.pos += 1;
                }
            }
            for lp in &mut self.loops {
                if let Some(samples) = &lp.samples
                    && !samples.is_empty()
                {
                    let s = samples[lp.pos % samples.len()] * lp.gain;
                    l += s;
                    r += s;
                    lp.pos += 1;
                    if lp.pos >= samples.len() {
                        if lp.looping {
                            lp.pos = 0;
                        } else {
                            lp.samples = None;
                        }
                    }
                }
            }
            // Soft clip so many overlapping sounds don't wrap or crackle.
            let (l, r) = ((l * self.volume).tanh(), (r * self.volume).tanh());
            if channels == 1 {
                frame[0] = T::from_sample((l + r) * 0.5);
            } else {
                frame[0] = T::from_sample(l);
                frame[1] = T::from_sample(r);
                for s in frame.iter_mut().skip(2) {
                    *s = T::from_sample(0.0);
                }
            }
        }
        self.voices.retain(|v| v.pos < v.samples.len());
    }
}

pub struct Audio {
    _stream: cpal::Stream,
    tx: Sender<Command>,
    sounds: Sounds,
}

/// The sounds loaded so far, ready for the device: each read from the install
/// once, by name, and one that could not be read remembered as silent.
struct Sounds {
    rate: u32,
    dir: AssetDirs,
    cache: HashMap<String, Option<Samples>>,
}

impl Sounds {
    /// A sound read from the install and made ready for the device.
    fn read(&self, name: &str) -> Result<Samples, oss_assets::AssetError> {
        let sound = self.dir.load_sound(name)?;
        Ok(to_mono_resampled(&sound, self.rate))
    }

    /// Remembers what reading `name` gave, saying so if it gave nothing.
    fn keep(
        &mut self,
        name: &str,
        read: Result<Samples, oss_assets::AssetError>,
    ) -> Option<Samples> {
        let loaded = match read {
            Ok(samples) => Some(samples),
            Err(e) => {
                log::warn!("{e}");
                None
            }
        };
        self.cache.insert(name.to_string(), loaded.clone());
        loaded
    }

    fn get(&mut self, name: &str) -> Option<Samples> {
        if let Some(s) = self.cache.get(name) {
            return s.clone();
        }
        let read = self.read(name);
        self.keep(name, read)
    }

    /// Loads sounds ahead of time so the first play doesn't hitch.
    ///
    /// On the way into an arena that is every sound the game has, some
    /// eighty files to read and stretch to the device's rate, and no sound
    /// depends on another: the ones not yet loaded are read several at a
    /// time on a few threads. Each is the samples it would have been, and
    /// they are remembered, and a missing one reported, in the order given.
    fn preload(&mut self, names: &[&str]) {
        let mut fresh: Vec<&str> = Vec::new();
        for name in names {
            if !self.cache.contains_key(*name) && !fresh.contains(name) {
                fresh.push(name);
            }
        }
        let read = crate::parallel::each(fresh.len(), |i| self.read(fresh[i]));
        for (name, read) in fresh.iter().zip(read) {
            self.keep(name, read);
        }
    }
}

impl Audio {
    /// Opens the default output device. Returns `None` (with a log line) when there is
    /// no usable audio device, so the game runs silently.
    pub fn new(dir: &AssetDirs, volume: u32) -> Option<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device().or_else(|| {
            log::warn!("no audio output device; sound disabled");
            None
        })?;
        let supported = device
            .default_output_config()
            .map_err(|e| log::warn!("audio: {e}; sound disabled"))
            .ok()?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let rate = config.sample_rate;
        let channels = config.channels as usize;
        let (tx, rx) = channel();
        let mixer = Mixer {
            rx,
            voices: Vec::new(),
            loops: Default::default(),
            volume: volume.min(100) as f32 / 100.0,
        };
        let stream = match format {
            cpal::SampleFormat::F32 => build::<f32>(&device, config, mixer, channels),
            cpal::SampleFormat::I16 => build::<i16>(&device, config, mixer, channels),
            cpal::SampleFormat::I32 => build::<i32>(&device, config, mixer, channels),
            cpal::SampleFormat::U16 => build::<u16>(&device, config, mixer, channels),
            other => {
                log::warn!("audio: unsupported sample format {other}; sound disabled");
                return None;
            }
        }?;
        if let Err(e) = stream.play() {
            log::warn!("audio: {e}; sound disabled");
            return None;
        }
        log::info!("audio: {rate} Hz, {channels} channels, {format}");
        Some(Self {
            _stream: stream,
            tx,
            sounds: Sounds {
                rate,
                dir: dir.clone(),
                cache: HashMap::new(),
            },
        })
    }

    fn samples(&mut self, name: &str) -> Option<Samples> {
        self.sounds.get(name)
    }

    /// Loads sounds ahead of time so the first play doesn't hitch.
    pub fn preload(&mut self, names: &[&str]) {
        self.sounds.preload(names);
    }

    /// Plays a sound once. `pan` is -1 (left) to 1 (right).
    pub fn play(&mut self, name: &str, gain: f32, pan: f32) {
        if gain <= 0.01 {
            return;
        }
        if let Some(samples) = self.samples(name) {
            let _ = self.tx.send(Command::Play {
                samples,
                gain,
                pan: pan.clamp(-1.0, 1.0),
            });
        }
    }

    /// Master volume, 0-100.
    pub fn set_volume(&mut self, volume: u32) {
        let _ = self
            .tx
            .send(Command::Volume(volume.min(100) as f32 / 100.0));
    }

    /// Sets (or clears, with `None`) a looping channel. A channel already looping
    /// `name` runs on undisturbed.
    pub fn set_loop(&mut self, channel: usize, name: Option<&str>, gain: f32) {
        self.set_channel(channel, name, gain, true);
    }

    /// Plays `name` once on `channel`, cutting off what it held, unless the channel
    /// is already looping that very sound, which runs on.
    pub fn play_on(&mut self, channel: usize, name: &str, gain: f32) {
        self.set_channel(channel, Some(name), gain, false);
    }

    fn set_channel(&mut self, channel: usize, name: Option<&str>, gain: f32, looping: bool) {
        let samples = name.and_then(|n| self.samples(n));
        let _ = self.tx.send(Command::Loop {
            channel,
            samples,
            gain,
            looping,
        });
    }
}

fn build<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut mixer: Mixer,
    channels: usize,
) -> Option<cpal::Stream> {
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| mixer.fill(data, channels),
            |e| log::warn!("audio stream: {e}"),
            None,
        )
        .map_err(|e| log::warn!("audio: {e}; sound disabled"))
        .ok()
}

/// Mixes to mono f32 and linearly resamples to `rate`.
pub fn to_mono_resampled(snd: &Sound, rate: u32) -> Samples {
    let ch = snd.channels.max(1) as usize;
    let mono: Vec<f32> = snd
        .samples
        .chunks(ch)
        .map(|f| f.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / ch as f32)
        .collect();
    if snd.sample_rate == rate || mono.len() < 2 || rate == 0 {
        return mono.into();
    }
    let step = snd.sample_rate as f64 / rate as f64;
    let out_len = ((mono.len() - 1) as f64 / step).floor() as usize + 1;
    // Every sound the game has goes through here on the way into an arena,
    // some millions of samples, so two things are spared each one. The place
    // in the sound is never negative, so cutting its fraction off is the same
    // whole number as rounding it down, without asking the system's maths
    // library for it. And the samples are made where they will be kept,
    // rather than in a buffer that is then copied there.
    (0..out_len)
        .map(|i| {
            let p = i as f64 * step;
            let i0 = p as usize;
            let i1 = (i0 + 1).min(mono.len() - 1);
            let t = (p - i0 as f64) as f32;
            mono[i0] * (1.0 - t) + mono[i1] * t
        })
        .collect()
}

/// [`to_mono_resampled`] as it was first written, a sample at a time: what a
/// test holds the quicker one to, sample for sample.
#[cfg(test)]
fn to_mono_resampled_plainly(snd: &Sound, rate: u32) -> Samples {
    let ch = snd.channels.max(1) as usize;
    let mono: Vec<f32> = snd
        .samples
        .chunks(ch)
        .map(|f| f.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / ch as f32)
        .collect();
    if snd.sample_rate == rate || mono.len() < 2 || rate == 0 {
        return mono.into();
    }
    let step = snd.sample_rate as f64 / rate as f64;
    let out_len = ((mono.len() - 1) as f64 / step).floor() as usize + 1;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let p = i as f64 * step;
        let i0 = p.floor() as usize;
        let i1 = (i0 + 1).min(mono.len() - 1);
        let t = (p - i0 as f64) as f32;
        out.push(mono[i0] * (1.0 - t) + mono[i1] * t);
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_length_and_endpoints() {
        let snd = Sound {
            sample_rate: 11025,
            channels: 1,
            samples: vec![0, 16384, 32767, 0],
        };
        let out = to_mono_resampled(&snd, 44100);
        assert_eq!(out.len(), 13);
        assert_eq!(out[0], 0.0);
        assert!((out[4] - 0.5).abs() < 1e-3);
        let stereo = Sound {
            sample_rate: 8000,
            channels: 2,
            samples: vec![32767, -32767, 16384, 16384],
        };
        let out = to_mono_resampled(&stereo, 8000);
        assert_eq!(out.len(), 2);
        assert!(out[0].abs() < 1e-3 && (out[1] - 0.5).abs() < 1e-3);
    }

    /// The sounds that ship with the game, for a device at `rate`.
    fn classic(rate: u32) -> Sounds {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/classic");
        Sounds {
            rate,
            dir: AssetDirs::from_roots(vec![dir]),
            cache: HashMap::new(),
        }
    }

    /// Loaded ahead several at a time, every sound is sample for sample the
    /// one loaded by itself when first played; one there is no file for is
    /// silent either way, a name given twice is read once, and one loaded
    /// already is left alone.
    #[test]
    fn sounds_loaded_ahead_are_the_sounds_loaded_one_by_one() {
        let bongs: Vec<String> = (1..=32).map(|n| format!("bong{n}")).collect();
        let mut names = vec![
            "gun1",
            "no such sound",
            "bomb3",
            "thrust",
            "gun1",
            "victoryl",
        ];
        names.extend(bongs.iter().map(String::as_str));
        for rate in [48_000, 44_100, 22_050] {
            let mut ahead = classic(rate);
            // Played before the rest are loaded, as the menu's sounds are.
            let first = ahead.get("bomb3").unwrap();
            ahead.preload(&names);
            let mut one_by_one = classic(rate);
            assert_eq!(
                ahead.cache.len(),
                names.len() - 1,
                "one name is there twice"
            );
            for name in &names {
                let (a, b) = (ahead.cache[*name].clone(), one_by_one.get(name));
                assert_eq!(a.is_some(), b.is_some(), "{name} at {rate}");
                assert_eq!(a.is_some(), *name != "no such sound", "{name} at {rate}");
                if let (Some(a), Some(b)) = (a, b) {
                    assert!(!a.is_empty(), "{name} at {rate}");
                    let bits = |s: &Samples| s.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
                    assert!(bits(&a) == bits(&b), "{name} at {rate} differs");
                }
            }
            assert!(
                Arc::ptr_eq(&first, ahead.cache["bomb3"].as_ref().unwrap()),
                "a sound already loaded is not loaded again"
            );
        }
    }

    /// Sounds that ship, short and long, stretched or squeezed to the rates
    /// a device is likely to have and one it is not, are sample for sample
    /// what the plain version makes of them; and so are made-up sounds of
    /// awkward lengths, in one channel and in two, at many more rates.
    #[test]
    fn resampling_is_the_plain_resampling_sample_for_sample() {
        let bits = |s: &Samples| s.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        let rates = [
            48_000, 44_100, 96_000, 192_000, 22_050, 11_025, 8_000, 7_919, 1, 0,
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/classic");
        let dir = AssetDirs::from_roots(vec![dir]);
        let mut seen = 0usize;
        for name in ["gun1", "bomb3", "thrust", "hum", "alarm", "bong1", "bong17"] {
            let sound = dir.load_sound(name).unwrap();
            for rate in [48_000, 44_100, 22_050, 7_919] {
                let (quick, plain) = (
                    to_mono_resampled(&sound, rate),
                    to_mono_resampled_plainly(&sound, rate),
                );
                assert!(bits(&quick) == bits(&plain), "{name} at {rate}");
                seen += quick.len();
            }
        }
        assert!(seen > 100_000, "the shipped sounds were read: {seen}");
        // Invented: every length from none to a few dozen, both channel
        // counts, a source rate above and below the device's.
        for len in 0..40usize {
            for channels in [1u16, 2] {
                for sample_rate in [4_000u32, 8_000, 11_025, 22_050, 44_100, 48_000] {
                    let sound = Sound {
                        sample_rate,
                        channels,
                        samples: (0..len)
                            .map(|i| (i * 7919 % 65_536) as u16 as i16)
                            .collect(),
                    };
                    for rate in rates {
                        let (quick, plain) = (
                            to_mono_resampled(&sound, rate),
                            to_mono_resampled_plainly(&sound, rate),
                        );
                        assert!(
                            bits(&quick) == bits(&plain),
                            "{len} samples, {channels} channels, {sample_rate} to {rate}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mixer_plays_and_finishes() {
        let (tx, rx) = channel();
        let mut m = Mixer {
            rx,
            voices: Vec::new(),
            loops: Default::default(),
            volume: 1.0,
        };
        tx.send(Command::Play {
            samples: vec![0.5; 4].into(),
            gain: 1.0,
            pan: 0.0,
        })
        .unwrap();
        let mut out = [0.0f32; 12];
        m.fill(&mut out, 2);
        assert!(out[0] > 0.4 && out[1] > 0.4);
        assert_eq!(out[8], 0.0);
        assert!(m.voices.is_empty());
    }

    #[test]
    fn a_loop_set_again_keeps_its_place_and_one_cleared_first_starts_over() {
        let (tx, rx) = channel();
        let mut m = Mixer {
            rx,
            voices: Vec::new(),
            loops: Default::default(),
            volume: 1.0,
        };
        let samples: Samples = vec![0.25; 8].into();
        let set = |s: Option<&Samples>, looping: bool| {
            tx.send(Command::Loop {
                channel: 2,
                samples: s.cloned(),
                gain: 1.0,
                looping,
            })
            .unwrap()
        };
        set(Some(&samples), true);
        let mut out = [0.0f32; 6];
        m.fill(&mut out, 2);
        assert_eq!(m.loops[2].pos, 3);
        // The same sound again, as the engine loops are every frame: no rewind.
        set(Some(&samples), true);
        m.drain();
        assert_eq!(m.loops[2].pos, 3);
        // Asked to play once while it loops: it loops on, as the original's does.
        set(Some(&samples), false);
        m.drain();
        assert!(m.loops[2].looping && m.loops[2].pos == 3);
        // Cleared and set in one go, as the flag game's music restarts.
        set(None, true);
        set(Some(&samples), true);
        m.drain();
        assert_eq!(m.loops[2].pos, 0);
        // Played once on a cleared channel, it runs to its end and the channel
        // falls silent.
        set(None, false);
        set(Some(&samples), false);
        let mut out = [0.0f32; 18];
        m.fill(&mut out, 2);
        assert!(m.loops[2].samples.is_none());
        assert_eq!(out[16], 0.0);
    }
}
