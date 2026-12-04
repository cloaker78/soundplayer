//! The egui window: categories sidebar, dense sound table, transport bar.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use egui::{Align, Align2, Color32, Id, Key, Layout, RichText, Sense, Ui};
use egui_extras::{Column, TableBuilder};

use crate::audio::Controller;
use crate::audio::decoder;
use crate::audio::engine::{OutputMode, PlaybackState, SAMPLE_RATE};
use crate::config::{self, Category, Config, Sound};
use crate::events::{Notifier, UiEvent, Wake};
use crate::hotkeys::{Action, Hotkey, HotkeyManager, KEY_ESC};
use crate::pw::{DeviceInfo, DeviceList, PwHandle, VMIC_DESC};
use crate::update::{self, Status as UpdateStatus, UpdateState, Updater};

#[derive(Clone, Copy, PartialEq, Eq)]
enum HotkeyTarget {
    Sound(u64),
    Stop,
}

enum Dialog {
    SetHotkey { target: HotkeyTarget, captured: Option<Hotkey> },
    RenameSound { id: u64, text: String },
    NewCategory { text: String },
    RenameCategory { id: u64, text: String },
    DeleteCategory { id: u64 },
}

pub struct SoundplayerApp {
    cfg: Config,
    controller: Controller,
    hotkeys: HotkeyManager,
    updater: Updater,
    pw: Arc<PwHandle>,
    notifier: Notifier,
    events: Receiver<UiEvent>,
    wake: Receiver<Wake>,
    tray_available: bool,
    /// Running on X11/XWayland (window can be hidden); false on native Wayland.
    x11: bool,
    quitting: bool,
    hidden: bool,

    selected_category: Option<u64>,
    selected_sound: Option<u64>,
    search: String,
    devices: DeviceList,
    pw_error: Option<String>,
    hotkey_warning: String,
    update: UpdateState,
    message: Option<(String, bool, Instant)>,
    dialog: Option<Dialog>,
    show_prefs: bool,
    scroll_to_selected: bool,
    dirty: bool,
}

pub struct AppParts {
    pub cfg: Config,
    pub controller: Controller,
    pub hotkeys: HotkeyManager,
    pub updater: Updater,
    pub pw: Arc<PwHandle>,
    pub notifier: Notifier,
    pub events: Receiver<UiEvent>,
    pub wake: Receiver<Wake>,
    pub tray_available: bool,
    pub x11: bool,
    pub start_hidden: bool,
}

