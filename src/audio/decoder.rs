//! File decoding: symphonia (plus pure-Rust Opus and AAC decoders where
//! symphonia has none or falls short) → interleaved stereo f32 → rubato → 48 kHz.
//!
//! Whole files are decoded up front (soundboard clips are short) so the RT
//! thread only ever copies out of a ready buffer.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;

use super::engine::{CHANNELS, Clip, SAMPLE_RATE};

pub const EXTENSIONS: &[&str] = &["mp3", "wav", "ogg", "oga", "flac", "opus", "m4a", "mp4", "aac", "webm", "mka"];

pub fn is_supported(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Decoded audio before resampling: interleaved stereo at `rate`.
pub(super) struct Pcm {
    pub rate: u32,
    pub stereo: Vec<f32>,
}

impl Pcm {
    /// Append interleaved samples with `channels` channels, mapped to stereo.
    pub fn push(&mut self, data: &[f32], channels: usize) {
        match channels {
            0 => {}
            1 => {
                self.stereo.reserve(data.len() * 2);
                for &s in data {
                    self.stereo.push(s);
                    self.stereo.push(s);
                }
            }
            2 => self.stereo.extend_from_slice(data),
            n => {
                // Surround: keep the front pair. Soundboard clips are mono/stereo
                // in practice; this just keeps odd files playable.
                self.stereo.reserve(data.len() / n * 2);
                for f in data.chunks_exact(n) {
                    self.stereo.push(f[0]);
                    self.stereo.push(f[1]);
                }
            }
        }
    }

    fn frames(&self) -> usize {
        self.stereo.len() / CHANNELS
    }
}

pub fn decode_file(path: &Path) -> Result<Clip> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let pcm = if ext == "opus" {
        super::opus::decode(path)?
    } else {
        match decode_symphonia(path) {
            Ok(p) => p,
            // `.ogg`/`.oga` may contain Opus rather than Vorbis.
            Err(e) if ext == "ogg" || ext == "oga" => super::opus::decode(path).map_err(|_| e)?,
            Err(e) => return Err(e),
        }
    };
    if pcm.frames() == 0 {
        bail!("file contains no audio");
    }
    Ok(Clip { samples: resample(pcm)? })
}

fn open_format(path: &Path) -> Result<Box<dyn FormatReader>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .context("unrecognised or unsupported audio format")
}

fn decode_symphonia(path: &Path) -> Result<Pcm> {
    let mut format = open_format(path)?;
    let track = format.default_track(TrackType::Audio).ok_or_else(|| anyhow!("no audio track"))?;
    let track_id = track.id;
    let params =
        track.codec_params.as_ref().and_then(|p| p.audio()).ok_or_else(|| anyhow!("no audio codec parameters"))?;
    let rate = params.sample_rate.unwrap_or(SAMPLE_RATE);
    if let Some(aac) = aac_decoder(params) {
        return decode_aac(path, format.as_mut(), track_id, aac, rate);
    }
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .context("unsupported codec")?;

    let mut pcm = Pcm { rate, stereo: Vec::new() };
    let mut scratch: Vec<f32> = Vec::new();
    while let Some(packet) = next_packet(format.as_mut(), track_id)? {
        match decoder.decode(&packet) {
            Ok(buf) => {
                let spec = buf.spec();
                pcm.rate = spec.rate();
                let channels = spec.channels().count();
                scratch.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut scratch);
                pcm.push(&scratch, channels);
            }
            // A corrupt frame: skip it like every player does.
            Err(SymError::DecodeError(e)) => log::debug!("{}: skipping bad frame: {e}", path.display()),
            Err(SymError::IoError(_)) => continue,
            Err(e) => return Err(e).context("decoding"),
        }
    }
    Ok(pcm)
}

/// The next packet of `track_id`, or `None` at the end of the clip.
fn next_packet(format: &mut dyn FormatReader, track_id: u32) -> Result<Option<Packet>> {
    loop {
        match format.next_packet() {
            Ok(Some(p)) if p.track_id == track_id => return Ok(Some(p)),
            Ok(Some(_)) => {} // another track (e.g. the video of an .mp4)
            Ok(None) => return Ok(None),
            // Chained OGG streams etc.: treat as the end of the clip.
            Err(SymError::ResetRequired) => return Ok(None),
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e).context("demuxing"),
        }
    }
}

