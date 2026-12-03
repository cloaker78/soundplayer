//! Real-time playback state shared between the control side (GUI, hotkey
//! thread, loader) and the PipeWire RT callbacks.
//!
//! The control side publishes the current [`Voice`] through an `ArcSwapOption`
//! and plain atomics; the RT side never locks, never allocates and never
//! blocks. Two independent consumers read the same voice:
//!
//! * `Speakers`: the stream that WirePlumber routes to your headphones.
//! * `Mic`: the stream we link into the virtual microphone node.
//!
//! Each consumer keeps its own cursor, so the two outputs can live in different
//! PipeWire clock domains (different drivers) without any cross-thread sync.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use arc_swap::ArcSwapOption;
use serde::{Deserialize, Serialize};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// Short fade applied when a sound is interrupted/stopped (avoids clicks): 4 ms.
const FADE_FRAMES: u32 = SAMPLE_RATE / 250;
/// One-pole smoothing coefficient for gain changes (~5 ms time constant).
const GAIN_SMOOTH: f32 = 1.0 / (0.005 * SAMPLE_RATE as f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OutputMode {
    /// Play on headphones/speakers *and* inject into the virtual mic (default).
    #[default]
    SpeakersAndMic,
    SpeakersOnly,
    MicOnly,
}

impl OutputMode {
    pub const ALL: [OutputMode; 3] = [Self::SpeakersAndMic, Self::SpeakersOnly, Self::MicOnly];

    fn to_u8(self) -> u8 {
        match self {
            Self::SpeakersAndMic => 0,
            Self::SpeakersOnly => 1,
            Self::MicOnly => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::SpeakersOnly,
            2 => Self::MicOnly,
            _ => Self::SpeakersAndMic,
        }
    }

    pub fn speakers(self) -> bool {
        matches!(self, Self::SpeakersAndMic | Self::SpeakersOnly)
    }

    pub fn mic(self) -> bool {
        matches!(self, Self::SpeakersAndMic | Self::MicOnly)
    }
}

/// Fully decoded audio: interleaved stereo f32 at [`SAMPLE_RATE`].
pub struct Clip {
    pub samples: Vec<f32>,
}

impl Clip {
    pub fn frames(&self) -> usize {
        self.samples.len() / CHANNELS
    }

    pub fn bytes(&self) -> usize {
        self.samples.len() * std::mem::size_of::<f32>()
    }

    pub fn duration_ms(&self) -> u64 {
        self.frames() as u64 * 1000 / SAMPLE_RATE as u64
    }
}

pub struct Voice {
    pub serial: u64,
    pub sound_id: u64,
    pub clip: Arc<Clip>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consumer {
    Speakers = 0,
    Mic = 1,
}

#[derive(Default)]
struct ConsumerStatus {
    serial: AtomicU64,
    pos: AtomicU64,
}

/// Snapshot for the UI.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaybackState {
    pub sound_id: Option<u64>,
    pub pos_frames: u64,
    pub total_frames: u64,
    pub paused: bool,
}

impl PlaybackState {
    /// A voice is loaded and has not run off its end yet.
    pub fn active(&self) -> bool {
        self.sound_id.is_some() && self.pos_frames < self.total_frames
    }

    pub fn playing(&self) -> bool {
        self.active() && !self.paused
    }

    pub fn fraction(&self) -> f32 {
        if self.total_frames == 0 {
            0.0
        } else {
            (self.pos_frames as f64 / self.total_frames as f64).clamp(0.0, 1.0) as f32
        }
    }
}

pub struct Engine {
    voice: ArcSwapOption<Voice>,
    next_serial: AtomicU64,
    paused: AtomicBool,
    volume: AtomicU32,
    mode: AtomicU8,
    seek_seq: AtomicU64,
    seek_frame: AtomicU64,
    status: [ConsumerStatus; 2],
}

impl Engine {
    pub fn new(volume: f32, mode: OutputMode) -> Self {
        Self {
            voice: ArcSwapOption::empty(),
            next_serial: AtomicU64::new(1),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(volume.clamp(0.0, 1.0).to_bits()),
            mode: AtomicU8::new(mode.to_u8()),
            seek_seq: AtomicU64::new(0),
            seek_frame: AtomicU64::new(0),
            status: Default::default(),
        }
    }

    // ---- control side -------------------------------------------------------

    /// Start `clip` immediately, interrupting whatever is playing.
    pub fn start(&self, sound_id: u64, clip: Arc<Clip>) {
        let serial = self.next_serial.fetch_add(1, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.voice.store(Some(Arc::new(Voice { serial, sound_id, clip })));
    }

    pub fn stop(&self) {
        self.voice.store(None);
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// Seek the current voice to `fraction` (0..=1) of its length.
    pub fn seek(&self, fraction: f32) {
        if let Some(v) = self.voice.load().as_ref() {
            let frame = (v.clip.frames() as f64 * fraction.clamp(0.0, 1.0) as f64) as u64;
            self.seek_frame.store(frame, Ordering::Relaxed);
            self.seek_seq.fetch_add(1, Ordering::Release);
        }
    }

    pub fn set_volume(&self, v: f32) {
        self.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_mode(&self, m: OutputMode) {
        self.mode.store(m.to_u8(), Ordering::Relaxed);
    }

    pub fn mode(&self) -> OutputMode {
        OutputMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    pub fn state(&self) -> PlaybackState {
        let guard = self.voice.load();
        let Some(v) = guard.as_ref() else {
            return PlaybackState::default();
        };
        let mode = self.mode();
        let mut pos = 0u64;
        for (i, st) in self.status.iter().enumerate() {
            let relevant = if i == Consumer::Speakers as usize { mode.speakers() } else { mode.mic() };
            if relevant && st.serial.load(Ordering::Acquire) == v.serial {
                pos = pos.max(st.pos.load(Ordering::Relaxed));
            }
        }
        PlaybackState {
            sound_id: Some(v.sound_id),
            pos_frames: pos,
            total_frames: v.clip.frames() as u64,
            paused: self.paused.load(Ordering::Relaxed),
        }
    }

    /// Fresh render state for a (re)created stream that continues the current
    /// voice where this consumer left off, instead of restarting it.
    pub fn render_state(&self, which: Consumer) -> RenderState {
        let mut st = RenderState::new(which);
        if let Some(v) = self.voice.load_full() {
            let status = &self.status[which as usize];
            if status.serial.load(Ordering::Acquire) == v.serial {
                st.pos = status.pos.load(Ordering::Relaxed) as usize;
                st.seek_seq = self.seek_seq.load(Ordering::Acquire);
                st.cur = Some(v);
            }
        }
        st
    }

    // ---- RT side ------------------------------------------------------------

    /// Fill `out` (interleaved stereo f32) for one consumer. Lock-free, no
    /// allocation. Called from the PipeWire data thread.
    pub fn render(&self, st: &mut RenderState, out: &mut [f32]) {
        let guard = self.voice.load();
        let cur_gen = st.cur.as_ref().map(|v| v.serial);
        let new_gen = guard.as_ref().map(|v| v.serial);
        if cur_gen != new_gen {
            // Interrupted or stopped: fade the old voice out instead of cutting it.
            if let Some(old) = st.cur.take()
                && st.pos < old.clip.frames()
                && st.pause_gain > 0.001
            {
                st.fade = Some((old, st.pos, FADE_FRAMES));
            }
            st.cur = (*guard).clone();
            st.pos = 0;
            st.seek_seq = self.seek_seq.load(Ordering::Acquire);
            st.pause_gain = 1.0;
        }
        drop(guard);

        let seek_seq = self.seek_seq.load(Ordering::Acquire);
        if seek_seq != st.seek_seq {
            st.seek_seq = seek_seq;
            if let Some(v) = &st.cur {
                st.pos = (self.seek_frame.load(Ordering::Relaxed) as usize).min(v.clip.frames());
            }
        }

        let mode = self.mode();
        let enabled = match st.which {
            Consumer::Speakers => mode.speakers(),
            Consumer::Mic => mode.mic(),
        };
        let vol = f32::from_bits(self.volume.load(Ordering::Relaxed));
        // Cubic taper: the slider feels linear in loudness, 100% = unity gain.
        let target_gain = if enabled { vol * vol * vol } else { 0.0 };
        let paused = self.paused.load(Ordering::Relaxed);
        let target_pause = if paused { 0.0 } else { 1.0 };

        let samples = st.cur.as_ref().map(|v| &v.clip.samples[..]);
        let frames = samples.map_or(0, |s| s.len() / CHANNELS);

        for frame in out.as_chunks_mut::<CHANNELS>().0 {
            st.gain += (target_gain - st.gain) * GAIN_SMOOTH;
            st.pause_gain += (target_pause - st.pause_gain) * GAIN_SMOOTH;

            let (mut l, mut r) = (0.0f32, 0.0f32);
            // Keep advancing while a pause is still fading out.
            let advancing = !paused || st.pause_gain > 0.001;
            if let Some(s) = samples
                && advancing
                && st.pos < frames
            {
                let i = st.pos * CHANNELS;
                l = s[i] * st.pause_gain;
                r = s[i + 1] * st.pause_gain;
                st.pos += 1;
            }
            if let Some((old, pos, remaining)) = &mut st.fade {
                let os = &old.clip.samples;
                if *remaining > 0 && *pos * CHANNELS + 1 < os.len() {
                    let g = *remaining as f32 / FADE_FRAMES as f32;
                    l += os[*pos * CHANNELS] * g;
                    r += os[*pos * CHANNELS + 1] * g;
                    *pos += 1;
                    *remaining -= 1;
                } else {
                    *remaining = 0;
                }
            }
            frame[0] = l * st.gain;
            frame[1] = r * st.gain;
        }
        if matches!(st.fade, Some((_, _, 0))) {
            st.fade = None;
        }

        let status = &self.status[st.which as usize];
        status.pos.store(st.pos as u64, Ordering::Relaxed);
        status.serial.store(st.cur.as_ref().map_or(0, |v| v.serial), Ordering::Release);
    }
}

/// Per-consumer state owned by one RT callback.
pub struct RenderState {
    which: Consumer,
    cur: Option<Arc<Voice>>,
    pos: usize,
    seek_seq: u64,
    gain: f32,
    pause_gain: f32,
    fade: Option<(Arc<Voice>, usize, u32)>,
}

impl RenderState {
    pub fn new(which: Consumer) -> Self {
        Self { which, cur: None, pos: 0, seek_seq: 0, gain: 0.0, pause_gain: 1.0, fade: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clip(frames: usize) -> Arc<Clip> {
        Arc::new(Clip { samples: vec![0.5; frames * CHANNELS] })
    }

    #[test]
    fn plays_to_end_and_reports_progress() {
        let e = Engine::new(1.0, OutputMode::SpeakersAndMic);
        let mut spk = RenderState::new(Consumer::Speakers);
        let mut buf = vec![0.0; 256 * CHANNELS];
        e.start(7, clip(1000));
        e.render(&mut spk, &mut buf);
        let s = e.state();
        assert_eq!(s.sound_id, Some(7));
        assert_eq!(s.pos_frames, 256);
        assert!(s.playing());
        for _ in 0..4 {
            e.render(&mut spk, &mut buf);
        }
        assert!(!e.state().active());
    }

    #[test]
    fn interrupt_restarts_cursor() {
        let e = Engine::new(1.0, OutputMode::SpeakersOnly);
        let mut spk = RenderState::new(Consumer::Speakers);
        let mut buf = vec![0.0; 128 * CHANNELS];
        e.start(1, clip(10_000));
        e.render(&mut spk, &mut buf);
        e.render(&mut spk, &mut buf);
        e.start(2, clip(10_000));
        e.render(&mut spk, &mut buf);
        let s = e.state();
        assert_eq!(s.sound_id, Some(2));
        assert_eq!(s.pos_frames, 128);
    }

    #[test]
    fn mic_only_mode_silences_speakers_but_keeps_time() {
        let e = Engine::new(1.0, OutputMode::MicOnly);
        let mut spk = RenderState::new(Consumer::Speakers);
        let mut mic = RenderState::new(Consumer::Mic);
        let mut a = vec![0.0; 4800 * CHANNELS];
        let mut b = vec![0.0; 4800 * CHANNELS];
        e.start(1, clip(48_000));
        e.render(&mut spk, &mut a);
        e.render(&mut mic, &mut b);
        assert!(a.iter().all(|x| x.abs() < 1e-6));
        assert!(b[b.len() - 1] > 0.4);
        assert_eq!(e.state().pos_frames, 4800);
    }

    #[test]
    fn seek_and_pause() {
        let e = Engine::new(1.0, OutputMode::SpeakersOnly);
        let mut spk = RenderState::new(Consumer::Speakers);
        let mut buf = vec![0.0; 480 * CHANNELS];
        e.start(1, clip(48_000));
        e.render(&mut spk, &mut buf);
        e.seek(0.5);
        e.render(&mut spk, &mut buf);
        assert_eq!(e.state().pos_frames, 24_000 + 480);
        e.set_paused(true);
        for _ in 0..10 {
            e.render(&mut spk, &mut buf);
        }
        let p = e.state().pos_frames;
        e.render(&mut spk, &mut buf);
        assert_eq!(e.state().pos_frames, p, "paused cursor must not move");
        assert!(buf.iter().all(|x| x.abs() < 1e-3));
    }
}