fn fmt_time(ms: u64) -> String {
    let s = ms / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

fn frames_to_ms(frames: u64) -> u64 {
    frames * 1000 / SAMPLE_RATE as u64
}

impl SoundplayerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, p: AppParts) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(6.0, 2.0);
        cc.egui_ctx.set_global_style(style);
        p.notifier.set_context(Some(cc.egui_ctx.clone()));
        if p.start_hidden && p.tray_available && p.x11 {
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        let app = Self {
            cfg: p.cfg,
            controller: p.controller,
            hotkeys: p.hotkeys,
            updater: p.updater,
            pw: p.pw,
            notifier: p.notifier,
            events: p.events,
            wake: p.wake,
            tray_available: p.tray_available,
            x11: p.x11,
            quitting: false,
            hidden: p.start_hidden && p.tray_available && p.x11,
            selected_category: None,
            selected_sound: None,
            search: String::new(),
            devices: DeviceList::default(),
            pw_error: None,
            hotkey_warning: String::new(),
            update: UpdateState::default(),
            message: None,
            dialog: None,
            show_prefs: false,
            scroll_to_selected: false,
            dirty: false,
        };
        app.sync_library();
        app.sync_hotkeys();
        app
    }

    // ---- state plumbing ------------------------------------------------------

    fn sync_library(&self) {
        let lib: Vec<(u64, PathBuf, bool)> =
            self.cfg.sounds.iter().map(|s| (s.id, s.path.clone(), s.duration_ms.is_none())).collect();
        self.controller.set_library(&lib);
    }

    fn sync_hotkeys(&self) {
        let mut b: Vec<(Hotkey, Action)> =
            self.cfg.sounds.iter().filter_map(|s| s.hotkey.map(|h| (h, Action::Play(s.id)))).collect();
        if let Some(h) = self.cfg.stop_hotkey {
            b.push((h, Action::StopAll));
        }
        self.hotkeys.set_bindings(b);
    }

    fn info(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), false, Instant::now()));
    }

    fn error(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), true, Instant::now()));
    }

    fn title_of(&self, id: u64) -> String {
        self.cfg.sound(id).map(|s| s.title.clone()).unwrap_or_default()
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                UiEvent::SoundDuration { id, ms } => {
                    if let Some(s) = self.cfg.sound_mut(id)
                        && s.duration_ms != Some(ms)
                    {
                        s.duration_ms = Some(ms);
                        self.dirty = true;
                    }
                }
                UiEvent::SoundError { id, msg } => {
                    let t = self.title_of(id);
                    self.error(format!("Cannot play \"{t}\": {msg}"));
                }
                UiEvent::Devices(d) => self.devices = d,
                UiEvent::PipeWireStatus(r) => self.pw_error = r.err(),
                UiEvent::HotkeyCaptured(hk) => {
                    if let Some(Dialog::SetHotkey { captured, .. }) = &mut self.dialog {
                        if hk.key == KEY_ESC && !(hk.ctrl || hk.shift || hk.alt || hk.meta) {
                            self.dialog = None;
                        } else {
                            *captured = Some(hk);
                            // Keep listening so the user can try another combo.
                            self.hotkeys.begin_capture();
                        }
                    }
                }
                UiEvent::HotkeyStatus(s) => self.hotkey_warning = s,
                UiEvent::AddPaths { paths, category } => self.add_paths(&paths, category),
                UiEvent::Update(s) => self.update = s,
            }
        }
        while let Ok(w) = self.wake.try_recv() {
            match w {
                Wake::Show => {
                    self.hidden = false;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Wake::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        if self.dirty {
            self.dirty = false;
            config::save(&self.cfg);
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.hidden = true;
        if self.x11 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        } else {
            // Native Wayland can't hide windows; minimise instead.
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
    }

    // ---- library operations --------------------------------------------------

    fn add_paths(&mut self, paths: &[PathBuf], category: Option<u64>) {
        let mut files = Vec::new();
        for p in paths {
            collect_audio(p, &mut files, 0);
        }
        let known: std::collections::HashMap<PathBuf, u64> =
            self.cfg.sounds.iter().map(|s| (s.path.clone(), s.id)).collect();
        let mut added = 0;
        let mut seen = HashSet::new();
        for f in files {
            if !seen.insert(f.clone()) {
                continue;
            }
            if let Some(&id) = known.get(&f) {
                // Already in the library: just file it under the category.
                if let (Some(c), Some(s)) = (category, self.cfg.sound_mut(id))
                    && !s.categories.contains(&c)
                {
                    s.categories.push(c);
                }
                continue;
            }
            let id = self.cfg.alloc_id();
            let title = f.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Untitled".into());
            self.cfg.sounds.push(Sound {
                id,
                path: f,
                title,
                duration_ms: None,
                hotkey: None,
                categories: category.into_iter().collect(),
            });
            added += 1;
        }
        if added > 0 {
            self.info(format!("Added {added} sound{}", if added == 1 { "" } else { "s" }));
        } else if paths.iter().any(|p| p.is_dir() || decoder::is_supported(p)) {
            self.info("Nothing new to add");
        } else {
            self.error("No supported audio files (mp3, wav, ogg, flac, opus, m4a)");
        }
        self.dirty = true;
        self.sync_library();
    }

    fn remove_sound(&mut self, id: u64) {
        self.cfg.sounds.retain(|s| s.id != id);
        if self.selected_sound == Some(id) {
            self.selected_sound = None;
        }
        if self.controller.state().sound_id == Some(id) {
            self.controller.stop();
        }
        self.dirty = true;
        self.sync_library();
        self.sync_hotkeys();
    }

    fn visible_sounds(&self) -> Vec<u64> {
        let needle = self.search.trim().to_lowercase();
        self.cfg
            .sounds
            .iter()
            .filter(|s| self.selected_category.is_none_or(|c| s.categories.contains(&c)))
            .filter(|s| needle.is_empty() || s.title.to_lowercase().contains(&needle))
            .map(|s| s.id)
            .collect()
    }

    fn open_file_dialog(&self, folders: bool) {
        let notifier = self.notifier.clone();
        let category = self.selected_category;
        // Runs the (portal) dialog off the UI thread so the window keeps painting.
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new().set_title(if folders { "Add folder" } else { "Add sounds" });
            let paths = if folders {
                dialog.pick_folders()
            } else {
                dialog.add_filter("Audio", decoder::EXTENSIONS).add_filter("All files", &["*"]).pick_files()
            };
            if let Some(paths) = paths {
                notifier.send(UiEvent::AddPaths { paths, category });
            }
        });
    }

    fn play_selected_or_first(&mut self, visible: &[u64]) {
        let id = self.selected_sound.filter(|id| visible.contains(id)).or_else(|| visible.first().copied());
        if let Some(id) = id {
            self.selected_sound = Some(id);
            self.controller.play(id);
        }
    }

    // ---- panels ----------------------------------------------------------------

    fn menu_bar(&mut self, ui: &mut Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui.button("Add sounds…").clicked() {
                    self.open_file_dialog(false);
                    ui.close();
                }
                if ui.button("Add folder…").clicked() {
                    self.open_file_dialog(true);
                    ui.close();
                }
                ui.separator();
                if self.tray_available && ui.button("Hide to tray").clicked() {
                    self.hide_to_tray(ui.ctx());
                    ui.close();
                }
                if ui.button("Quit").clicked() {
                    self.quitting = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    ui.close();
                }
            });
            if ui.button("Preferences").clicked() {
                self.show_prefs = true;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.search.is_empty() && ui.small_button("🗙").clicked() {
                    self.search.clear();
                }
                let search = egui::TextEdit::singleline(&mut self.search).hint_text("🔍 Search").desired_width(220.0);
                let r = ui.add(search);
                if ui.input(|i| i.modifiers.command && i.key_pressed(Key::F)) {
                    r.request_focus();
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.label(RichText::new("Categories").strong());
        ui.separator();
        let total = self.cfg.sounds.len();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if ui.selectable_label(self.selected_category.is_none(), format!("All Sounds ({total})")).clicked() {
                self.selected_category = None;
            }
            let cats: Vec<Category> = self.cfg.categories.clone();
            for c in cats {
                let n = self.cfg.sounds.iter().filter(|s| s.categories.contains(&c.id)).count();
                let r = ui.selectable_label(self.selected_category == Some(c.id), format!("{} ({n})", c.name));
                if r.clicked() {
                    self.selected_category = Some(c.id);
                }
                r.context_menu(|ui| {
                    if ui.button("Rename…").clicked() {
                        self.dialog = Some(Dialog::RenameCategory { id: c.id, text: c.name.clone() });
                        ui.close();
                    }
                    if ui.button("Delete…").clicked() {
                        self.dialog = Some(Dialog::DeleteCategory { id: c.id });
                        ui.close();
                    }
                });
            }
            ui.add_space(6.0);
            if ui.button("➕ New category").clicked() {
                self.dialog = Some(Dialog::NewCategory { text: String::new() });
            }
        });
    }

    fn transport(&mut self, ui: &mut Ui, st: PlaybackState, visible: &[u64]) {
        ui.add_space(3.0);
        ui.horizontal(|ui| {
            let play_label = if st.playing() { "⏸" } else { "▶" };
            if ui
                .button(RichText::new(play_label).size(16.0))
                .on_hover_text("Play / Pause (Enter plays selection)")
                .clicked()
            {
                if st.active() {
                    self.controller.set_paused(!st.paused);
                } else {
                    self.play_selected_or_first(visible);
                }
            }
            if ui.button(RichText::new("⏹").size(16.0)).on_hover_text("Stop all sounds").clicked() {
                self.controller.stop();
            }

            let pos_ms = if st.active() { frames_to_ms(st.pos_frames) } else { 0 };
            let total_ms = if st.active() { frames_to_ms(st.total_frames) } else { 0 };
            ui.label(RichText::new(format!("{} / {}", fmt_time(pos_ms), fmt_time(total_ms))).monospace());

            // Right side first (fixed width), scrubber takes the rest.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for mode in OutputMode::ALL.iter().rev() {
                    let (icon, tip) = match mode {
                        OutputMode::SpeakersAndMic => ("🔊+🎤", "Play on speakers + mic"),
                        OutputMode::SpeakersOnly => ("🔊", "Play on speakers only"),
                        OutputMode::MicOnly => ("🎤", "Play on mic only"),
                    };
                    let r = ui.selectable_label(self.cfg.mode == *mode, icon).on_hover_text(tip);
                    if r.clicked() && self.cfg.mode != *mode {
                        self.cfg.mode = *mode;
                        self.controller.set_mode(*mode);
                        self.dirty = true;
                    }
                }
                ui.separator();
                let mut vol = self.cfg.volume * 100.0;
                let r = ui.add(egui::Slider::new(&mut vol, 0.0..=100.0).show_value(false).trailing_fill(true));
                if r.changed() {
                    self.cfg.volume = vol / 100.0;
                    self.controller.set_volume(self.cfg.volume);
                    self.dirty = true;
                }
                ui.label(format!("🔈 {:>3.0}%", vol));
                ui.separator();

                let mut frac = st.fraction();
                ui.spacing_mut().slider_width = ui.available_width().max(60.0);
                let r = ui.add_enabled(
                    st.active(),
                    egui::Slider::new(&mut frac, 0.0..=1.0).show_value(false).trailing_fill(true),
                );
                if r.changed() {
                    self.controller.seek(frac);
                }
            });
        });
        ui.add_space(2.0);

        // Status line.
        ui.horizontal(|ui| {
            let (vm_text, vm_color) = match (&self.pw_error, self.devices.vmic_present, self.devices.vmic_in_use) {
                (Some(e), _, _) => (format!("PipeWire: {e}"), Color32::from_rgb(230, 90, 80)),
                (None, false, _) => ("Virtual mic: starting…".to_string(), Color32::GRAY),
                (None, true, true) => (
                    format!(
                        "🎤 {VMIC_DESC}: in use{}",
                        self.devices.active_mic.as_ref().map(|m| format!(" · mixing {m}")).unwrap_or_default()
                    ),
                    Color32::from_rgb(110, 200, 120),
                ),
                (None, true, false) => {
                    (format!("🎤 {VMIC_DESC}: ready (select it as input in Discord/games)"), Color32::GRAY)
                }
            };
            ui.label(RichText::new(vm_text).small().color(vm_color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.update_indicator(ui);
                if let Some((msg, is_err, at)) = &self.message
                    && at.elapsed() < Duration::from_secs(8)
                {
                    let color = if *is_err { Color32::from_rgb(230, 90, 80) } else { Color32::LIGHT_GRAY };
                    ui.label(RichText::new(msg).small().color(color));
                }
                if !self.hotkey_warning.is_empty() {
                    ui.label(RichText::new("⚠ hotkeys disabled").small().color(Color32::from_rgb(230, 170, 60)))
                        .on_hover_text(&self.hotkey_warning);
                }
            });
        });
        ui.add_space(2.0);
    }

    /// Status-bar note about a new version; nothing while up to date.
    fn update_indicator(&mut self, ui: &mut Ui) {
        let new = new_commits(self.update.behind_by);
        match &self.update.status {
            UpdateStatus::Downloading(f) => {
                ui.label(RichText::new(format!("⬇ Updating… {:.0}%", f * 100.0)).small().color(Color32::GRAY));
            }
            UpdateStatus::Installed => {
                if ui.small_button("Restart").on_hover_text("Restart now to run the new version").clicked() {
                    self.restart_for_update(ui.ctx());
                }
                ui.label(
                    RichText::new(format!("⬆ Update installed ({new})"))
                        .small()
                        .color(Color32::from_rgb(110, 200, 120)),
                )
                .on_hover_text(self.commit_list());
            }
            UpdateStatus::Available => {
                let tip = format!(
                    "This copy was built from source, so it can't update itself.\n\
                     Run \"git pull && cargo build --release\", or switch to the AppImage, \
                     which updates itself.\n\n{}",
                    self.commit_list()
                );
                ui.label(RichText::new(format!("⬆ {new} on GitHub")).small().color(Color32::from_rgb(110, 170, 230)))
                    .on_hover_text(tip);
            }
            UpdateStatus::Failed(e) if self.update.behind_by > 0 => {
                ui.label(RichText::new("⚠ update failed").small().color(Color32::from_rgb(230, 170, 60)))
                    .on_hover_text(e);
            }
            _ => {}
        }
    }

    fn commit_list(&self) -> String {
        let mut text: String = self.update.commits.iter().map(|c| format!("• {c}\n")).collect();
        let more = self.update.behind_by as usize - self.update.commits.len().min(self.update.behind_by as usize);
        if more > 0 {
            text.push_str(&format!("…and {more} more\n"));
        }
        text.trim_end().to_string()
    }

    fn restart_for_update(&mut self, ctx: &egui::Context) {
        update::request_restart();
        self.quitting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn table(&mut self, ui: &mut Ui, st: PlaybackState, visible: &[u64]) {
        if visible.is_empty() {
            ui.centered_and_justified(|ui| {
                let text = if self.cfg.sounds.is_empty() {
                    "Drag audio files or folders here, or use File ▶ Add sounds…"
                } else if !self.search.is_empty() {
                    "No sounds match the search."
                } else {
                    "This category is empty. Right-click a sound in All Sounds ▶ Categories."
                };
                ui.label(RichText::new(text).color(Color32::GRAY));
            });
            return;
        }

        let playing_id = st.active().then_some(st.sound_id).flatten();
        let row_h = 20.0;
        let mut action: Option<RowAction> = None;
        let scroll_row = if self.scroll_to_selected {
            self.scroll_to_selected = false;
            self.selected_sound.and_then(|id| visible.iter().position(|v| *v == id))
        } else {
            None
        };

        let mut builder = TableBuilder::new(ui)
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(44.0))
            .column(Column::remainder().at_least(160.0).clip(true))
            .column(Column::exact(150.0).clip(true))
            .column(Column::exact(64.0));
        if let Some(r) = scroll_row {
            builder = builder.scroll_to_row(r, None);
        }
        builder
            .header(22.0, |mut h| {
                h.col(|ui| {
                    ui.strong("#");
                });
                h.col(|ui| {
                    ui.strong("Title");
                });
                h.col(|ui| {
                    ui.strong("Hotkey");
                });
                h.col(|ui| {
                    ui.strong("Duration");
                });
            })
            .body(|body| {
                body.rows(row_h, visible.len(), |mut row| {
                    let idx = row.index();
                    let id = visible[idx];
                    let Some(s) = self.cfg.sound(id) else { return };
                    row.set_selected(self.selected_sound == Some(id));
                    let is_playing = playing_id == Some(id);
                    row.col(|ui| {
                        if is_playing {
                            ui.label(RichText::new("▶").color(Color32::from_rgb(110, 200, 120)));
                        } else {
                            ui.label(RichText::new(format!("{}", idx + 1)).color(Color32::GRAY));
                        }
                    });
                    row.col(|ui| {
                        let mut t = RichText::new(&s.title);
                        if is_playing {
                            t = t.color(Color32::from_rgb(140, 220, 150));
                        }
                        ui.add(egui::Label::new(t).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        let txt = s.hotkey.map(|h| h.label()).unwrap_or_default();
                        ui.add(egui::Label::new(RichText::new(txt).monospace()).truncate().selectable(false));
                    });
                    row.col(|ui| {
                        let txt = s.duration_ms.map(fmt_time).unwrap_or_else(|| "…".into());
                        ui.label(RichText::new(txt).monospace());
                    });
                    let r = row.response();
                    if r.double_clicked() {
                        action = Some(RowAction::Play(id));
                    } else if r.clicked() || r.secondary_clicked() {
                        action = Some(RowAction::Select(id));
                    }
                    let in_category = self.selected_category;
                    let categories = &self.cfg.categories;
                    let member_of = &s.categories;
                    let has_hotkey = s.hotkey.is_some();
                    r.context_menu(|ui| {
                        if ui.button("▶ Play").clicked() {
                            action = Some(RowAction::Play(id));
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("⌨ Set hotkey…").clicked() {
                            action = Some(RowAction::SetHotkey(id));
                            ui.close();
                        }
                        if has_hotkey && ui.button("Clear hotkey").clicked() {
                            action = Some(RowAction::ClearHotkey(id));
                            ui.close();
                        }
                        if ui.button("Rename…").clicked() {
                            action = Some(RowAction::Rename(id));
                            ui.close();
                        }
                        if !categories.is_empty() {
                            ui.menu_button("Categories", |ui| {
                                for c in categories {
                                    let mut on = member_of.contains(&c.id);
                                    if ui.checkbox(&mut on, &c.name).changed() {
                                        action = Some(RowAction::ToggleCategory(id, c.id));
                                    }
                                }
                            });
                        }
                        ui.separator();
                        if let Some(c) = in_category
                            && ui.button("Remove from this category").clicked()
                        {
                            action = Some(RowAction::ToggleCategory(id, c));
                            ui.close();
                        }
                        if ui.button("🗑 Remove from Soundplayer").clicked() {
                            action = Some(RowAction::Remove(id));
                            ui.close();
                        }
                    });
                });
            });

        match action {
            Some(RowAction::Play(id)) => {
                self.selected_sound = Some(id);
                self.controller.play(id);
            }
            Some(RowAction::Select(id)) => self.selected_sound = Some(id),
            Some(RowAction::SetHotkey(id)) => self.start_hotkey_dialog(HotkeyTarget::Sound(id)),
            Some(RowAction::ClearHotkey(id)) => {
                if let Some(s) = self.cfg.sound_mut(id) {
                    s.hotkey = None;
                }
                self.dirty = true;
                self.sync_hotkeys();
            }
            Some(RowAction::Rename(id)) => {
                let text = self.title_of(id);
                self.dialog = Some(Dialog::RenameSound { id, text });
            }
            Some(RowAction::ToggleCategory(id, c)) => {
                if let Some(s) = self.cfg.sound_mut(id) {
                    if let Some(i) = s.categories.iter().position(|x| *x == c) {
                        s.categories.remove(i);
                    } else {
                        s.categories.push(c);
                    }
                }
                self.dirty = true;
            }
            Some(RowAction::Remove(id)) => self.remove_sound(id),
            None => {}
        }
    }

    fn keyboard(&mut self, ctx: &egui::Context, visible: &[u64]) {
        if ctx.egui_wants_keyboard_input() || self.dialog.is_some() {
            return;
        }
        let (enter, del, up, down, space) = ctx.input(|i| {
            (
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Delete),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::Space),
            )
        });
        if enter {
            self.play_selected_or_first(visible);
        }
        if space {
            let st = self.controller.state();
            if st.active() {
                self.controller.set_paused(!st.paused);
            }
        }
        if del && let Some(id) = self.selected_sound {
            self.remove_sound(id);
        }
        if (up || down) && !visible.is_empty() {
            let cur = self.selected_sound.and_then(|id| visible.iter().position(|v| *v == id));
            let next = match (cur, down) {
                (None, _) => 0,
                (Some(i), true) => (i + 1).min(visible.len() - 1),
                (Some(i), false) => i.saturating_sub(1),
            };
            self.selected_sound = Some(visible[next]);
            self.scroll_to_selected = true;
        }
    }

    // ---- dialogs ---------------------------------------------------------------

    fn start_hotkey_dialog(&mut self, target: HotkeyTarget) {
        self.hotkeys.begin_capture();
        self.dialog = Some(Dialog::SetHotkey { target, captured: None });
    }

    fn assign_hotkey(&mut self, target: HotkeyTarget, hk: Option<Hotkey>) {
        if let Some(hk) = hk {
            // A combo maps to exactly one action: steal it from whoever had it.
            for s in &mut self.cfg.sounds {
                if s.hotkey == Some(hk) {
                    s.hotkey = None;
                }
            }
            if self.cfg.stop_hotkey == Some(hk) {
                self.cfg.stop_hotkey = None;
            }
        }
        match target {
            HotkeyTarget::Sound(id) => {
                if let Some(s) = self.cfg.sound_mut(id) {
                    s.hotkey = hk;
                }
            }
            HotkeyTarget::Stop => self.cfg.stop_hotkey = hk,
        }
        self.dirty = true;
        self.sync_hotkeys();
    }

    fn hotkey_owner(&self, hk: Hotkey, target: HotkeyTarget) -> Option<String> {
        if self.cfg.stop_hotkey == Some(hk) && target != HotkeyTarget::Stop {
            return Some("Stop all sounds".into());
        }
        self.cfg
            .sounds
            .iter()
            .find(|s| s.hotkey == Some(hk) && target != HotkeyTarget::Sound(s.id))
            .map(|s| format!("\"{}\"", s.title))
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.dialog.take() else { return };
        let mut keep = true;
        let mut next: Option<Dialog> = None;

        let modal = egui::Modal::new(Id::unique("soundplayer-dialog")).show(ctx, |ui| {
            ui.set_width(360.0);
            match dialog {
                Dialog::SetHotkey { target, captured } => {
                    let what = match target {
                        HotkeyTarget::Sound(id) => format!("\"{}\"", self.title_of(id)),
                        HotkeyTarget::Stop => "Stop all sounds".into(),
                    };
                    ui.heading("Set hotkey");
                    ui.label(format!("Press a key or key combination for {what}."));
                    ui.label(
                        RichText::new("Works globally, also in fullscreen games. Esc cancels.")
                            .small()
                            .color(Color32::GRAY),
                    );
                    ui.add_space(8.0);
                    let shown = captured.map(|h| h.label()).unwrap_or_else(|| "waiting for keys…".into());
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(shown).size(20.0).monospace().strong());
                    });
                    if let Some(owner) = captured.and_then(|h| self.hotkey_owner(h, target)) {
                        ui.label(
                            RichText::new(format!("Currently used by {owner}; saving moves it here."))
                                .small()
                                .color(Color32::from_rgb(230, 170, 60)),
                        );
                    }
                    if !self.hotkey_warning.is_empty() {
                        ui.label(RichText::new(&self.hotkey_warning).small().color(Color32::from_rgb(230, 90, 80)));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add_enabled(captured.is_some(), egui::Button::new("Save")).clicked() {
                            self.assign_hotkey(target, captured);
                            keep = false;
                        }
                        if ui.button("Clear hotkey").clicked() {
                            self.assign_hotkey(target, None);
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    if keep {
                        next = Some(Dialog::SetHotkey { target, captured });
                    }
                }
                Dialog::RenameSound { id, mut text } => {
                    ui.heading("Rename sound");
                    let r = ui.add(egui::TextEdit::singleline(&mut text).desired_width(f32::INFINITY));
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui.button("OK").clicked() || enter) && !text.trim().is_empty() {
                            if let Some(s) = self.cfg.sound_mut(id) {
                                s.title = text.trim().to_string();
                            }
                            self.dirty = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    if keep {
                        next = Some(Dialog::RenameSound { id, text });
                    }
                }
                Dialog::NewCategory { mut text } => {
                    ui.heading("New category");
                    let r =
                        ui.add(egui::TextEdit::singleline(&mut text).hint_text("Name").desired_width(f32::INFINITY));
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui.button("Create").clicked() || enter) && !text.trim().is_empty() {
                            let id = self.cfg.alloc_id();
                            self.cfg.categories.push(Category { id, name: text.trim().to_string() });
                            self.selected_category = Some(id);
                            self.dirty = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    if keep {
                        next = Some(Dialog::NewCategory { text });
                    }
                }
                Dialog::RenameCategory { id, mut text } => {
                    ui.heading("Rename category");
                    let r = ui.add(egui::TextEdit::singleline(&mut text).desired_width(f32::INFINITY));
                    r.request_focus();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    ui.horizontal(|ui| {
                        if (ui.button("OK").clicked() || enter) && !text.trim().is_empty() {
                            if let Some(c) = self.cfg.categories.iter_mut().find(|c| c.id == id) {
                                c.name = text.trim().to_string();
                            }
                            self.dirty = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    if keep {
                        next = Some(Dialog::RenameCategory { id, text });
                    }
                }
                Dialog::DeleteCategory { id } => {
                    let name =
                        self.cfg.categories.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();
                    ui.heading("Delete category");
                    ui.label(format!("Delete \"{name}\"? The sounds stay in All Sounds."));
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() {
                            self.cfg.categories.retain(|c| c.id != id);
                            for s in &mut self.cfg.sounds {
                                s.categories.retain(|c| *c != id);
                            }
                            if self.selected_category == Some(id) {
                                self.selected_category = None;
                            }
                            self.dirty = true;
                            keep = false;
                        }
                        if ui.button("Cancel").clicked() {
                            keep = false;
                        }
                    });
                    if keep {
                        next = Some(Dialog::DeleteCategory { id });
                    }
                }
            }
        });
        if modal.should_close() {
            next = None;
        }
        if next.is_none() {
            self.hotkeys.cancel_capture();
        }
        self.dialog = next;
    }

    fn preferences(&mut self, ctx: &egui::Context) {
        let mut open = self.show_prefs;
        egui::Window::new("Preferences")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                egui::Grid::new("prefs").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("Microphone");
                    let mic = device_combo(
                        ui,
                        "mic",
                        &self.cfg.mic_device,
                        &self.devices.sources,
                        self.devices.default_source.as_deref(),
                    );
                    if let Some(sel) = mic {
                        self.cfg.mic_device = sel.clone();
                        self.pw.set_mic(sel);
                        self.dirty = true;
                    }
                    ui.end_row();

                    ui.label("Headphones / speakers");
                    let out = device_combo(
                        ui,
                        "out",
                        &self.cfg.output_device,
                        &self.devices.sinks,
                        self.devices.default_sink.as_deref(),
                    );
                    if let Some(sel) = out {
                        self.cfg.output_device = sel.clone();
                        self.pw.set_output(sel);
                        self.dirty = true;
                    }
                    ui.end_row();

                    ui.label("Stop all sounds hotkey");
                    ui.horizontal(|ui| {
                        let label = self.cfg.stop_hotkey.map(|h| h.label()).unwrap_or_else(|| "none".into());
                        ui.label(RichText::new(label).monospace());
                        if ui.button("Set…").clicked() {
                            self.start_hotkey_dialog(HotkeyTarget::Stop);
                        }
                        if self.cfg.stop_hotkey.is_some() && ui.button("Clear").clicked() {
                            self.assign_hotkey(HotkeyTarget::Stop, None);
                        }
                    });
                    ui.end_row();

                    ui.label("Close button");
                    if ui
                        .add_enabled(
                            self.tray_available,
                            egui::Checkbox::new(&mut self.cfg.minimize_to_tray, "Minimize to system tray"),
                        )
                        .changed()
                    {
                        self.dirty = true;
                    }
                    ui.end_row();

                    ui.label("Updates");
                    let auto_label = if update::is_appimage() {
                        "Install new versions from GitHub automatically"
                    } else {
                        "Check GitHub for new commits"
                    };
                    if ui.checkbox(&mut self.cfg.auto_update, auto_label).changed() {
                        self.updater.set_auto(self.cfg.auto_update);
                        self.dirty = true;
                    }
                    ui.end_row();

                    ui.label("Version");
                    ui.horizontal(|ui| {
                        let commit =
                            if update::COMMIT.is_empty() { "unknown commit" } else { update::short(update::COMMIT) };
                        let kind = if update::is_appimage() { "AppImage" } else { "source build" };
                        ui.label(
                            RichText::new(format!("{} ({commit}, {kind})", env!("CARGO_PKG_VERSION"))).monospace(),
                        );
                        let busy = matches!(self.update.status, UpdateStatus::Checking | UpdateStatus::Downloading(_));
                        if ui.add_enabled(!busy, egui::Button::new("Check now")).clicked() {
                            self.updater.check_now();
                        }
                    });
                    ui.end_row();

                    ui.label("");
                    let new = new_commits(self.update.behind_by);
                    let (text, color) = match &self.update.status {
                        UpdateStatus::Idle => (String::new(), Color32::GRAY),
                        UpdateStatus::Checking => ("Checking GitHub…".into(), Color32::GRAY),
                        UpdateStatus::UpToDate => ("Up to date".into(), Color32::GRAY),
                        UpdateStatus::Downloading(f) => {
                            (format!("Downloading the update… {:.0}%", f * 100.0), Color32::GRAY)
                        }
                        UpdateStatus::Installed => {
                            (format!("Update installed ({new}). Restart to use it."), Color32::from_rgb(110, 200, 120))
                        }
                        UpdateStatus::Available => {
                            (format!("{new} on GitHub. Pull and rebuild to update."), Color32::from_rgb(110, 170, 230))
                        }
                        UpdateStatus::Failed(e) => {
                            (format!("Update check failed: {e}"), Color32::from_rgb(230, 90, 80))
                        }
                    };
                    ui.horizontal(|ui| {
                        let r = ui.label(RichText::new(text).small().color(color));
                        if !self.update.commits.is_empty() {
                            r.on_hover_text(self.commit_list());
                        }
                        if self.update.status == UpdateStatus::Installed && ui.small_button("Restart").clicked() {
                            self.restart_for_update(ui.ctx());
                        }
                    });
                    ui.end_row();
                });
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "In Discord, Steam or your game, choose \"{VMIC_DESC}\" as the input device. \
                         It carries your microphone plus the soundboard."
                    ))
                    .small()
                    .color(Color32::GRAY),
                );
                ui.label(
                    RichText::new(format!("Config: {}", config::config_path().display())).small().color(Color32::GRAY),
                );
            });
        self.show_prefs = open;
    }

    fn drop_zone(&mut self, ctx: &egui::Context) {
        let (hovering, dropped): (bool, Vec<PathBuf>) = ctx.input(|i| {
            (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect())
        });
        if hovering {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::unique("drop-overlay")));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
            let target = self
                .selected_category
                .and_then(|c| self.cfg.categories.iter().find(|x| x.id == c))
                .map(|c| format!("Drop to add to \"{}\"", c.name))
                .unwrap_or_else(|| "Drop audio files or folders to add them".into());
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                target,
                egui::FontId::proportional(20.0),
                Color32::WHITE,
            );
        }
        if !dropped.is_empty() {
            let cat = self.selected_category;
            self.add_paths(&dropped, cat);
        }
    }
}