/// AAC in MP4/M4A goes to `rusty_aac`: symphonia only decodes plain AAC-LC,
/// while `rusty_aac` also handles HE-AAC v1/v2 (SBR + Parametric Stereo), which
/// most low-bitrate clips use (TikTok and YouTube Shorts downloads, for one).
fn aac_decoder(params: &AudioCodecParameters) -> Option<rusty_aac::AacDecoder> {
    if params.codec != CODEC_ID_AAC {
        return None;
    }
    // The MP4 `esds` AudioSpecificConfig; raw ADTS streams have none and stay with symphonia.
    let asc = params.extra_data.as_deref()?;
    rusty_aac::AacDecoder::with_config_bytes(asc)
        .inspect_err(|e| log::debug!("rusty_aac rejected the AAC config ({e}); using symphonia"))
        .ok()
}

fn decode_aac(
    path: &Path,
    format: &mut dyn FormatReader,
    track_id: u32,
    mut decoder: rusty_aac::AacDecoder,
    rate: u32,
) -> Result<Pcm> {
    let mut pcm = Pcm { rate: decoder.output_sample_rate().unwrap_or(rate), stereo: Vec::new() };
    while let Some(packet) = next_packet(format, track_id)? {
        match decoder.decode(&packet.data, None) {
            Ok(frame) => {
                pcm.rate = frame.sample_rate;
                pcm.push(&frame.samples, frame.channels as usize);
            }
            Err(rusty_aac::Error::Again) => {}
            Err(e) => log::debug!("{}: skipping bad AAC frame: {e}", path.display()),
        }
    }
    // AAC starts with encoder priming (≈46 ms for LC, ≈150 ms for HE-AAC) that
    // the MP4 edit list says to skip; symphonia doesn't apply edit lists, so drop
    // the leading digital silence instead: sounds must start on the trigger.
    let lead = pcm.stereo.iter().position(|s| s.abs() > 1e-4).unwrap_or(pcm.stereo.len()) / CHANNELS;
    pcm.stereo.drain(..lead * CHANNELS);
    Ok(pcm)
}

fn resample(pcm: Pcm) -> Result<Vec<f32>> {
    if pcm.rate == SAMPLE_RATE || pcm.rate == 0 {
        return Ok(pcm.stereo);
    }
    let frames = pcm.frames();
    let input =
        InterleavedSlice::new(&pcm.stereo[..], CHANNELS, frames).map_err(|e| anyhow!("resampler input: {e:?}"))?;
    let mut rs = Fft::<f32>::new(pcm.rate as usize, SAMPLE_RATE as usize, 1024, CHANNELS, FixedSync::Input)
        .context("create resampler")?;
    // `process_all` trims the filter delay, so sounds still start on the trigger.
    let out = rs.process_all(&input, frames, None).context("resampling")?;
    Ok(out.take_data())
}

/// Duration without decoding the whole file, when the container states it.
pub fn probe_duration_ms(path: &Path) -> Option<u64> {
    let format = open_format(path).ok()?;
    let track = format.default_track(TrackType::Audio)?;
    let rate = track.codec_params.as_ref()?.audio()?.sample_rate? as u64;
    let frames = track.num_frames?;
    (rate > 0).then(|| frames * 1000 / rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SOUNDPLAYER_TEST_DIR=/path/with/audio cargo test -- --ignored decode_dir`
    /// Decodes every supported file and prints duration + peak level.
    #[test]
    #[ignore]
    fn decode_dir() {
        let dir = std::env::var("SOUNDPLAYER_TEST_DIR").expect("set SOUNDPLAYER_TEST_DIR");
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
        entries.sort();
        let mut failures = 0;
        for p in entries.into_iter().filter(|p| is_supported(p)) {
            let t = std::time::Instant::now();
            match decode_file(&p) {
                Ok(c) => {
                    let peak = c.samples.iter().fold(0f32, |m, s| m.max(s.abs()));
                    let rms = (c.samples.iter().map(|s| s * s).sum::<f32>() / c.samples.len() as f32).sqrt();
                    println!(
                        "{:<14} {:>6} ms  peak {:.3} rms {:.3}  probe {:?} ms  ({:?})",
                        p.file_name().unwrap().to_string_lossy(),
                        c.duration_ms(),
                        peak,
                        rms,
                        probe_duration_ms(&p),
                        t.elapsed()
                    );
                    assert!(peak > 0.05, "{} decoded to silence", p.display());
                }
                Err(e) => {
                    failures += 1;
                    println!("{:<14} ERROR {e:#}", p.file_name().unwrap().to_string_lossy());
                }
            }
        }
        assert_eq!(failures, 0);
    }
}
