//! Audio control plane: the clip cache, the background loader threads and the
//! [`Controller`] that the GUI, the hotkey thread and the tray all call into.

pub mod decoder;
pub mod engine;
mod opus;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

use crossbeam_channel::{Receiver, Sender};

use crate::events::{Notifier, UiEvent};
use engine::{Clip, Engine, OutputMode, PlaybackState};

/// LRU cache of decoded clips, bounded by a byte budget.
struct ClipCache {
    map: HashMap<u64, (Arc<Clip>, u64)>,
    bytes: usize,
    budget: usize,
    tick: u64,
}

impl ClipCache {
    fn new(budget: usize) -> Self {
        Self { map: HashMap::new(), bytes: 0, budget, tick: 0 }
    }

    fn get(&mut self, id: u64) -> Option<Arc<Clip>> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(&id).map(|(c, t)| {
            *t = tick;
            c.clone()
        })
    }

    fn has_room_for_more(&self) -> bool {
        self.bytes < self.budget * 9 / 10
    }

    fn insert(&mut self, id: u64, clip: Arc<Clip>) {
        self.remove(id);
        while self.bytes + clip.bytes() > self.budget && !self.map.is_empty() {
            let victim = self.map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| *k);
            match victim {
                Some(k) => self.remove(k),
                None => break,
            }
        }
        self.tick += 1;
        self.bytes += clip.bytes();
        self.map.insert(id, (clip, self.tick));
    }

    fn remove(&mut self, id: u64) {
        if let Some((c, _)) = self.map.remove(&id) {
            self.bytes -= c.bytes();
        }
    }
}

enum Job {
    /// Decode (if needed) and start playing, unless a newer play/stop happened.
    Play { id: u64, path: PathBuf, seq: u64 },
    /// Warm the cache / learn the exact duration.
    Preload { id: u64, path: PathBuf, need_duration: bool },
}

struct Inner {
    engine: Arc<Engine>,
    cache: Mutex<ClipCache>,
    library: RwLock<HashMap<u64, PathBuf>>,
    play_tx: Sender<Job>,
    bg_tx: Sender<Job>,
    play_seq: AtomicU64,
    notifier: Notifier,
}

/// Cheap to clone; safe to call from any thread.
#[derive(Clone)]
pub struct Controller {
    inner: Arc<Inner>,
}

impl Controller {
    pub fn new(engine: Arc<Engine>, cache_mb: usize, notifier: Notifier) -> Self {
        let (play_tx, play_rx) = crossbeam_channel::unbounded();
        let (bg_tx, bg_rx) = crossbeam_channel::unbounded();
        let inner = Arc::new(Inner {
            engine,
            cache: Mutex::new(ClipCache::new(cache_mb * 1024 * 1024)),
            library: RwLock::new(HashMap::new()),
            play_tx,
            bg_tx,
            play_seq: AtomicU64::new(0),
            notifier,
        });
        // Two loaders: a trigger never waits behind a long background preload.
        for (name, rx) in [("loader-play", play_rx), ("loader-bg", bg_rx)] {
            let weak = Arc::downgrade(&inner);
            thread::Builder::new().name(name.into()).spawn(move || loader_thread(weak, rx)).expect("spawn loader");
        }
        Self { inner }
    }

    /// Replace the library snapshot (id → file). Evicts removed sounds and
    /// queues background preloads for anything new.
    pub fn set_library(&self, sounds: &[(u64, PathBuf, bool)]) {
        let mut lib = self.inner.library.write().unwrap();
        let old = std::mem::take(&mut *lib);
        for (id, path, _) in sounds {
            lib.insert(*id, path.clone());
        }
        {
            let mut cache = self.inner.cache.lock().unwrap();
            for (id, path) in &old {
                if lib.get(id) != Some(path) {
                    cache.remove(*id);
                }
            }
        }
        drop(lib);
        for (id, path, need_duration) in sounds {
            // Only new/changed entries: re-syncing must not re-queue work.
            let fresh = old.get(id) != Some(path);
            if fresh {
                let _ =
                    self.inner.bg_tx.send(Job::Preload { id: *id, path: path.clone(), need_duration: *need_duration });
            }
        }
    }

    /// Trigger a sound. Interrupts whatever is playing.
    pub fn play(&self, id: u64) {
        let seq = self.inner.play_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let cached = self.inner.cache.lock().unwrap().get(id);
        if let Some(clip) = cached {
            self.inner.engine.start(id, clip);
            return;
        }
        let path = self.inner.library.read().unwrap().get(&id).cloned();
        if let Some(path) = path {
            let _ = self.inner.play_tx.send(Job::Play { id, path, seq });
        }
    }

    pub fn stop(&self) {
        self.inner.play_seq.fetch_add(1, Ordering::SeqCst);
        self.inner.engine.stop();
    }

    pub fn set_paused(&self, paused: bool) {
        self.inner.engine.set_paused(paused);
    }

    pub fn seek(&self, fraction: f32) {
        self.inner.engine.seek(fraction);
    }

    pub fn set_volume(&self, v: f32) {
        self.inner.engine.set_volume(v);
    }

    pub fn set_mode(&self, m: OutputMode) {
        self.inner.engine.set_mode(m);
    }

    pub fn state(&self) -> PlaybackState {
        self.inner.engine.state()
    }
}

fn loader_thread(inner: std::sync::Weak<Inner>, rx: Receiver<Job>) {
    while let Ok(job) = rx.recv() {
        let Some(inner) = inner.upgrade() else { return };
        match job {
            Job::Play { id, path, seq } => {
                // Another loader may have filled the cache meanwhile.
                let hit = inner.cache.lock().unwrap().get(id);
                let clip = match hit {
                    Some(c) => c,
                    None => match decoder::decode_file(&path) {
                        Ok(c) => {
                            let c = Arc::new(c);
                            inner.notifier.send(UiEvent::SoundDuration { id, ms: c.duration_ms() });
                            inner.cache.lock().unwrap().insert(id, c.clone());
                            c
                        }
                        Err(e) => {
                            inner.notifier.send(UiEvent::SoundError { id, msg: format!("{e:#}") });
                            continue;
                        }
                    },
                };
                if inner.play_seq.load(Ordering::SeqCst) == seq {
                    inner.engine.start(id, clip);
                }
            }
            Job::Preload { id, path, need_duration } => {
                if inner.library.read().unwrap().get(&id) != Some(&path) {
                    continue; // removed meanwhile
                }
                let (cached, room) = {
                    let mut c = inner.cache.lock().unwrap();
                    (c.get(id).is_some(), c.has_room_for_more())
                };
                if cached && !need_duration {
                    continue;
                }
                if !room
                    && need_duration
                    && let Some(ms) = decoder::probe_duration_ms(&path)
                {
                    inner.notifier.send(UiEvent::SoundDuration { id, ms });
                    continue;
                }
                if !room && !need_duration {
                    continue;
                }
                match decoder::decode_file(&path) {
                    Ok(c) => {
                        let c = Arc::new(c);
                        inner.notifier.send(UiEvent::SoundDuration { id, ms: c.duration_ms() });
                        if room {
                            inner.cache.lock().unwrap().insert(id, c);
                        }
                    }
                    Err(e) => {
                        inner.notifier.send(UiEvent::SoundError { id, msg: format!("{e:#}") });
                    }
                }
            }
        }
    }
}
