//! Keystroke overlay: shows the keys pressed while recording (like "Ctrl + Shift + K") in the video.
//!
//! The keyboard is read from `/dev/input/event*`, which needs membership of the `input` group, and
//! only while a recording with the overlay switched on is running. Nothing is logged or stored: a
//! key is kept in memory for a moment so it can be drawn. By default only shortcuts and navigation
//! keys are shown, so typed text and passwords never reach the video; "show every key" is an
//! explicit choice.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

const EV_KEY: u16 = 1;
const INPUT_EVENT_SIZE: usize = 24; // struct input_event on 64-bit Linux

/// One key going down or up, by Linux evdev key code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub code: u16,
    pub pressed: bool,
}

/// Decodes a buffer of raw `struct input_event`s into key presses and releases (auto-repeat and
/// non-key events are dropped).
pub fn parse_input_events(buf: &[u8]) -> Vec<KeyEvent> {
    buf.as_chunks::<INPUT_EVENT_SIZE>()
        .0
        .iter()
        .filter_map(|ev| {
            let kind = u16::from_le_bytes([ev[16], ev[17]]);
            let code = u16::from_le_bytes([ev[18], ev[19]]);
            let value = i32::from_le_bytes([ev[20], ev[21], ev[22], ev[23]]);
            (kind == EV_KEY && (value == 0 || value == 1)).then_some(KeyEvent {
                code,
                pressed: value == 1,
            })
        })
        .collect()
}

