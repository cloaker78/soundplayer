//! Messages from background threads to the GUI, plus the app-wide "wake"
//! channel (show window / quit) that tray and signal handlers use even while
//! the window is closed to the tray.

use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender};

use crate::hotkeys::Hotkey;
use crate::pw::DeviceList;
use crate::update::UpdateState;

#[derive(Debug)]
pub enum UiEvent {
    SoundDuration {
        id: u64,
        ms: u64,
    },
    SoundError {
        id: u64,
        msg: String,
    },
    Devices(DeviceList),
    PipeWireStatus(Result<(), String>),
    HotkeyCaptured(Hotkey),
    HotkeyStatus(String),
    /// Files/folders chosen in the file dialog (added to `category` if set).
    AddPaths {
        paths: Vec<std::path::PathBuf>,
        category: Option<u64>,
    },
    Update(UpdateState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wake {
    /// Show (or re-create) the main window.
    Show,
    /// Quit the whole application.
    Quit,
}

/// Background-thread → GUI channel that also nudges egui to repaint.
#[derive(Clone)]
pub struct Notifier {
    tx: Sender<UiEvent>,
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

impl Notifier {
    pub fn new() -> (Self, Receiver<UiEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (Self { tx, ctx: Arc::new(Mutex::new(None)) }, rx)
    }

    pub fn send(&self, ev: UiEvent) {
        let _ = self.tx.send(ev);
        self.repaint();
    }

    pub fn repaint(&self) {
        if let Some(ctx) = self.ctx.lock().unwrap().as_ref() {
            ctx.request_repaint();
        }
    }

    /// Called whenever a new window (and egui context) is created/destroyed.
    pub fn set_context(&self, ctx: Option<egui::Context>) {
        *self.ctx.lock().unwrap() = ctx;
    }
}

/// Sender side of the wake channel; also pokes a live window so it reacts
/// immediately instead of on its next repaint.
#[derive(Clone)]
pub struct Waker {
    tx: Sender<Wake>,
    notifier: Notifier,
}

impl Waker {
    pub fn new(notifier: Notifier) -> (Self, Receiver<Wake>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (Self { tx, notifier }, rx)
    }

    pub fn wake(&self, w: Wake) {
        let _ = self.tx.send(w);
        self.notifier.repaint();
    }
}
