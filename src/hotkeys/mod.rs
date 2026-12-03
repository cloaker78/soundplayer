//! Global hotkeys via evdev: we read `/dev/input/event*` directly, so hotkeys
//! work on Wayland, X11 and inside fullscreen games (no focus, no compositor
//! involvement). Devices are *not* grabbed, so keys still reach the game.
//!
//! Threads:
//! * `hotkey-scan`: discovers keyboards every 2 s (hotplug), spawns readers.
//! * `hotkey-dev`: one blocking reader per keyboard, forwards key events.
//! * `hotkey-dispatch`: merges modifier state across keyboards, matches
//!   bindings and fires actions (or hands the combo to the GUI in capture mode).
//!
//! Needs read access to `/dev/input/event*` (the `input` group); see README.

mod keys;

pub use keys::{Hotkey, KEY_ESC};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use crossbeam_channel::{Receiver, Sender};
use evdev::{Device, EventSummary, KeyCode};

use crate::events::{Notifier, UiEvent};
use keys::{Mods, is_keyboard_key, modifier_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Play(u64),
    StopAll,
}

enum Msg {
    Key { dev: u64, code: u16, value: i32 },
    Gone { dev: u64 },
}

struct Inner {
    bindings: ArcSwap<HashMap<Hotkey, Action>>,
    capture: AtomicBool,
    notifier: Notifier,
    on_action: Box<dyn Fn(Action) + Send + Sync>,
    open: Mutex<HashSet<PathBuf>>,
    keyboards: AtomicUsize,
    next_dev: AtomicU64,
}

#[derive(Clone)]
pub struct HotkeyManager {
    inner: Arc<Inner>,
}