/// The `/dev/input/eventN` files of real keyboards from the text of `/proc/bus/input/devices`: a
/// device handled by `kbd` that can repeat keys (which power buttons and lid switches cannot).
pub fn keyboard_event_paths(devices_text: &str) -> Vec<PathBuf> {
    const EV_KEY_BIT: u64 = 1 << 1;
    const EV_REP_BIT: u64 = 1 << 20;
    devices_text
        .split("\n\n")
        .filter_map(|block| {
            let handlers = block.lines().find_map(|l| l.strip_prefix("H: Handlers="))?;
            if !handlers.split_whitespace().any(|h| h == "kbd") {
                return None;
            }
            let ev = block
                .lines()
                .find_map(|l| l.strip_prefix("B: EV="))
                .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())?;
            if ev & EV_KEY_BIT == 0 || ev & EV_REP_BIT == 0 {
                return None;
            }
            let event = handlers
                .split_whitespace()
                .find(|h| h.starts_with("event"))?;
            Some(PathBuf::from(format!("/dev/input/{event}")))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Modifiers {
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
}

/// Which modifier an evdev code is, if any.
fn modifier_slot(code: u16, mods: &mut Modifiers) -> Option<&mut bool> {
    match code {
        29 | 97 => Some(&mut mods.ctrl),
        56 | 100 => Some(&mut mods.alt),
        42 | 54 => Some(&mut mods.shift),
        125 | 126 => Some(&mut mods.super_key),
        _ => None,
    }
}

/// Fixed names for keys that are not text: shown even without a modifier.
fn special_label(code: u16) -> Option<&'static str> {
    Some(match code {
        1 => "Esc",
        14 => "Backspace",
        15 => "Tab",
        28 | 96 => "Enter",
        57 => "Space",
        102 => "Home",
        103 => "↑",
        104 => "PgUp",
        105 => "←",
        106 => "→",
        107 => "End",
        108 => "↓",
        109 => "PgDn",
        110 => "Insert",
        111 => "Delete",
        99 => "PrtSc",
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
        87 => "F11",
        88 => "F12",
        _ => return None,
    })
}

/// Turns key events into the text to display.
#[derive(Debug, Default)]
pub struct KeyTracker {
    mods: Modifiers,
    show_all_keys: bool,
}

impl KeyTracker {
    pub fn new(show_all_keys: bool) -> Self {
        Self {
            mods: Modifiers::default(),
            show_all_keys,
        }
    }

    /// Feeds one event; returns text to show when it completes something worth showing.
    /// `text_of` names ordinary keys (letters, digits, punctuation) for the current layout.
    pub fn on_event(
        &mut self,
        ev: KeyEvent,
        text_of: impl Fn(u16) -> Option<String>,
    ) -> Option<String> {
        if let Some(slot) = modifier_slot(ev.code, &mut self.mods) {
            *slot = ev.pressed;
            return None;
        }
        if !ev.pressed {
            return None;
        }
        let m = self.mods;
        let command = m.ctrl || m.alt || m.super_key;
        let key = special_label(ev.code)
            .map(str::to_string)
            .or_else(|| text_of(ev.code).map(|t| t.to_uppercase()))?;
        // Space and Backspace are text editing, not shortcuts, unless a modifier is held.
        let is_navigation = !matches!(ev.code, 57 | 14) && special_label(ev.code).is_some();
        if !(command || is_navigation || self.show_all_keys) {
            return None;
        }
        let mut parts = Vec::new();
        if m.ctrl {
            parts.push("Ctrl".to_string());
        }
        if m.alt {
            parts.push("Alt".to_string());
        }
        if m.shift && (command || special_label(ev.code).is_some()) {
            parts.push("Shift".to_string());
        }
        if m.super_key {
            parts.push("Super".to_string());
        }
        parts.push(key);
        Some(parts.join(" + "))
    }
}

/// Reads key events from every keyboard while it lives. Dropping it stops the reader threads.
pub struct KeystrokeMonitor {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    events: Receiver<KeyEvent>,
}

impl KeystrokeMonitor {
    /// Starts reading. Fails with a message the user can act on when no keyboard can be opened.
    pub fn start() -> Result<Self, String> {
        let devices = std::fs::read_to_string("/proc/bus/input/devices")
            .map_err(|e| format!("cannot list input devices: {e}"))?;
        let paths = keyboard_event_paths(&devices);
        let (tx, rx): (Sender<KeyEvent>, Receiver<KeyEvent>) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for path in &paths {
            let Ok(mut file) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(0o4000) // O_NONBLOCK
                .open(path)
            else {
                continue;
            };
            let tx = tx.clone();
            let stop = stop.clone();
            threads.push(std::thread::spawn(move || {
                let mut buf = [0u8; INPUT_EVENT_SIZE * 64];
                while !stop.load(Ordering::Relaxed) {
                    match file.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            for ev in parse_input_events(&buf[..n]) {
                                if tx.send(ev).is_err() {
                                    return;
                                }
                            }
                        }
                        _ => std::thread::sleep(Duration::from_millis(8)),
                    }
                }
            }));
        }
        if threads.is_empty() {
            return Err(if paths.is_empty() {
                "no keyboard was found".to_string()
            } else {
                "keyboards cannot be read: add your user to the \"input\" group and log in again"
                    .to_string()
            });
        }
        Ok(Self {
            stop,
            threads,
            events: rx,
        })
    }

    /// Events received since the last call.
    pub fn drain(&self) -> Vec<KeyEvent> {
        self.events.try_iter().collect()
    }
}

