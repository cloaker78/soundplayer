//! Hotkey value type + human-readable names for Linux evdev key codes
//! (`linux/input-event-codes.h`). Numpad keys are distinct codes, so
//! "Num 1" and "1" can be bound independently, as in Soundpad on Windows.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Hotkey {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub meta: bool,
    /// evdev key code (`KEY_*`).
    pub key: u16,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Hotkey {
    pub fn new(mods: Mods, key: u16) -> Self {
        Self { ctrl: mods.ctrl, shift: mods.shift, alt: mods.alt, meta: mods.meta, key }
    }

    pub fn label(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.meta {
            s.push_str("Super+");
        }
        s.push_str(&key_name(self.key));
        s
    }
}

pub const KEY_ESC: u16 = 1;

/// Which modifier a key code is, if any.
pub fn modifier_of(code: u16) -> Option<fn(&mut Mods)> {
    match code {
        29 | 97 => Some(|m| m.ctrl = true),
        42 | 54 => Some(|m| m.shift = true),
        56 | 100 => Some(|m| m.alt = true),
        125 | 126 => Some(|m| m.meta = true),
        _ => None,
    }
}

/// Codes that are keyboard keys (as opposed to mouse/joystick buttons).
pub fn is_keyboard_key(code: u16) -> bool {
    (1..0x100).contains(&code) || (0x160..0x2ff).contains(&code)
}

pub fn key_name(code: u16) -> String {
    let fixed = match code {
        1 => "Esc",
        2 => "1",
        3 => "2",
        4 => "3",
        5 => "4",
        6 => "5",
        7 => "6",
        8 => "7",
        9 => "8",
        10 => "9",
        11 => "0",
        12 => "-",
        13 => "=",
        14 => "Backspace",
        15 => "Tab",
        16 => "Q",
        17 => "W",
        18 => "E",
        19 => "R",
        20 => "T",
        21 => "Y",
        22 => "U",
        23 => "I",
        24 => "O",
        25 => "P",
        26 => "[",
        27 => "]",
        28 => "Enter",
        29 => "LCtrl",
        30 => "A",
        31 => "S",
        32 => "D",
        33 => "F",
        34 => "G",
        35 => "H",
        36 => "J",
        37 => "K",
        38 => "L",
        39 => ";",
        40 => "'",
        41 => "`",
        42 => "LShift",
        43 => "\\",
        44 => "Z",
        45 => "X",
        46 => "C",
        47 => "V",
        48 => "B",
        49 => "N",
        50 => "M",
        51 => ",",
        52 => ".",
        53 => "/",
        54 => "RShift",
        55 => "Num *",
        56 => "LAlt",
        57 => "Space",
        58 => "CapsLock",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        69 => "NumLock",
        70 => "ScrollLock",
        71 => "Num 7",
        72 => "Num 8",
        73 => "Num 9",
        74 => "Num -",
        75 => "Num 4",
        76 => "Num 5",
        77 => "Num 6",
        78 => "Num +",
        79 => "Num 1",
        80 => "Num 2",
        81 => "Num 3",
        82 => "Num 0",
        83 => "Num .",
        86 => "<>",
        87 => "F11",
        88 => "F12",
        96 => "Num Enter",
        97 => "RCtrl",
        98 => "Num /",
        99 => "PrintScreen",
        100 => "RAlt",
        102 => "Home",
        103 => "Up",
        104 => "PageUp",
        105 => "Left",
        106 => "Right",
        107 => "End",
        108 => "Down",
        109 => "PageDown",
        110 => "Insert",
        111 => "Delete",
        113 => "Mute",
        114 => "VolumeDown",
        115 => "VolumeUp",
        117 => "Num =",
        119 => "Pause",
        121 => "Num ,",
        125 => "LSuper",
        126 => "RSuper",
        127 => "Menu",
        163 => "NextSong",
        164 => "PlayPause",
        165 => "PrevSong",
        166 => "StopCD",
        183..=194 => return format!("F{}", code - 183 + 13),
        _ => "",
    };
    if fixed.is_empty() { format!("Key {code}") } else { fixed.to_string() }
}
