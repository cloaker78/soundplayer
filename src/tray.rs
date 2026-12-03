//! System tray icon (StatusNotifierItem via `ksni`, D-Bus, no GTK).

use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::{MenuItem, Tray};

use crate::audio::Controller;
use crate::events::{Wake, Waker};

pub struct SoundTray {
    waker: Waker,
    controller: Controller,
}

impl Tray for SoundTray {
    fn id(&self) -> String {
        crate::config::APP_ID.into()
    }

    fn title(&self) -> String {
        "Soundplayer".into()
    }

    fn icon_name(&self) -> String {
        "audio-volume-high".into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Soundplayer".into(),
            description: "Left click: show window".into(),
            ..Default::default()
        }
    }

    /// Left click toggles nothing fancy: it just brings the window back.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.waker.wake(Wake::Show);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Show Soundplayer".into(),
                icon_name: "window-restore".into(),
                activate: Box::new(|t: &mut Self| t.waker.wake(Wake::Show)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Stop all sounds".into(),
                icon_name: "media-playback-stop".into(),
                activate: Box::new(|t: &mut Self| t.controller.stop()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| t.waker.wake(Wake::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Returns `None` when no StatusNotifier host is running (then closing the
/// window quits instead of hiding).
pub fn spawn(waker: Waker, controller: Controller) -> Option<ksni::blocking::Handle<SoundTray>> {
    match (SoundTray { waker, controller }).spawn() {
        Ok(h) => Some(h),
        Err(e) => {
            log::warn!("system tray unavailable: {e}");
            None
        }
    }
}