impl HotkeyManager {
    pub fn start(notifier: Notifier, on_action: impl Fn(Action) + Send + Sync + 'static) -> Self {
        let inner = Arc::new(Inner {
            bindings: ArcSwap::from_pointee(HashMap::new()),
            capture: AtomicBool::new(false),
            notifier,
            on_action: Box::new(on_action),
            open: Mutex::new(HashSet::new()),
            keyboards: AtomicUsize::new(0),
            next_dev: AtomicU64::new(1),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        {
            let inner = inner.clone();
            thread::Builder::new()
                .name("hotkey-dispatch".into())
                .spawn(move || dispatch_thread(inner, rx))
                .expect("spawn hotkey dispatcher");
        }
        {
            let inner = inner.clone();
            thread::Builder::new()
                .name("hotkey-scan".into())
                .spawn(move || scan_thread(inner, tx))
                .expect("spawn hotkey scanner");
        }
        Self { inner }
    }

    pub fn set_bindings(&self, bindings: impl IntoIterator<Item = (Hotkey, Action)>) {
        self.inner.bindings.store(Arc::new(bindings.into_iter().collect()));
    }

    /// The next key combination pressed anywhere is reported as
    /// `UiEvent::HotkeyCaptured` instead of triggering a binding.
    pub fn begin_capture(&self) {
        self.inner.capture.store(true, Ordering::SeqCst);
    }

    pub fn cancel_capture(&self) {
        self.inner.capture.store(false, Ordering::SeqCst);
    }
}

fn is_keyboard(dev: &Device) -> bool {
    // Anything with letter, numpad or function keys: keyboards, keypads,
    // macro pads. Mice/touchpads/power buttons are skipped.
    const PROBE: [u16; 5] = [30 /*A*/, 57 /*Space*/, 82 /*KP0*/, 59 /*F1*/, 183 /*F13*/];
    dev.supported_keys().is_some_and(|keys| PROBE.iter().any(|&c| keys.contains(KeyCode::new(c))))
}

fn scan_thread(inner: Arc<Inner>, tx: Sender<Msg>) {
    let mut last_status = String::new();
    // Non-keyboard devices we already looked at; forgotten periodically so a
    // keyboard that later reuses the same eventN node is still picked up.
    let mut ignored: HashSet<PathBuf> = HashSet::new();
    let mut rounds = 0u32;
    loop {
        rounds += 1;
        if rounds.is_multiple_of(30) {
            ignored.clear();
        }
        let mut denied = 0usize;
        if let Ok(dir) = std::fs::read_dir("/dev/input") {
            for entry in dir.flatten() {
                let path = entry.path();
                let is_event = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event"));
                if !is_event || ignored.contains(&path) || inner.open.lock().unwrap().contains(&path) {
                    continue;
                }
                match Device::open(&path) {
                    Ok(dev) => {
                        if !is_keyboard(&dev) {
                            ignored.insert(path);
                            continue;
                        }
                        let id = inner.next_dev.fetch_add(1, Ordering::Relaxed);
                        log::info!("hotkeys: listening on {} ({})", path.display(), dev.name().unwrap_or("?"));
                        inner.open.lock().unwrap().insert(path.clone());
                        inner.keyboards.fetch_add(1, Ordering::SeqCst);
                        let tx = tx.clone();
                        let inner2 = inner.clone();
                        let _ = thread::Builder::new()
                            .name("hotkey-dev".into())
                            .spawn(move || reader_thread(dev, id, path, inner2, tx));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied += 1,
                    Err(_) => {}
                }
            }
        }
        let keyboards = inner.keyboards.load(Ordering::SeqCst);
        let status = if denied > 0 && keyboards == 0 {
            "Global hotkeys disabled: no permission to read /dev/input. Add yourself to the 'input' group (see README) and log in again.".to_string()
        } else {
            String::new()
        };
        if status != last_status {
            if !status.is_empty() {
                log::warn!("{status}");
            }
            inner.notifier.send(UiEvent::HotkeyStatus(status.clone()));
            last_status = status;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn reader_thread(mut dev: Device, id: u64, path: PathBuf, inner: Arc<Inner>, tx: Sender<Msg>) {
    loop {
        match dev.fetch_events() {
            Ok(events) => {
                for ev in events {
                    if let EventSummary::Key(_, code, value) = ev.destructure() {
                        let code = code.code();
                        if is_keyboard_key(code) {
                            let _ = tx.send(Msg::Key { dev: id, code, value });
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                // ENODEV: unplugged. The scanner re-opens it if it comes back.
                log::info!("hotkeys: {} closed ({e})", path.display());
                break;
            }
        }
    }
    let _ = tx.send(Msg::Gone { dev: id });
    inner.keyboards.fetch_sub(1, Ordering::SeqCst);
    inner.open.lock().unwrap().remove(&path);
}

fn dispatch_thread(inner: Arc<Inner>, rx: Receiver<Msg>) {
    let mut pressed: HashMap<u64, HashSet<u16>> = HashMap::new();
    while let Ok(msg) = rx.recv() {
        match msg {
            Msg::Gone { dev } => {
                pressed.remove(&dev);
            }
            Msg::Key { dev, code, value } => match value {
                0 => {
                    if let Some(set) = pressed.get_mut(&dev) {
                        set.remove(&code);
                    }
                }
                1 => {
                    pressed.entry(dev).or_default().insert(code);
                    if modifier_of(code).is_some() {
                        continue;
                    }
                    let mut mods = Mods::default();
                    for set in pressed.values() {
                        for &k in set {
                            if let Some(apply) = modifier_of(k) {
                                apply(&mut mods);
                            }
                        }
                    }
                    let hk = Hotkey::new(mods, code);
                    if inner.capture.swap(false, Ordering::SeqCst) {
                        inner.notifier.send(UiEvent::HotkeyCaptured(hk));
                        continue;
                    }
                    let action = inner.bindings.load().get(&hk).copied();
                    if let Some(action) = action {
                        (inner.on_action)(action);
                    }
                }
                _ => {} // autorepeat: holding a key must not machine-gun a sound
            },
        }
    }
}