impl Drop for KeystrokeMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// US-legend names for the keys the tests press.
    fn us(code: u16) -> Option<String> {
        Some(
            match code {
                16 => "q",
                30 => "a",
                31 => "s",
                37 => "k",
                46 => "c",
                2 => "1",
                _ => return None,
            }
            .to_string(),
        )
    }

    fn down(code: u16) -> KeyEvent {
        KeyEvent {
            code,
            pressed: true,
        }
    }
    fn up(code: u16) -> KeyEvent {
        KeyEvent {
            code,
            pressed: false,
        }
    }

    #[test]
    fn shortcuts_show_with_their_modifiers_in_a_fixed_order() {
        let mut t = KeyTracker::new(false);
        assert_eq!(
            t.on_event(down(29), us),
            None,
            "a modifier alone shows nothing"
        );
        assert_eq!(t.on_event(down(42), us), None);
        assert_eq!(
            t.on_event(down(37), us).as_deref(),
            Some("Ctrl + Shift + K")
        );
        t.on_event(up(37), us);
        t.on_event(up(42), us);
        assert_eq!(t.on_event(down(46), us).as_deref(), Some("Ctrl + C"));
        t.on_event(up(29), us);
        // Super and Alt.
        let mut t = KeyTracker::new(false);
        t.on_event(down(125), us);
        t.on_event(down(56), us);
        assert_eq!(t.on_event(down(31), us).as_deref(), Some("Alt + Super + S"));
    }

    #[test]
    fn typed_text_never_shows_by_default() {
        let mut t = KeyTracker::new(false);
        for code in [16, 30, 31, 2, 57, 14] {
            assert_eq!(t.on_event(down(code), us), None, "code {code} leaked");
        }
        // Shift alone makes capitals, not a shortcut.
        t.on_event(down(42), us);
        assert_eq!(t.on_event(down(30), us), None);
        t.on_event(up(42), us);
    }

    #[test]
    fn navigation_keys_show_and_every_key_mode_shows_text() {
        let mut t = KeyTracker::new(false);
        assert_eq!(t.on_event(down(1), us).as_deref(), Some("Esc"));
        assert_eq!(t.on_event(down(28), us).as_deref(), Some("Enter"));
        assert_eq!(t.on_event(down(105), us).as_deref(), Some("←"));
        assert_eq!(t.on_event(down(59), us).as_deref(), Some("F1"));

        let mut all = KeyTracker::new(true);
        assert_eq!(all.on_event(down(30), us).as_deref(), Some("A"));
        assert_eq!(all.on_event(down(57), us).as_deref(), Some("Space"));
        assert_eq!(all.on_event(up(30), us), None, "releases never show");
    }

    #[test]
    fn a_released_modifier_stops_counting() {
        let mut t = KeyTracker::new(false);
        t.on_event(down(29), us);
        t.on_event(up(29), us);
        assert_eq!(t.on_event(down(30), us), None);
    }

    #[test]
    fn raw_events_decode_to_key_presses_only() {
        fn raw(kind: u16, code: u16, value: i32) -> Vec<u8> {
            let mut e = vec![0u8; 16];
            e.extend(kind.to_le_bytes());
            e.extend(code.to_le_bytes());
            e.extend(value.to_le_bytes());
            e
        }
        let mut buf = raw(EV_KEY, 30, 1);
        buf.extend(raw(EV_KEY, 30, 2)); // auto-repeat
        buf.extend(raw(0, 0, 0)); // sync
        buf.extend(raw(EV_KEY, 30, 0));
        buf.extend([0u8; 7]); // a torn trailing event
        assert_eq!(parse_input_events(&buf), vec![down(30), up(30)]);
    }

    #[test]
    fn keyboards_are_told_apart_from_buttons_and_mice() {
        let text = "\
I: Bus=0003 Vendor=1c4f Product=5cb6 Version=0110
N: Name=\"USB Keyboard\"
H: Handlers=sysrq kbd leds event2
B: PROP=0
B: EV=120013

I: Bus=0019 Vendor=0000 Product=0001 Version=0000
N: Name=\"Power Button\"
H: Handlers=kbd event0
B: PROP=0
B: EV=3

I: Bus=0003 Vendor=046d Product=c077 Version=0111
N: Name=\"USB Mouse\"
H: Handlers=mouse0 event5
B: PROP=0
B: EV=17

I: Bus=0003 Vendor=1c4f Product=5cb6 Version=0110
N: Name=\"USB Keyboard Keyboard\"
H: Handlers=sysrq kbd event3
B: PROP=0
B: EV=120013
";
        assert_eq!(
            keyboard_event_paths(text),
            vec![
                PathBuf::from("/dev/input/event2"),
                PathBuf::from("/dev/input/event3")
            ]
        );
    }

    /// Starting and stopping the monitor works (or fails with advice the user can act on) on a real
    /// machine; it reads nothing the test does not type.
    #[test]
    fn the_monitor_starts_and_stops_or_explains_why_not() {
        match KeystrokeMonitor::start() {
            Ok(monitor) => {
                let _ = monitor.drain();
                drop(monitor);
            }
            Err(why) => assert!(
                why.contains("input") || why.contains("keyboard"),
                "unhelpful error: {why}"
            ),
        }
    }
}
