//! Soundplayer: a minimal, low-latency soundboard with a PipeWire
//! virtual microphone, global evdev hotkeys and a tray icon.

mod audio;
mod config;
mod events;
mod hotkeys;
mod pw;
mod tray;
mod ui;
mod update;

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use audio::Controller;
use audio::engine::Engine;
use events::{Notifier, Wake, Waker};
use hotkeys::{Action, HotkeyManager};
use pw::{PwHandle, Settings};

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// Single instance: an exclusive `flock` on a lock file. A second launch pokes
/// the running instance over a Unix socket so it shows its window, then exits
/// (handy when the first one is hidden in the tray).
struct Instance {
    _lock: std::fs::File,
}

fn acquire_instance() -> Result<Option<Instance>> {
    let dir = runtime_dir();
    let lock_path = dir.join(format!("{}.lock", config::APP_ID));
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    // SAFETY: plain flock(2) on an fd we own.
    let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let sock = dir.join(format!("{}.sock", config::APP_ID));
        if let Ok(mut s) = UnixStream::connect(sock) {
            let _ = s.write_all(b"show\n");
        }
        return Ok(None);
    }
    Ok(Some(Instance { _lock: lock }))
}

fn listen_for_second_instance(waker: Waker) {
    let sock = runtime_dir().join(format!("{}.sock", config::APP_ID));
    let _ = std::fs::remove_file(&sock);
    let Ok(listener) = UnixListener::bind(&sock) else { return };
    std::thread::Builder::new()
        .name("instance".into())
        .spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let mut buf = [0u8; 16];
                let _ = conn.set_read_timeout(Some(Duration::from_millis(200)));
                let n = conn.read(&mut buf).unwrap_or(0);
                if buf[..n].starts_with(b"show") {
                    waker.wake(Wake::Show);
                }
            }
        })
        .ok();
}

/// SIGINT/SIGTERM/SIGHUP: close the window normally (which saves and tears
/// down PipeWire); if that doesn't finish quickly, do it here and exit.
fn handle_signals(waker: Waker, pw: Arc<PwHandle>) -> Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    std::thread::Builder::new().name("signals".into()).spawn(move || {
        if let Some(sig) = signals.forever().next() {
            log::info!("signal {sig}: shutting down");
            waker.wake(Wake::Quit);
            std::thread::sleep(Duration::from_millis(1500));
            pw.shutdown();
            config::flush();
            std::process::exit(0);
        }
    })?;
    Ok(())
}

/// winit can't hide windows or receive file drops on native Wayland, so the
/// GUI runs through XWayland when available. Hotkeys use evdev and the audio
/// path is PipeWire, so neither depends on this choice.
/// `SOUNDPLAYER_BACKEND=wayland` forces native Wayland.
fn use_x11() -> bool {
    match std::env::var("SOUNDPLAYER_BACKEND").ok().as_deref() {
        Some("wayland") => false,
        Some("x11") => true,
        _ => std::env::var_os("DISPLAY").is_some(),
    }
}

/// Inside the AppImage the binary is started as `AppRun`; name the process
/// after the app so task managers and `pkill soundplayer` find it.
fn set_process_name() {
    // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"soundplayer".as_ptr()) };
}

fn main() -> Result<()> {
    set_process_name();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info,symphonia=error")).init();
    let start_hidden = std::env::args().any(|a| a == "--hidden" || a == "--tray");

    let Some(instance) = acquire_instance()? else {
        eprintln!("Soundplayer is already running; brought its window to the front.");
        return Ok(());
    };

    let cfg = config::load();
    let (notifier, events_rx) = Notifier::new();
    let (waker, wake_rx) = Waker::new(notifier.clone());

    let engine = Arc::new(Engine::new(cfg.volume, cfg.mode));
    let controller = Controller::new(engine.clone(), cfg.cache_mb, notifier.clone());

    let pw = Arc::new(PwHandle::spawn(
        engine,
        Settings { mic: cfg.mic_device.clone(), output: cfg.output_device.clone(), latency_frames: cfg.latency_frames },
        notifier.clone(),
    ));

    let hotkeys = {
        let c: Controller = controller.clone();
        HotkeyManager::start(notifier.clone(), move |action| match action {
            Action::Play(id) => c.play(id),
            Action::StopAll => c.stop(),
        })
    };

    let updater = update::Updater::spawn(cfg.auto_update, notifier.clone());
    let tray = tray::spawn(waker.clone(), controller.clone());
    listen_for_second_instance(waker.clone());
    handle_signals(waker.clone(), pw.clone())?;

    let x11 = use_x11();
    log::info!("GUI backend: {}", if x11 { "X11 (XWayland)" } else { "Wayland" });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Soundplayer")
            .with_app_id(config::APP_ID)
            .with_inner_size([920.0, 580.0])
            .with_min_inner_size([560.0, 320.0])
            .with_drag_and_drop(true),
        event_loop_builder: Some(Box::new(move |b| {
            if x11 {
                use winit::platform::x11::EventLoopBuilderExtX11;
                b.with_x11();
            } else {
                use winit::platform::wayland::EventLoopBuilderExtWayland;
                b.with_wayland();
            }
        })),
        ..Default::default()
    };

    let parts = ui::AppParts {
        cfg,
        controller: controller.clone(),
        hotkeys,
        updater,
        pw: pw.clone(),
        notifier,
        events: events_rx,
        wake: wake_rx,
        tray_available: tray.is_some(),
        x11,
        start_hidden,
    };
    let result = eframe::run_native(
        "Soundplayer",
        options,
        Box::new(move |cc| Ok(Box::new(ui::SoundplayerApp::new(cc, parts)))),
    );

    // Window closed for good: tear down the virtual mic, links and streams.
    controller.stop();
    pw.shutdown();
    if let Some(t) = tray {
        t.shutdown().wait();
    }
    config::flush();
    // "Restart" after an update: let the new copy take the single-instance lock.
    drop(instance);
    update::relaunch_if_requested();
    result.map_err(|e| anyhow!("GUI error: {e}"))
}
