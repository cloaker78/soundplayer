# Soundplayer

A small, native soundboard for Linux with PipeWire, written entirely in Rust.
It works like Soundpad does on Windows, and does nothing more:

- Creates a **"Soundplayer Virtual Mic"** input device. It carries your real
  microphone mixed with whatever the soundboard is playing. Pick it as the
  input in Discord, Steam, OBS or a game.
- Plays sounds **instantly**. Triggering a new sound cuts off the current one
  with a 4 ms fade, so there's no click.
- Has three playback modes: **Speakers + Mic** (default), **Speakers only** and
  **Mic only**.
- Supports **global hotkeys** per sound (single keys, numpad, combos) plus a
  *Stop all* hotkey. They work in fullscreen games under both Wayland and X11.
- Has categories, search, drag & drop of files and folders, a system tray icon
  and persistent settings.
- Keeps itself up to date: the AppImage installs new builds from GitHub on its
  own (see [Updates](#updates)).

Supported formats: `.mp3 .wav .ogg .flac .opus .m4a` (also `.oga .aac .mp4 .webm .mka`).
Audio inside `.mp4`/`.m4a` can be AAC-LC or HE-AAC v1/v2, the low-bitrate kind
TikTok and YouTube Shorts downloads use, and the video track is ignored.
Everything is resampled to 48 kHz stereo at load time.

![Soundplayer main window](docs/screenshot.png)

---

## Download

Get **[Soundplayer-x86_64.AppImage](https://github.com/cloaker78/soundplayer/releases/latest/download/Soundplayer-x86_64.AppImage)**
from the [latest release](https://github.com/cloaker78/soundplayer/releases/latest), then run:

```bash
chmod +x Soundplayer-x86_64.AppImage
```

```bash
./Soundplayer-x86_64.AppImage
```

It needs PipeWire and glibc 2.36 or newer (Arch, CachyOS, Fedora 37+, Debian 12+,
Ubuntu 22.10+), and it updates itself. For global hotkeys, also do
[step 3](#3-enable-global-hotkeys-evdev) below. To build from source instead,
start at step 1.

## 1. Install dependencies (CachyOS / Arch)

### Build dependencies

```bash
sudo pacman -S --needed base-devel rustup clang pkgconf libpipewire
```

```bash
rustup default stable
```

| Package | Why |
|---|---|
| `base-devel` | C linker (`cc`) used by rustc |
| `rustup` | Rust toolchain: Rust ≥ 1.95 (egui 0.38 needs it) |
| `clang` | `libclang`, which `pipewire-sys` / `libspa-sys` bindgen needs |
| `pkgconf` | Finds the PipeWire headers |
| `libpipewire` | `libpipewire-0.3` headers + `.so` (on older Arch snapshots these ship inside `pipewire`) |

### Runtime dependencies

These are already present on a default CachyOS KDE install:

```bash
sudo pacman -S --needed pipewire wireplumber pipewire-pulse \
    libglvnd mesa wayland libxkbcommon libxkbcommon-x11 \
    libx11 libxcursor libxi libxrender xorg-xwayland \
    xdg-desktop-portal xdg-desktop-portal-kde
```

| Package | Why |
|---|---|
| `pipewire`, `wireplumber` | The audio server and its session manager, which routes the speaker stream |
| `pipewire-pulse` | Discord, Steam and most games list inputs through the PulseAudio API |
| `libglvnd`, `mesa` | OpenGL for the egui renderer |
| `wayland`, `libxkbcommon*`, `libx11`, `libxcursor`, `libxi`, `libxrender`, `xorg-xwayland` | Window system (loaded at runtime by winit) |
| `xdg-desktop-portal` + a backend | The *Add sounds…* file dialog. Use `-kde` on Plasma, `-gnome` on GNOME, `-gtk` elsewhere |

**Tray icon:** KDE Plasma shows it out of the box. GNOME needs
`gnome-shell-extension-appindicator`. Without a tray, the close button just
quits.

## 2. Build

```bash
git clone https://github.com/cloaker78/soundplayer.git
```

```bash
cd soundplayer && cargo build --release
```

The result is one self-contained binary: `target/release/soundplayer`
(about 17 MB, stripped). Only `libpipewire-0.3` and libc are linked directly;
GL, Wayland and X11 libraries are loaded at runtime.

Optionally install it on your `PATH`:

```bash
install -Dm755 target/release/soundplayer ~/.local/bin/soundplayer
```

To pack it into an AppImage yourself, get
[appimagetool](https://github.com/AppImage/appimagetool/releases) and run
`APPIMAGETOOL=/path/to/appimagetool packaging/build-appimage.sh`. The result
lands in `dist/`.

## 3. Enable global hotkeys (evdev)

Hotkeys read keyboards directly from `/dev/input/event*`. This works in
fullscreen games, under Wayland (where no compositor-independent global
shortcut API exists) and under X11. Devices are only *read*, never grabbed,
so your keys still reach the game.

Reading those devices needs permission. Pick **one** of these:

**Option A: `input` group** (simplest)

```bash
sudo usermod -aG input $USER
```

Then **log out and back in** (or reboot). Check that it took effect with `id -nG`.

**Option B: udev `uaccess` rule.** This gives keyboard access only to the user
logged in at the seat:

```bash
echo 'SUBSYSTEM=="input", KERNEL=="event*", ENV{ID_INPUT_KEYBOARD}=="1", TAG+="uaccess"' | sudo tee /etc/udev/rules.d/70-soundplayer-keyboards.rules
```

```bash
sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=input
```

The file name must sort before `73-seat-late.rules`, which is why it starts with `70-`.

> Either option lets **any** program you run read your keystrokes. This is the
> same trade-off every evdev-based hotkey tool (and Soundpad on Windows, via
> its keyboard hook) makes.

Without access, the app still works; the status bar shows **⚠ hotkeys disabled**.
Keyboards are rescanned every 2 s, so hot-plugged keyboards are picked up.

## 4. Use it

```bash
./target/release/soundplayer
```

1. **File ▶ Add sounds… / Add folder…**, or drag files or folders onto the window.
2. Right-click a sound → **Set hotkey…**, then press the key or combo (Esc cancels).
3. In Discord: *Settings → Voice & Video → Input Device → **Soundplayer Virtual Mic***.
   In Steam or a game, choose the same device. Turn off Discord's noise
   suppression / Krisp if sounds get cut.
4. Use **Preferences** to choose which physical mic is mixed in, which output
   you hear sounds on, and the *Stop all* hotkey.

| Control | Action |
|---|---|
| Double-click / Enter | Play the selected sound |
| Space | Pause / resume |
| ↑ ↓ | Move the selection |
| Delete | Remove the sound from the library (files are never touched) |
| Ctrl+F | Focus search |
| 🔊+🎤 / 🔊 / 🎤 (bottom right) | Speakers + Mic / Speakers only / Mic only |

**Command line and environment:**

- `--hidden`: start minimised to the tray (useful for autostart).
- `SOUNDPLAYER_BACKEND=wayland|x11`: force a GUI backend. The default is X11
  (XWayland) when `DISPLAY` is set, because winit's native Wayland backend
  doesn't yet support drag & drop or hiding the window to the tray.
  Hotkeys and audio work the same either way.
- `RUST_LOG=debug`: verbose logging.

Starting the app a second time just brings the running window to the front.

**Config:** `~/.config/soundplayer/config.toml`. It's saved automatically,
in the background and atomically. Besides what the UI sets, you can edit
`cache_mb` (decoded-clip RAM budget, default 512) and `latency_frames`
(PipeWire quantum the streams ask for, default 256 = 5.3 ms).

## Updates

Every push to `main` that changes code is built into an AppImage by GitHub
Actions and published as the
[`continuous` release](https://github.com/cloaker78/soundplayer/releases/tag/continuous).
The app checks that release 15 seconds after it starts and every 6 hours after
that. It compares the release's commit with the commit it was built from, and
acts only when GitHub says the release is newer, so it never downgrades:

- **AppImage:** the new build is downloaded next to the running file, checked
  (size, SHA-256, AppImage header) and swapped in atomically. The status bar then
  shows **⬆ Update installed** with a **Restart** button. If you don't restart,
  the new version starts next time. The AppImage has to sit in a folder you can
  write to.
- **Source build:** the status bar shows how many new commits there are (hover
  for the list). Update with `git pull && cargo build --release`.

**Preferences → Updates** turns the automatic checks off, or checks right
away. The checks only talk to GitHub.

---

## Architecture

```
src/
├── main.rs            startup/shutdown, single instance, signals, eframe launch
├── config.rs          serde/TOML model, background atomic saver
├── events.rs          UiEvent channel + repaint/Show/Quit waker
├── ui.rs              egui app: menu bar, sidebar, table, transport, dialogs, drag & drop
├── tray.rs            ksni StatusNotifierItem (Show / Stop all / Quit)
├── update.rs          GitHub release check, AppImage download + atomic swap, restart
├── audio/
│   ├── mod.rs         Controller (play/stop/seek/volume/mode), LRU clip cache, loader threads
│   ├── engine.rs      lock-free real-time mixer shared by both PipeWire streams
│   ├── decoder.rs     symphonia (rusty_aac for MP4 AAC) → stereo f32 → rubato → 48 kHz
│   └── opus.rs        Ogg Opus via ogg + opus-rs (symphonia has no Opus decoder)
├── pw/
│   └── mod.rs         PipeWire thread: virtual mic, streams, registry, link management
└── hotkeys/
    ├── mod.rs         evdev scanner / per-device readers / dispatcher, capture mode
    └── keys.rs        Hotkey type, modifier handling, key names
build.rs               stamps the binary with its git commit (read from .git, no git binary)
packaging/             desktop file, icon, build-appimage.sh
.github/workflows/     appimage.yml: build, test, package and publish on every push to main
```

### Audio graph

```
 soundboard  ──► soundplayer_speakers (stream) ──► your headphones   (auto-routed by WirePlumber)
   engine    ──► soundplayer_mic_feed (stream) ─┐
                                                ▼
 physical mic ────────────────────────► Soundplayer Virtual Mic  (Audio/Source/Virtual, null-audio-sink)
                                                │
                                                └──► Discord / Steam / game
```

- The virtual mic is a `support.null-audio-sink` node created by this
  process with `object.linger = false`, so PipeWire removes it if the app dies.
  On a normal exit or SIGINT/SIGTERM/SIGHUP the app removes links, streams
  and the node explicitly.
- The app makes the links itself (`link-factory`). The physical mic is linked
  only while something is recording from the virtual mic, so your mic isn't
  kept open for nothing. Mic choice: the one set in Preferences, else the
  system default source (never the virtual mic itself).
- If PipeWire restarts, the app reconnects and rebuilds everything.

### Real-time path

- `Engine` holds the current voice in an `ArcSwapOption` plus a few atomics.
  The PipeWire `process` callbacks never lock, allocate or do I/O. They copy
  samples, apply a smoothed gain (cubic volume taper × mode gate) and handle
  fades. Each stream has its own cursor, so Speakers and Mic stay
  sample-aligned while muting one leaves the other unaffected.
- Clips are fully decoded ahead of time. After the first play (or the
  background preload), a trigger is just a pointer swap. A sound not yet in
  the cache is decoded on a dedicated high-priority loader thread (mp3/ogg/flac
  take about 1–4 ms per second of audio in release builds).

### Threads

| Thread | Job |
|---|---|
| main | winit/egui event loop |
| `pipewire` | PipeWire main loop: registry, links, stream callbacks |
| `loader-play`, `loader-bg` | decode on trigger / preload the library and learn durations |
| `hotkey-scan`, `hotkey-dev` ×N, `hotkey-dispatch` | find keyboards, read events, match bindings |
| `updater` | release checks and AppImage downloads (sleeps between checks) |
| tray, config saver, signal handler, instance listener | small helpers |

The GUI, hotkeys and tray all call the same cheap-to-clone `Controller`, so a
hotkey never waits for the GUI thread (which may be hidden or throttled).

### Dependencies (all Rust)

The one process the app ever starts is its own updated AppImage, when you
click **Restart** after an update.

`eframe`/`egui`/`egui_extras` (GUI) · `pipewire` (audio graph) · `symphonia`,
`ogg`, `opus-rs`, `rusty_aac` (decoding) · `rubato` (resampling) · `arc-swap` (lock-free
voice) · `evdev` (hotkeys) · `ksni` (tray) · `rfd` via the XDG portal (file
dialogs) · `serde`, `toml`, `directories` (config) · `signal-hook`,
`crossbeam-channel`, `log`, `env_logger`, `anyhow`, `libc` · `ureq` with
rustls, `sha2` (updates).

## Tests

```bash
cargo test --release
```

The commands below run live end-to-end tests. Each one needs the app closed.
The first plays a tone in *Mic only* mode, records the virtual mic with
`pw-record` (test-only) and checks the tone arrives. The second decodes every
audio file in a folder:

```bash
cargo test --release -- --ignored live_virtual_mic --nocapture
```

```bash
SOUNDPLAYER_TEST_DIR=~/Music/sounds cargo test --release -- --ignored decode_dir --nocapture
```

This one asks GitHub what the updater would do for the current build. It only
reads, unless you set the variables described in `src/update.rs`:

```bash
cargo test --release -- --ignored live_update_check --nocapture
```

## License

MIT, see [LICENSE](LICENSE).

Soundplayer is an independent project. It is not affiliated with or endorsed
by Soundpad or its developer, Leppsoft.
