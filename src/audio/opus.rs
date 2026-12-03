//! Ogg Opus (`.opus`) decoding with pure-Rust crates (`ogg` + `opus-rs`),
//! since symphonia has no Opus decoder. Handles pre-skip and end trimming per
//! RFC 7845 so clips are sample-accurate.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use ogg::PacketReader;
use opus_rs::OpusDecoder;

use super::decoder::Pcm;

/// Opus always decodes at 48 kHz; 120 ms is the largest legal packet.
const RATE: u32 = 48_000;
const MAX_FRAME: usize = 5760;

pub(super) fn decode(path: &Path) -> Result<Pcm> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = PacketReader::new(BufReader::new(file));

    // Identification header ("OpusHead").
    let head = reader.read_packet().context("reading Ogg page")?.ok_or_else(|| anyhow!("empty Ogg file"))?;
    let h = &head.data;
    if h.len() < 19 || &h[..8] != b"OpusHead" {
        bail!("not an Ogg Opus stream");
    }
    let serial = head.stream_serial();
    let channels = h[9] as usize;
    let pre_skip = u16::from_le_bytes([h[10], h[11]]) as usize;
    let mapping_family = h[18];
    if mapping_family != 0 && channels > 2 {
        bail!("multichannel (surround) Opus is not supported");
    }

    let mut decoder = OpusDecoder::new(RATE as i32, 2).map_err(|e| anyhow!("opus init: {e}"))?;
    let mut pcm = Pcm { rate: RATE, stereo: Vec::new() };
    let mut buf = vec![0f32; MAX_FRAME * 2];
    let mut to_skip = pre_skip;
    let mut last_granule: Option<u64> = None;
    let mut seen_tags = false;

    while let Some(packet) = reader.read_packet().context("reading Ogg page")? {
        if packet.stream_serial() != serial {
            continue; // other logical streams (e.g. cover art)
        }
        if !seen_tags {
            seen_tags = true; // second packet is "OpusTags"
            if packet.data.starts_with(b"OpusTags") {
                continue;
            }
        }
        let n = match decoder.decode(&packet.data, MAX_FRAME, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                log::debug!("{}: bad Opus packet: {e}", path.display());
                continue;
            }
        };
        let mut frame = &buf[..n * 2];
        if to_skip > 0 {
            let skip = to_skip.min(n);
            to_skip -= skip;
            frame = &frame[skip * 2..];
        }
        pcm.stereo.extend_from_slice(frame);
        if packet.last_in_page() {
            last_granule = Some(packet.absgp_page());
        }
        if packet.last_in_stream() {
            break;
        }
    }

    // The final granule position gives the exact playable length.
    if let Some(g) = last_granule {
        let total = (g as usize).saturating_sub(pre_skip);
        if total > 0 && total * 2 < pcm.stereo.len() {
            pcm.stereo.truncate(total * 2);
        }
    }
    Ok(pcm)
}
