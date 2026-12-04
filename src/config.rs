//! Persistent state: sound library, categories, hotkeys, volume, devices.
//!
//! Stored as TOML in `~/.config/soundplayer/config.toml`. Writes go through a
//! dedicated saver thread (coalescing, atomic rename) so the GUI never blocks on
//! disk I/O and the shutdown path can flush synchronously.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;

use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};

use crate::audio::engine::OutputMode;
use crate::hotkeys::Hotkey;

pub const APP_ID: &str = "soundplayer";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sound {
    pub id: u64,
    pub path: PathBuf,
    pub title: String,
    /// Exact duration in milliseconds, filled in by the loader thread.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub hotkey: Option<Hotkey>,
    /// Ids of the categories this sound belongs to ("All Sounds" is implicit).
    #[serde(default)]
    pub categories: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub volume: f32,
    pub mode: OutputMode,
    /// PipeWire `node.name` of the physical microphone; `None` = system default.
    pub mic_device: Option<String>,
    /// PipeWire `node.name` of the headphones/speakers; `None` = system default.
    pub output_device: Option<String>,
    pub stop_hotkey: Option<Hotkey>,
    pub minimize_to_tray: bool,
    /// Check GitHub for new builds (and, as an AppImage, install them).
    pub auto_update: bool,
    /// Upper bound for decoded audio kept in RAM (MiB).
    pub cache_mb: usize,
    /// Requested PipeWire quantum for our streams, in frames at 48 kHz.
    pub latency_frames: u32,
    pub next_id: u64,
    pub categories: Vec<Category>,
    pub sounds: Vec<Sound>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            volume: 0.8,
            mode: OutputMode::SpeakersAndMic,
            mic_device: None,
            output_device: None,
            stop_hotkey: None,
            minimize_to_tray: true,
            auto_update: true,
            cache_mb: 512,
            latency_frames: 256,
            next_id: 1,
            categories: Vec::new(),
            sounds: Vec::new(),
        }
    }
}

impl Config {
    pub fn alloc_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        id
    }

    pub fn sound(&self, id: u64) -> Option<&Sound> {
        self.sounds.iter().find(|s| s.id == id)
    }

    pub fn sound_mut(&mut self, id: u64) -> Option<&mut Sound> {
        self.sounds.iter_mut().find(|s| s.id == id)
    }

    /// Repair ids after hand-editing: unique ids, `next_id` above all of them,
    /// category references that point to existing categories only.
    fn sanitize(&mut self) {
        let max_id = self.sounds.iter().map(|s| s.id).chain(self.categories.iter().map(|c| c.id)).max().unwrap_or(0);
        self.next_id = self.next_id.max(max_id + 1);
        let mut seen = std::collections::HashSet::new();
        for i in 0..self.sounds.len() {
            if !seen.insert(self.sounds[i].id) {
                let id = self.alloc_id();
                self.sounds[i].id = id;
            }
        }
        let cats: std::collections::HashSet<u64> = self.categories.iter().map(|c| c.id).collect();
        for s in &mut self.sounds {
            s.categories.retain(|c| cats.contains(c));
        }
        self.volume = self.volume.clamp(0.0, 1.0);
        self.latency_frames = self.latency_frames.clamp(64, 8192);
        self.cache_mb = self.cache_mb.max(16);
    }
}

pub fn config_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", APP_ID).map(|d| d.config_dir().to_path_buf()).unwrap_or_else(|| {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        home.join(".config").join(APP_ID)
    })
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn load() -> Config {
    let path = config_path();
    let mut cfg = match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(c) => c,
            Err(e) => {
                // Keep the broken file around instead of silently overwriting it.
                let backup = path.with_extension("toml.broken");
                let _ = std::fs::copy(&path, &backup);
                log::error!("config parse error ({e}); backed up to {}", backup.display());
                Config::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => {
            log::error!("cannot read {}: {e}", path.display());
            Config::default()
        }
    };
    cfg.sanitize();
    cfg
}

fn write_atomic(path: &Path, cfg: &Config) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = toml::to_string_pretty(cfg).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

enum SaveMsg {
    Save(Box<Config>),
    Flush(Sender<()>),
}

static SAVER: OnceLock<Sender<SaveMsg>> = OnceLock::new();

fn saver() -> &'static Sender<SaveMsg> {
    SAVER.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::unbounded();
        thread::Builder::new().name("config-saver".into()).spawn(move || saver_thread(rx)).expect("spawn config saver");
        tx
    })
}

fn saver_thread(rx: Receiver<SaveMsg>) {
    let path = config_path();
    while let Ok(msg) = rx.recv() {
        let mut latest: Option<Box<Config>> = None;
        let mut acks = Vec::new();
        let mut handle = |m: SaveMsg, latest: &mut Option<Box<Config>>| match m {
            SaveMsg::Save(c) => *latest = Some(c),
            SaveMsg::Flush(ack) => acks.push(ack),
        };
        handle(msg, &mut latest);
        // Coalesce bursts (e.g. dragging the volume slider).
        while let Ok(m) = rx.try_recv() {
            handle(m, &mut latest);
        }
        if let Some(cfg) = latest
            && let Err(e) = write_atomic(&path, &cfg)
        {
            log::error!("saving {}: {e}", path.display());
        }
        for ack in acks {
            let _ = ack.send(());
        }
    }
}

/// Queue the config for writing (non-blocking).
pub fn save(cfg: &Config) {
    let _ = saver().send(SaveMsg::Save(Box::new(cfg.clone())));
}

/// Block until everything queued so far is on disk (bounded wait).
pub fn flush() {
    let (tx, rx) = crossbeam_channel::bounded(1);
    if saver().send(SaveMsg::Flush(tx)).is_ok() {
        let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
    }
}