enum RowAction {
    Play(u64),
    Select(u64),
    SetHotkey(u64),
    ClearHotkey(u64),
    Rename(u64),
    ToggleCategory(u64, u64),
    Remove(u64),
}

/// Returns `Some(new_selection)` when the user picked something.
fn new_commits(n: u32) -> String {
    if n == 1 { "1 new commit".into() } else { format!("{n} new commits") }
}

fn device_combo(
    ui: &mut Ui,
    id: &str,
    current: &Option<String>,
    list: &[DeviceInfo],
    default: Option<&str>,
) -> Option<Option<String>> {
    let describe = |name: &str| list.iter().find(|d| d.name == name).map(|d| d.description.clone());
    let default_text =
        format!("System default{}", default.and_then(describe).map(|d| format!(" ({d})")).unwrap_or_default());
    let selected_text = match current {
        None => default_text.clone(),
        Some(n) => describe(n).unwrap_or_else(|| format!("{n} (unplugged)")),
    };
    let mut picked = None;
    egui::ComboBox::from_id_salt(id).width(300.0).selected_text(selected_text).show_ui(ui, |ui| {
        if ui.selectable_label(current.is_none(), default_text).clicked() {
            picked = Some(None);
        }
        for d in list {
            if ui.selectable_label(current.as_deref() == Some(&d.name), &d.description).clicked() {
                picked = Some(Some(d.name.clone()));
            }
        }
    });
    picked.filter(|p| p != current)
}

/// Recursively gather supported audio files (sorted, depth-limited).
fn collect_audio(path: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if path.is_dir() {
        if depth > 8 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(path) else { return };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for e in entries {
            collect_audio(&e, out, depth + 1);
        }
    } else if decoder::is_supported(path) {
        out.push(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
    }
}

impl eframe::App for SoundplayerApp {
    /// Runs every frame and also while the window is hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            if self.cfg.minimize_to_tray && self.tray_available {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.hide_to_tray(ctx);
            } else {
                self.quitting = true;
            }
        }

        if !self.hidden && self.controller.state().active() {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let st = self.controller.state();
        let visible = self.visible_sounds();

        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui));
        egui::Panel::bottom("transport").show(ui, |ui| self.transport(ui, st, &visible));
        egui::Panel::left("categories")
            .resizable(true)
            .default_size(180.0)
            .size_range(120.0..=360.0)
            .show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default().show(ui, |ui| self.table(ui, st, &visible));

        self.keyboard(&ctx, &visible);
        self.dialogs(&ctx);
        if self.show_prefs {
            self.preferences(&ctx);
        }
        self.drop_zone(&ctx);
        if self.dirty {
            self.dirty = false;
            config::save(&self.cfg);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.notifier.set_context(None);
        config::save(&self.cfg);
        config::flush();
    }
}

#[cfg(test)]
mod tests {
    /// Every non-ASCII character in this file must exist in the bundled fonts,
    /// otherwise egui renders tofu boxes.
    #[test]
    fn ui_glyphs_exist_in_bundled_fonts() {
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(Default::default(), |_| {});
        let src = include_str!("ui.rs");
        let missing: Vec<char> = src
            .chars()
            .filter(|c| !c.is_ascii())
            .filter(|&c| !ctx.fonts_mut(|f| f.has_glyph(&egui::FontId::proportional(14.0), c)))
            .collect();
        assert!(missing.is_empty(), "glyphs missing from egui fonts: {missing:?}");
    }
}
