//! Display / window enumeration and tiered screen capture.
//!
//! Capture tiers: (1) the GNOME Shell extension bridge (`app.snapshotty.ShellBridge`),
//! (2) XDG desktop portals, (3) `grim`, (4) X11 via `x11rb`. Window lists fall back to AT-SPI2 and
//! X11 EWMH when the extension is not running.

use crate::backend::{command_exists, file_uri_to_path, portal_runtime, run_bytes, run_stdout};
use crate::state::AppContext;
use anyhow::{Context, Result, anyhow, bail};
use image::{Rgba, RgbaImage};
use serde_json::Value as Json;
use snapshotty_core::{DisplayInfo, Point, Rect};
use snapshotty_proto::{
    CliApp, CliDisplay, CliError, CliErrorCode, CliRect, CliWindow, CliWindowOwner,
    DisplayNamedSelector, DisplaySelector, WindowSelector,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat};
use x11rb::protocol::{randr, xfixes, xtest};
use x11rb::rust_connection::RustConnection;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const SHELL_BUS: &str = "app.snapshotty.ShellBridge";
const SHELL_PATH: &str = "/app/snapshotty/ShellBridge";
const OWN_WINDOW_PREFIXES: [&str; 3] = [
    "Snapshotty Overlay",
    "Snapshotty Quick Access",
    "Snapshotty Recording",
];

/// A UI element found under the pointer by the smart-element inspector.
#[derive(Debug, Clone, PartialEq)]
pub struct SmartElementHit {
    pub bounds: Rect,
    pub role: String,
    pub label: Option<String>,
    pub app_name: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Tiny regex engine (no `regex` dependency in this crate): literals, `.`, classes, `* + ?`,
// `^ $`, groups and alternation. Used for `--title` window selectors.
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Atom {
    Char(char),
    Any,
    Class(Vec<(char, char)>, bool),
    Group(Vec<Vec<Item>>),
    Start,
    End,
}

#[derive(Debug, Clone)]
struct Item {
    atom: Atom,
    min: usize,
    max: usize,
}

/// Case-insensitive mini regular expression.
#[derive(Debug, Clone)]
pub struct LiteRegex {
    alts: Vec<Vec<Item>>,
}

fn class_for_escape(c: char) -> Option<(Vec<(char, char)>, bool)> {
    match c {
        'd' => Some((vec![('0', '9')], false)),
        'D' => Some((vec![('0', '9')], true)),
        'w' => Some((vec![('a', 'z'), ('0', '9'), ('_', '_')], false)),
        'W' => Some((vec![('a', 'z'), ('0', '9'), ('_', '_')], true)),
        's' => Some((
            vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
            false,
        )),
        'S' => Some((
            vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
            true,
        )),
        _ => None,
    }
}

fn parse_alts(chars: &[char], idx: &mut usize, in_group: bool) -> Option<Vec<Vec<Item>>> {
    let mut alts: Vec<Vec<Item>> = vec![Vec::new()];
    while *idx < chars.len() {
        let c = chars[*idx];
        *idx += 1;
        let atom = match c {
            '|' => {
                alts.push(Vec::new());
                continue;
            }
            ')' => {
                if in_group {
                    return Some(alts);
                }
                return None;
            }
            '(' => {
                if chars.get(*idx) == Some(&'?') && chars.get(*idx + 1) == Some(&':') {
                    *idx += 2;
                }
                Atom::Group(parse_alts(chars, idx, true)?)
            }
            '^' => Atom::Start,
            '$' => Atom::End,
            '.' => Atom::Any,
            '[' => {
                let mut negate = false;
                if chars.get(*idx) == Some(&'^') {
                    negate = true;
                    *idx += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                loop {
                    let ch = *chars.get(*idx)?;
                    *idx += 1;
                    if ch == ']' && !first {
                        break;
                    }
                    first = false;
                    let lo = if ch == '\\' {
                        let esc = *chars.get(*idx)?;
                        *idx += 1;
                        if let Some((cls, false)) = class_for_escape(esc) {
                            ranges.extend(cls);
                            continue;
                        }
                        esc
                    } else {
                        ch
                    };
                    if chars.get(*idx) == Some(&'-')
                        && chars.get(*idx + 1).is_some_and(|n| *n != ']')
                    {
                        let hi = chars[*idx + 1];
                        *idx += 2;
                        ranges.push((lo, hi));
                    } else {
                        ranges.push((lo, lo));
                    }
                }
                Atom::Class(ranges, negate)
            }
            '\\' => {
                let esc = *chars.get(*idx)?;
                *idx += 1;
                match class_for_escape(esc) {
                    Some((cls, neg)) => Atom::Class(cls, neg),
                    None => Atom::Char(esc),
                }
            }
            '*' | '+' | '?' => return None,
            other => Atom::Char(other),
        };
        let (min, max) = match chars.get(*idx) {
            Some('*') => (0, usize::MAX),
            Some('+') => (1, usize::MAX),
            Some('?') => (0, 1),
            _ => (1, 1),
        };
        if (min, max) != (1, 1) {
            *idx += 1;
            if chars.get(*idx) == Some(&'?') {
                *idx += 1; // lazy marker: treated as greedy (match existence is identical)
            }
        }
        alts.last_mut()?.push(Item { atom, min, max });
    }
    if in_group { None } else { Some(alts) }
}

fn match_alts(alts: &[Vec<Item>], t: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
    alts.iter().any(|seq| match_seq(seq, 0, t, pos, k))
}

fn match_seq(seq: &[Item], i: usize, t: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
    if i == seq.len() {
        return k(pos);
    }
    match_rep(&seq[i], 0, t, pos, &|p| match_seq(seq, i + 1, t, p, k))
}

fn match_rep(
    item: &Item,
    count: usize,
    t: &[char],
    pos: usize,
    next: &dyn Fn(usize) -> bool,
) -> bool {
    if count < item.max
        && match_atom(&item.atom, t, pos, &|p| {
            if p == pos && count >= item.min {
                return false;
            }
            match_rep(item, count + 1, t, p, next)
        })
    {
        return true;
    }
    count >= item.min && next(pos)
}

fn match_atom(atom: &Atom, t: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
    match atom {
        Atom::Char(c) => pos < t.len() && t[pos] == *c && k(pos + 1),
        Atom::Any => pos < t.len() && k(pos + 1),
        Atom::Class(ranges, negate) => {
            pos < t.len()
                && (ranges.iter().any(|(lo, hi)| t[pos] >= *lo && t[pos] <= *hi) != *negate)
                && k(pos + 1)
        }
        Atom::Group(alts) => match_alts(alts, t, pos, k),
        Atom::Start => pos == 0 && k(pos),
        Atom::End => pos == t.len() && k(pos),
    }
}

impl LiteRegex {
    pub fn new(pattern: &str) -> Option<Self> {
        let lowered: Vec<char> = pattern.to_lowercase().chars().collect();
        let mut idx = 0;
        let alts = parse_alts(&lowered, &mut idx, false)?;
        Some(Self { alts })
    }

    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.to_lowercase().chars().collect();
        (0..=chars.len()).any(|start| match_alts(&self.alts, &chars, start, &|_| true))
    }
}

/// Title match: regex (case-insensitive) if the pattern compiles, otherwise a substring test.
fn title_matches(pattern: &str, title: &str) -> bool {
    if title.to_lowercase().contains(&pattern.to_lowercase()) {
        return true;
    }
    LiteRegex::new(pattern).is_some_and(|re| re.is_match(title))
}

// ---------------------------------------------------------------------------------------------
// X11 helper
// ---------------------------------------------------------------------------------------------

struct X11 {
    conn: RustConnection,
    root: u32,
    client_list: u32,
    active_window: u32,
    net_wm_name: u32,
    utf8_string: u32,
    net_wm_pid: u32,
    net_wm_state: u32,
    state_hidden: u32,
}

impl X11 {
    fn connect() -> Option<Self> {
        std::env::var_os("DISPLAY")?;
        let (conn, screen_num) = RustConnection::connect(None).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        let atom = |name: &[u8]| -> Option<u32> {
            Some(conn.intern_atom(false, name).ok()?.reply().ok()?.atom)
        };
        Some(Self {
            root,
            client_list: atom(b"_NET_CLIENT_LIST_STACKING")?,
            active_window: atom(b"_NET_ACTIVE_WINDOW")?,
            net_wm_name: atom(b"_NET_WM_NAME")?,
            utf8_string: atom(b"UTF8_STRING")?,
            net_wm_pid: atom(b"_NET_WM_PID")?,
            net_wm_state: atom(b"_NET_WM_STATE")?,
            state_hidden: atom(b"_NET_WM_STATE_HIDDEN")?,
            conn,
        })
    }

    fn property_u32(&self, win: u32, atom: u32, ty: impl Into<u32>) -> Option<Vec<u32>> {
        let reply = self
            .conn
            .get_property(false, win, atom, ty, 0, u32::MAX / 4)
            .ok()?
            .reply()
            .ok()?;
        Some(reply.value32()?.collect())
    }

    fn property_text(&self, win: u32, atom: u32, ty: u32) -> Option<String> {
        let reply = self
            .conn
            .get_property(false, win, atom, ty, 0, u32::MAX / 4)
            .ok()?
            .reply()
            .ok()?;
        if reply.value.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&reply.value).into_owned())
    }

    fn pointer(&self) -> Option<(i32, i32, u32)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some((
            i32::from(reply.root_x),
            i32::from(reply.root_y),
            u32::from(u16::from(reply.mask)),
        ))
    }

    fn capture(&self, rect: Rect, include_cursor: bool) -> Result<RgbaImage> {
        let geo = self.conn.get_geometry(self.root)?.reply()?;
        let x0 = (rect.x.floor() as i32).clamp(0, i32::from(geo.width) - 1);
        let y0 = (rect.y.floor() as i32).clamp(0, i32::from(geo.height) - 1);
        let x1 = (rect.max_x().ceil() as i32).clamp(x0 + 1, i32::from(geo.width));
        let y1 = (rect.max_y().ceil() as i32).clamp(y0 + 1, i32::from(geo.height));
        let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                x0 as i16,
                y0 as i16,
                w as u16,
                h as u16,
                u32::MAX,
            )?
            .reply()?;
        let setup = self.conn.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == reply.depth)
            .ok_or_else(|| anyhow!("unsupported X11 pixmap depth {}", reply.depth))?;
        let bpp = usize::from(format.bits_per_pixel / 8).max(1);
        let pad = usize::from(setup.bitmap_format_scanline_pad).max(8);
        let stride = ((w as usize * bpp * 8).div_ceil(pad) * pad) / 8;
        let screen = setup
            .roots
            .iter()
            .find(|s| s.root == self.root)
            .ok_or_else(|| anyhow!("X11 root screen missing"))?;
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == screen.root_visual)
            .ok_or_else(|| anyhow!("X11 root visual missing"))?;
        let little = setup.image_byte_order == x11rb::protocol::xproto::ImageOrder::LSB_FIRST;
        let shift = |mask: u32| if mask == 0 { 0 } else { mask.trailing_zeros() };
        let (rs, gs, bs) = (
            shift(visual.red_mask),
            shift(visual.green_mask),
            shift(visual.blue_mask),
        );
        let mut img = RgbaImage::new(w, h);
        for row in 0..h as usize {
            for col in 0..w as usize {
                let off = row * stride + col * bpp;
                let Some(bytes) = reply.data.get(off..off + bpp) else {
                    continue;
                };
                let mut px = 0u32;
                if little {
                    for (i, b) in bytes.iter().enumerate().take(4) {
                        px |= u32::from(*b) << (8 * i);
                    }
                } else {
                    for b in bytes.iter().take(4) {
                        px = (px << 8) | u32::from(*b);
                    }
                }
                img.put_pixel(
                    col as u32,
                    row as u32,
                    Rgba([
                        ((px & visual.red_mask) >> rs) as u8,
                        ((px & visual.green_mask) >> gs) as u8,
                        ((px & visual.blue_mask) >> bs) as u8,
                        255,
                    ]),
                );
            }
        }
        if include_cursor {
            self.composite_cursor(&mut img, x0, y0);
        }
        Ok(img)
    }

    fn composite_cursor(&self, img: &mut RgbaImage, origin_x: i32, origin_y: i32) {
        let Ok(cookie) = xfixes::query_version(&self.conn, 4, 0) else {
            return;
        };
        if cookie.reply().is_err() {
            return;
        }
        let Some(cursor) = xfixes::get_cursor_image(&self.conn)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let left = i32::from(cursor.x) - i32::from(cursor.xhot) - origin_x;
        let top = i32::from(cursor.y) - i32::from(cursor.yhot) - origin_y;
        for cy in 0..i32::from(cursor.height) {
            for cx in 0..i32::from(cursor.width) {
                let (px, py) = (left + cx, top + cy);
                if px < 0 || py < 0 || px >= img.width() as i32 || py >= img.height() as i32 {
                    continue;
                }
                let argb = cursor.cursor_image[(cy * i32::from(cursor.width) + cx) as usize];
                let a = (argb >> 24) as f32 / 255.0;
                if a <= 0.0 {
                    continue;
                }
                let src = [(argb >> 16) as u8, (argb >> 8) as u8, argb as u8];
                let dst = img.get_pixel_mut(px as u32, py as u32);
                for (d, &s) in dst.0[..3].iter_mut().zip(&src) {
                    // Cursor pixels are premultiplied.
                    *d = (f32::from(s) + f32::from(*d) * (1.0 - a)).min(255.0) as u8;
                }
            }
        }
    }

    fn monitors(&self) -> Vec<DisplayInfo> {
        let Some(reply) = randr::get_monitors(&self.conn, self.root, true)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Vec::new();
        };
        let mut out: Vec<DisplayInfo> = reply
            .monitors
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let name = self
                    .conn
                    .get_atom_name(m.name)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| String::from_utf8_lossy(&r.name).into_owned())
                    .unwrap_or_else(|| format!("Display {}", i + 1));
                let frame = Rect::new(
                    f64::from(m.x),
                    f64::from(m.y),
                    f64::from(m.width),
                    f64::from(m.height),
                );
                DisplayInfo {
                    id: 0,
                    name,
                    frame,
                    work_area: frame,
                    scale: 1.0,
                    is_main: m.primary,
                    refresh_hz: 60.0,
                }
            })
            .collect();
        finalize_display_ids(&mut out);
        out
    }

    fn windows(&self) -> Vec<CliWindow> {
        let ids = self
            .property_u32(self.root, self.client_list, AtomEnum::WINDOW)
            .unwrap_or_default();
        let active = self
            .property_u32(self.root, self.active_window, AtomEnum::WINDOW)
            .and_then(|v| v.first().copied())
            .unwrap_or(0);
        let mut out = Vec::new();
        for win in ids.into_iter().rev() {
            let Some(geo) = self
                .conn
                .get_geometry(win)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let Some(pos) = self
                .conn
                .translate_coordinates(win, self.root, 0, 0)
                .ok()
                .and_then(|c| c.reply().ok())
            else {
                continue;
            };
            let hidden = self
                .property_u32(win, self.net_wm_state, AtomEnum::ATOM)
                .map(|v| v.contains(&self.state_hidden))
                .unwrap_or(false);
            let title = self
                .property_text(win, self.net_wm_name, self.utf8_string)
                .or_else(|| {
                    self.property_text(win, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())
                });
            let class = self
                .property_text(win, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into())
                .map(|raw| {
                    let parts: Vec<&str> = raw.split('\0').filter(|s| !s.is_empty()).collect();
                    (
                        parts
                            .get(1)
                            .or(parts.first())
                            .copied()
                            .unwrap_or("")
                            .to_string(),
                        parts.first().copied().unwrap_or("").to_string(),
                    )
                })
                .unwrap_or_default();
            let pid = self
                .property_u32(win, self.net_wm_pid, AtomEnum::CARDINAL)
                .and_then(|v| v.first().copied())
                .unwrap_or(0) as i32;
            let app_name = if class.0.is_empty() {
                title.clone().unwrap_or_else(|| "Application".into())
            } else {
                class.0.clone()
            };
            out.push(CliWindow {
                id: win,
                title,
                app: CliWindowOwner {
                    name: app_name,
                    bundle_id: (!class.1.is_empty()).then(|| class.1.clone()),
                    pid,
                },
                frame: CliRect::new(
                    f64::from(pos.dst_x),
                    f64::from(pos.dst_y),
                    f64::from(geo.width),
                    f64::from(geo.height),
                ),
                display_id: None,
                is_on_screen: !hidden,
                is_active: win == active,
            });
        }
        out
    }

    fn active_window_id(&self) -> Option<u32> {
        self.property_u32(self.root, self.active_window, AtomEnum::WINDOW)
            .and_then(|v| v.first().copied())
            .filter(|id| *id != 0)
    }

    /// Moves the pointer to the absolute position (`x`, `y`) in root coordinates.
    fn move_pointer(&self, x: i16, y: i16) -> Result<()> {
        xtest::fake_input(
            &self.conn,
            x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
            0, // absolute
            0,
            self.root,
            x,
            y,
            0,
        )?;
        self.conn.flush()?;
        Ok(())
    }

    fn scroll(&self, dy: f64) -> Result<()> {
        let button: u8 = if dy > 0.0 { 5 } else { 4 };
        let clicks = ((dy.abs() / 40.0).round() as usize).clamp(1, 120);
        for _ in 0..clicks {
            xtest::fake_input(
                &self.conn,
                x11rb::protocol::xproto::BUTTON_PRESS_EVENT,
                button,
                0,
                self.root,
                0,
                0,
                0,
            )?;
            xtest::fake_input(
                &self.conn,
                x11rb::protocol::xproto::BUTTON_RELEASE_EVENT,
                button,
                0,
                self.root,
                0,
                0,
                0,
            )?;
        }
        self.conn.flush()?;
        Ok(())
    }
}

fn finalize_display_ids(displays: &mut [DisplayInfo]) {
    displays.sort_by(|a, b| {
        b.is_main
            .cmp(&a.is_main)
            .then(a.frame.x.total_cmp(&b.frame.x))
            .then(a.frame.y.total_cmp(&b.frame.y))
    });
    if !displays.iter().any(|d| d.is_main)
        && let Some(first) = displays.first_mut()
    {
        first.is_main = true;
    }
    for (i, d) in displays.iter_mut().enumerate() {
        d.id = (i + 1) as u32;
    }
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

type MutterMode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type MutterMonitor = (
    (String, String, String, String),
    Vec<MutterMode>,
    HashMap<String, OwnedValue>,
);
type MutterLogical = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(String, String, String, String)>,
    HashMap<String, OwnedValue>,
);
type MutterState = (
    u32,
    Vec<MutterMonitor>,
    Vec<MutterLogical>,
    HashMap<String, OwnedValue>,
);

#[derive(Clone)]
struct AtspiApp {
    bus: String,
    pid: i32,
    name: String,
}

struct RemoteDesktopState {
    rd: ashpd::desktop::remote_desktop::RemoteDesktop,
    session: ashpd::desktop::Session<ashpd::desktop::remote_desktop::RemoteDesktop>,
}

/// Display, window and screen-capture backend shared by overlays, the CLI server and automations.
pub struct DisplayBackend {
    ctx: Arc<AppContext>,
    session: Mutex<Option<Connection>>,
    extension_state: Mutex<Option<(Instant, bool)>>,
    displays_cache: Mutex<Option<(Instant, Vec<DisplayInfo>)>>,
    atspi_conn: Mutex<Option<Connection>>,
    atspi_apps: Mutex<Option<(Instant, Vec<AtspiApp>)>>,
    atspi_windows: Mutex<HashMap<u32, (String, String)>>,
    smart_hit: Mutex<Option<(Instant, Rect, SmartElementHit)>>,
    x11: Mutex<Option<Arc<X11>>>,
    hidden_extensions: Mutex<Vec<String>>,
    icons_hidden: AtomicBool,
    remote_desktop: Mutex<Option<RemoteDesktopState>>,
}

fn is_own_window(title: Option<&str>) -> bool {
    title.is_some_and(|t| OWN_WINDOW_PREFIXES.iter().any(|p| t.starts_with(p)))
}

fn is_x11_session() -> bool {
    std::env::var("XDG_SESSION_TYPE")
        .map(|v| v.eq_ignore_ascii_case("x11"))
        .unwrap_or_else(|_| {
            std::env::var_os("DISPLAY").is_some() && std::env::var_os("WAYLAND_DISPLAY").is_none()
        })
}

fn rect_to_cli(r: Rect) -> CliRect {
    CliRect::new(r.x, r.y, r.width, r.height)
}

fn cli_to_rect(r: CliRect) -> Rect {
    Rect::new(r.x, r.y, r.width, r.height)
}

fn union_rect(displays: &[DisplayInfo]) -> Rect {
    displays
        .iter()
        .map(|d| d.frame)
        .reduce(|a, b| a.union(b))
        .unwrap_or(Rect::new(0.0, 0.0, 2560.0, 1440.0))
}

fn window_from_json(v: &Json) -> Option<CliWindow> {
    let frame = v.get("frame")?;
    let app = v.get("app")?;
    Some(CliWindow {
        id: v.get("id")?.as_u64()? as u32,
        title: v
            .get("title")
            .and_then(Json::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from),
        app: CliWindowOwner {
            name: app
                .get("name")
                .and_then(Json::as_str)
                .unwrap_or("Application")
                .to_string(),
            bundle_id: app
                .get("bundleId")
                .and_then(Json::as_str)
                .map(|s| s.trim_end_matches(".desktop").to_string()),
            pid: app.get("pid").and_then(Json::as_i64).unwrap_or(0) as i32,
        },
        frame: CliRect::new(
            frame.get("x").and_then(Json::as_f64)?,
            frame.get("y").and_then(Json::as_f64)?,
            frame.get("width").and_then(Json::as_f64)?,
            frame.get("height").and_then(Json::as_f64)?,
        ),
        display_id: None,
        is_on_screen: v.get("isOnScreen").and_then(Json::as_bool).unwrap_or(true),
        is_active: v.get("isActive").and_then(Json::as_bool).unwrap_or(false),
    })
}

fn point_in_polygon(poly: &[(f64, f64)], x: f64, y: f64) -> bool {
    let mut inside = false;
    let mut j = poly.len() - 1;
    for (i, &(xi, yi)) in poly.iter().enumerate() {
        let (xj, yj) = poly[j];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn distance_to_segment(px: f64, py: f64, a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((px - a.0) * dx + (py - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    ((px - (a.0 + t * dx)).powi(2) + (py - (a.1 + t * dy)).powi(2)).sqrt()
}

/// Draws a standard arrow pointer with its hotspot at `(cx, cy)` (image pixel coordinates).
fn draw_default_cursor(img: &mut RgbaImage, cx: f64, cy: f64, scale: f64) {
    const ARROW: [(f64, f64); 7] = [
        (0.0, 0.0),
        (0.0, 16.0),
        (4.0, 12.5),
        (7.0, 19.0),
        (10.0, 17.8),
        (7.2, 11.2),
        (12.0, 11.0),
    ];
    let poly: Vec<(f64, f64)> = ARROW
        .iter()
        .map(|(x, y)| (cx + x * scale, cy + y * scale))
        .collect();
    let outline = 1.3 * scale.max(1.0);
    let min_x = (cx - outline).floor().max(0.0) as u32;
    let min_y = (cy - outline).floor().max(0.0) as u32;
    let max_x = ((cx + 13.0 * scale + outline).ceil() as u32).min(img.width().saturating_sub(1));
    let max_y = ((cy + 20.0 * scale + outline).ceil() as u32).min(img.height().saturating_sub(1));
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let (fx, fy) = (f64::from(px) + 0.5, f64::from(py) + 0.5);
            if point_in_polygon(&poly, fx, fy) {
                img.put_pixel(px, py, Rgba([255, 255, 255, 255]));
            } else {
                let near = (0..poly.len()).any(|i| {
                    distance_to_segment(fx, fy, poly[i], poly[(i + 1) % poly.len()]) <= outline
                });
                if near {
                    img.put_pixel(px, py, Rgba([0, 0, 0, 255]));
                }
            }
        }
    }
}

fn crop_scaled(full: &RgbaImage, full_logical: Rect, target: Rect) -> RgbaImage {
    let sx = f64::from(full.width()) / full_logical.width.max(1.0);
    let sy = f64::from(full.height()) / full_logical.height.max(1.0);
    let x = (((target.x - full_logical.x) * sx).round().max(0.0) as u32)
        .min(full.width().saturating_sub(1));
    let y = (((target.y - full_logical.y) * sy).round().max(0.0) as u32)
        .min(full.height().saturating_sub(1));
    let w = ((target.width * sx).round().max(1.0) as u32).min(full.width() - x);
    let h = ((target.height * sy).round().max(1.0) as u32).min(full.height() - y);
    image::imageops::crop_imm(full, x, y, w, h).to_image()
}

impl DisplayBackend {
    pub fn new(ctx: Arc<AppContext>) -> Arc<Self> {
        Arc::new(Self {
            ctx,
            session: Mutex::new(None),
            extension_state: Mutex::new(None),
            displays_cache: Mutex::new(None),
            atspi_conn: Mutex::new(None),
            atspi_apps: Mutex::new(None),
            atspi_windows: Mutex::new(HashMap::new()),
            smart_hit: Mutex::new(None),
            x11: Mutex::new(None),
            hidden_extensions: Mutex::new(Vec::new()),
            icons_hidden: AtomicBool::new(false),
            remote_desktop: Mutex::new(None),
        })
    }

    // ---- connections -------------------------------------------------------------------------

    fn session_conn(&self) -> Option<Connection> {
        let mut slot = self.session.lock().ok()?;
        if let Some(conn) = slot.as_ref() {
            return Some(conn.clone());
        }
        let conn = zbus::blocking::connection::Builder::session()
            .ok()?
            .method_timeout(Duration::from_secs(4))
            .build()
            .ok()?;
        *slot = Some(conn.clone());
        Some(conn)
    }

    fn shell_proxy(&self) -> Option<Proxy<'static>> {
        let conn = self.session_conn()?;
        Proxy::new(&conn, SHELL_BUS, SHELL_PATH, SHELL_BUS).ok()
    }

    fn x11(&self) -> Option<Arc<X11>> {
        let mut slot = self.x11.lock().ok()?;
        if let Some(x) = slot.as_ref() {
            return Some(x.clone());
        }
        let x = Arc::new(X11::connect()?);
        *slot = Some(x.clone());
        Some(x)
    }

    fn drop_x11(&self) {
        if let Ok(mut slot) = self.x11.lock() {
            *slot = None;
        }
    }

    fn staging_file(&self, ext: &str) -> std::path::PathBuf {
        let dir = self.ctx.paths.data_dir.join("Staging");
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{}.{ext}", uuid::Uuid::new_v4()))
    }

    // ---- extension ---------------------------------------------------------------------------

    /// True when the Snapshotty GNOME Shell extension is running and answering on D-Bus.
    pub fn is_shell_extension_active(&self) -> bool {
        if let Ok(guard) = self.extension_state.lock()
            && let Some((at, v)) = *guard
            && at.elapsed() < Duration::from_secs(2)
        {
            return v;
        }
        let active = self
            .shell_proxy()
            .and_then(|p| p.call::<_, _, (String,)>("Ping", &()).ok())
            .is_some();
        if let Ok(mut guard) = self.extension_state.lock() {
            *guard = Some((Instant::now(), active));
        }
        active
    }

    /// The version the running GNOME Shell extension answers `Ping()` with, if it answers.
    pub fn shell_extension_version(&self) -> Option<String> {
        self.shell_proxy()
            .and_then(|p| p.call::<_, _, (String,)>("Ping", &()).ok())
            .map(|(v,)| v)
    }

    /// Whether anything can capture the screen right now: the Snapshotty GNOME Shell extension, or
    /// the desktop's ScreenCast portal. Linux has no standing screen-recording permission; the
    /// portal asks per session, so the only thing worth reporting is whether a capture path exists.
    pub fn capture_backend_ready(&self) -> bool {
        if self.is_shell_extension_active() {
            return true;
        }
        let Some(conn) = self.session_conn() else {
            return false;
        };
        Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast",
        )
        .ok()
        .and_then(|p| p.get_property::<u32>("version").ok())
        .is_some()
    }

    // ---- displays ----------------------------------------------------------------------------

    fn mutter_displays(&self) -> Option<Vec<DisplayInfo>> {
        let conn = self.session_conn()?;
        let proxy = Proxy::new(
            &conn,
            "org.gnome.Mutter.DisplayConfig",
            "/org/gnome/Mutter/DisplayConfig",
            "org.gnome.Mutter.DisplayConfig",
        )
        .ok()?;
        let state: MutterState = proxy.call("GetCurrentState", &()).ok()?;
        let (_serial, monitors, logicals, props) = state;
        let logical_layout = props
            .get("layout-mode")
            .and_then(|v| v.downcast_ref::<u32>().ok())
            .map(|m| m != 2)
            .unwrap_or(true);
        let mut out = Vec::new();
        for (x, y, scale, transform, primary, assoc, _) in logicals {
            let Some(connector) = assoc.first().map(|a| a.0.clone()) else {
                continue;
            };
            let Some(monitor) = monitors.iter().find(|m| m.0.0 == connector) else {
                continue;
            };
            let mode = monitor
                .1
                .iter()
                .find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| v.downcast_ref::<bool>().ok())
                        .unwrap_or(false)
                })
                .or_else(|| monitor.1.first());
            let Some(mode) = mode else { continue };
            let (mut w, mut h) = (f64::from(mode.1), f64::from(mode.2));
            if transform % 2 == 1 {
                std::mem::swap(&mut w, &mut h);
            }
            let scale = if scale > 0.0 { scale } else { 1.0 };
            if logical_layout {
                w /= scale;
                h /= scale;
            }
            let name = monitor
                .2
                .get("display-name")
                .and_then(|v| v.downcast_ref::<&str>().ok().map(String::from))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| connector.clone());
            let frame = Rect::new(f64::from(x), f64::from(y), w.round(), h.round());
            out.push(DisplayInfo {
                id: 0,
                name,
                frame,
                work_area: frame,
                scale,
                is_main: primary,
                refresh_hz: if mode.3 > 0.0 { mode.3 } else { 60.0 },
            });
        }
        if out.is_empty() {
            return None;
        }
        finalize_display_ids(&mut out);
        Some(out)
    }

    /// Connected displays (ids are 1-based; the primary display is always id 1).
    pub fn list_displays(&self) -> Vec<DisplayInfo> {
        if let Ok(guard) = self.displays_cache.lock()
            && let Some((at, list)) = guard.as_ref()
            && at.elapsed() < Duration::from_millis(1200)
        {
            return list.clone();
        }
        let mut list = self.mutter_displays().unwrap_or_default();
        if list.is_empty()
            && let Some(x) = self.x11()
        {
            list = x.monitors();
        }
        if list.is_empty() {
            let frame = Rect::new(0.0, 0.0, 2560.0, 1440.0);
            list.push(DisplayInfo {
                id: 1,
                name: "Display 1".into(),
                frame,
                work_area: frame,
                scale: 1.0,
                is_main: true,
                refresh_hz: 60.0,
            });
        }
        if let Ok(mut guard) = self.displays_cache.lock() {
            *guard = Some((Instant::now(), list.clone()));
        }
        list
    }

    pub fn list_cli_displays(&self) -> Vec<CliDisplay> {
        self.list_displays().iter().map(display_to_cli).collect()
    }

    fn display_id_for_frame(&self, displays: &[DisplayInfo], frame: CliRect) -> Option<u32> {
        let center = cli_to_rect(frame).center();
        displays
            .iter()
            .find(|d| d.frame.contains_point(center))
            .or_else(|| DisplayInfo::primary_for_rect(displays, cli_to_rect(frame)))
            .map(|d| d.id)
    }

    // ---- windows -----------------------------------------------------------------------------

    fn shell_windows(&self, include_offscreen: bool) -> Option<Vec<CliWindow>> {
        let proxy = self.shell_proxy()?;
        let (json,): (String,) = proxy.call("ListWindows", &(include_offscreen,)).ok()?;
        let parsed: Json = serde_json::from_str(&json).ok()?;
        Some(
            parsed
                .as_array()?
                .iter()
                .filter_map(window_from_json)
                .collect(),
        )
    }

    fn session_bus_name_pid(conn: &Connection, bus: &str) -> Option<i32> {
        let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
        let name = zbus::names::BusName::try_from(bus).ok()?;
        dbus.get_connection_unix_process_id(name)
            .ok()
            .map(|p| p as i32)
    }

    fn atspi_connection(&self) -> Option<Connection> {
        let mut slot = self.atspi_conn.lock().ok()?;
        if let Some(c) = slot.as_ref() {
            return Some(c.clone());
        }
        let session = self.session_conn()?;
        let proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").ok()?;
        let (addr,): (String,) = proxy.call("GetAddress", &()).ok()?;
        let conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .ok()?
            .method_timeout(Duration::from_millis(450))
            .build()
            .ok()?;
        *slot = Some(conn.clone());
        Some(conn)
    }

    fn atspi_proxy<'a>(
        conn: &Connection,
        bus: &'a str,
        path: &'a str,
        iface: &'static str,
    ) -> Option<Proxy<'a>> {
        Proxy::new(conn, bus, path, iface).ok()
    }

    fn atspi_app_list(&self, conn: &Connection) -> Vec<AtspiApp> {
        if let Ok(guard) = self.atspi_apps.lock()
            && let Some((at, apps)) = guard.as_ref()
            && at.elapsed() < Duration::from_secs(3)
        {
            return apps.clone();
        }
        let mut apps = Vec::new();
        if let Some(root) = Self::atspi_proxy(
            conn,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root",
            "org.a11y.atspi.Accessible",
        ) && let Ok((children,)) =
            root.call::<_, _, (Vec<(String, OwnedObjectPath)>,)>("GetChildren", &())
        {
            for (bus, path) in children {
                let Some(proxy) =
                    Self::atspi_proxy(conn, &bus, path.as_str(), "org.a11y.atspi.Accessible")
                else {
                    continue;
                };
                let name = proxy.get_property::<String>("Name").unwrap_or_default();
                let pid = Self::session_bus_name_pid(conn, &bus).unwrap_or(0);
                apps.push(AtspiApp {
                    bus: bus.clone(),
                    pid,
                    name,
                });
            }
        }
        if let Ok(mut guard) = self.atspi_apps.lock() {
            *guard = Some((Instant::now(), apps.clone()));
        }
        apps
    }

    fn atspi_windows_list(&self) -> Vec<CliWindow> {
        let Some(conn) = self.atspi_connection() else {
            return Vec::new();
        };
        let apps = self.atspi_app_list(&conn);
        let mut out = Vec::new();
        let mut ids = HashMap::new();
        for app in apps {
            if app.name == "snapshotty-app" || app.name.eq_ignore_ascii_case("snapshotty") {
                continue;
            }
            let Some(app_proxy) = Self::atspi_proxy(
                &conn,
                &app.bus,
                "/org/a11y/atspi/accessible/root",
                "org.a11y.atspi.Accessible",
            ) else {
                continue;
            };
            let Ok((frames,)) =
                app_proxy.call::<_, _, (Vec<(String, OwnedObjectPath)>,)>("GetChildren", &())
            else {
                continue;
            };
            for (bus, path) in frames {
                let Some(acc) =
                    Self::atspi_proxy(&conn, &bus, path.as_str(), "org.a11y.atspi.Accessible")
                else {
                    continue;
                };
                let role = acc
                    .call::<_, _, (u32,)>("GetRole", &())
                    .map(|r| r.0)
                    .unwrap_or(0);
                if ![16u32, 19, 23, 69].contains(&role) {
                    continue;
                }
                let states = acc
                    .call::<_, _, (Vec<u32>,)>("GetState", &())
                    .map(|s| s.0)
                    .unwrap_or_default();
                let word = states.first().copied().unwrap_or(0);
                let active = word & (1 << 1) != 0;
                let showing = word & (1 << 25) != 0;
                let iconified = word & (1 << 16) != 0;
                let Some(comp) =
                    Self::atspi_proxy(&conn, &bus, path.as_str(), "org.a11y.atspi.Component")
                else {
                    continue;
                };
                let Ok(((x, y, w, h),)) =
                    comp.call::<_, _, ((i32, i32, i32, i32),)>("GetExtents", &(0u32,))
                else {
                    continue;
                };
                if w <= 0 || h <= 0 {
                    continue;
                }
                let title = acc
                    .get_property::<String>("Name")
                    .ok()
                    .filter(|s| !s.is_empty());
                let id = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    bus.hash(&mut hasher);
                    path.as_str().hash(&mut hasher);
                    (hasher.finish() & 0x7fff_ffff) as u32
                };
                ids.insert(id, (bus.clone(), path.to_string()));
                out.push(CliWindow {
                    id,
                    title,
                    app: CliWindowOwner {
                        name: if app.name.is_empty() {
                            "Application".into()
                        } else {
                            app.name.clone()
                        },
                        bundle_id: None,
                        pid: app.pid,
                    },
                    frame: CliRect::new(f64::from(x), f64::from(y), f64::from(w), f64::from(h)),
                    display_id: None,
                    is_on_screen: showing && !iconified,
                    is_active: active,
                });
            }
        }
        out.sort_by_key(|w| !w.is_active);
        if let Ok(mut map) = self.atspi_windows.lock() {
            *map = ids;
        }
        out
    }

    /// Windows front-to-back. Uses the extension, then AT-SPI / X11 as fallbacks.
    pub fn list_windows(&self, include_offscreen: bool) -> Vec<CliWindow> {
        let mut windows = if let Some(list) = self.shell_windows(include_offscreen) {
            list
        } else {
            let from_x11 = |me: &Self| me.x11().map(|x| x.windows()).unwrap_or_default();
            let mut list = if is_x11_session() {
                let l = from_x11(self);
                if l.is_empty() {
                    self.atspi_windows_list()
                } else {
                    l
                }
            } else {
                let l = self.atspi_windows_list();
                if l.is_empty() { from_x11(self) } else { l }
            };
            if !include_offscreen {
                list.retain(|w| w.is_on_screen);
            }
            list
        };
        windows.retain(|w| !is_own_window(w.title.as_deref()));
        let displays = self.list_displays();
        for w in &mut windows {
            w.display_id = self.display_id_for_frame(&displays, w.frame);
        }
        windows
    }

    pub fn active_window(&self) -> Option<CliWindow> {
        if let Some(proxy) = self.shell_proxy()
            && let Ok((json,)) = proxy.call::<_, _, (String,)>("GetActiveWindow", &())
        {
            if let Ok(v) = serde_json::from_str::<Json>(&json)
                && let Some(mut w) = window_from_json(&v)
                && !is_own_window(w.title.as_deref())
            {
                w.display_id = self.display_id_for_frame(&self.list_displays(), w.frame);
                w.is_active = true;
                return Some(w);
            }
            return None;
        }
        let windows = self.list_windows(false);
        if let Some(w) = windows.iter().find(|w| w.is_active) {
            return Some(w.clone());
        }
        let id = self.x11().and_then(|x| x.active_window_id())?;
        windows.into_iter().find(|w| w.id == id)
    }

    /// Resolves a CLI window selector. The second tuple field is the number of candidates matched.
    pub fn match_window(&self, selector: &WindowSelector) -> Result<(CliWindow, usize), CliError> {
        match selector {
            WindowSelector::Id { id } => self
                .list_windows(true)
                .into_iter()
                .find(|w| w.id == *id)
                .map(|w| (w, 1))
                .ok_or_else(|| {
                    CliError::new(
                        CliErrorCode::TargetNotFound,
                        format!("No window with id {id}."),
                    )
                    .with_hint("Run `snapshotty list windows` to see available window ids.")
                }),
            WindowSelector::Active { .. } => {
                self.active_window().map(|w| (w, 1)).ok_or_else(|| {
                    CliError::new(CliErrorCode::TargetNotFound, "There is no active window.")
                })
            }
            WindowSelector::App(query) => {
                let needle = query.app.trim().to_lowercase();
                let mut matches: Vec<CliWindow> = self
                    .list_windows(false)
                    .into_iter()
                    .filter(|w| {
                        w.app.name.to_lowercase().contains(&needle)
                            || w.app
                                .bundle_id
                                .as_deref()
                                .is_some_and(|b| b.to_lowercase().contains(&needle))
                    })
                    .filter(|w| match &query.title_pattern {
                        Some(pattern) if !pattern.is_empty() => {
                            title_matches(pattern, w.title.as_deref().unwrap_or(""))
                        }
                        _ => true,
                    })
                    .collect();
                let count = matches.len();
                let index = query.index.unwrap_or(0);
                if count == 0 {
                    return Err(CliError::new(
                        CliErrorCode::TargetNotFound,
                        format!("No window matches app “{}”.", query.app),
                    )
                    .with_hint("Run `snapshotty list windows` to see available windows."));
                }
                if index >= count {
                    return Err(CliError::new(
                        CliErrorCode::TargetNotFound,
                        format!(
                            "--index {index} is out of range: {count} window(s) match “{}”.",
                            query.app
                        ),
                    ));
                }
                Ok((matches.swap_remove(index), count))
            }
        }
    }

    pub fn list_apps(&self) -> Vec<CliApp> {
        let windows = self.list_windows(false);
        let mut apps: Vec<CliApp> = Vec::new();
        for w in &windows {
            if let Some(existing) = apps
                .iter_mut()
                .find(|a| a.pid == w.app.pid && a.name == w.app.name)
            {
                existing.window_count += 1;
                existing.is_active |= w.is_active;
            } else {
                apps.push(CliApp {
                    name: w.app.name.clone(),
                    bundle_id: w.app.bundle_id.clone(),
                    pid: w.app.pid,
                    window_count: 1,
                    is_active: w.is_active,
                });
            }
        }
        apps
    }

    /// Pointer position in global logical coordinates plus the modifier mask.
    pub fn get_pointer(&self) -> Option<(i32, i32, u32)> {
        if let Some(proxy) = self.shell_proxy()
            && let Ok(pos) = proxy.call::<_, _, (i32, i32, u32)>("GetPointer", &())
        {
            return Some(pos);
        }
        match self.x11() {
            Some(x) => {
                let p = x.pointer();
                if p.is_none() {
                    self.drop_x11();
                }
                p
            }
            None => None,
        }
    }

    // ---- smart element inspection --------------------------------------------------------------

    /// Finds the UI element under `(x, y)` (global logical coordinates) via AT-SPI, falling back to
    /// the window under the pointer.
    pub fn inspect_smart_element_at(&self, x: f64, y: f64) -> Option<SmartElementHit> {
        if let Ok(guard) = self.smart_hit.lock()
            && let Some((at, bounds, hit)) = guard.as_ref()
            && at.elapsed() < Duration::from_millis(120)
            && bounds.contains_point(snapshotty_core::Point::new(x, y))
        {
            return Some(hit.clone());
        }
        let point = snapshotty_core::Point::new(x, y);
        let windows = self.list_windows(false);
        let window = windows
            .iter()
            .find(|w| cli_to_rect(w.frame).contains_point(point))?;
        let window_bounds = cli_to_rect(window.frame);
        let mut hit = SmartElementHit {
            bounds: window_bounds,
            role: "window".into(),
            label: window.title.clone(),
            app_name: Some(window.app.name.clone()),
        };
        if let Some(deeper) = self.atspi_element_at(window, x, y) {
            hit = deeper;
        }
        if let Ok(mut guard) = self.smart_hit.lock() {
            *guard = Some((Instant::now(), hit.bounds, hit.clone()));
        }
        Some(hit)
    }

    fn atspi_element_at(&self, window: &CliWindow, x: f64, y: f64) -> Option<SmartElementHit> {
        let conn = self.atspi_connection()?;
        let apps = self.atspi_app_list(&conn);
        let own_frame = self
            .atspi_windows
            .lock()
            .ok()
            .and_then(|m| m.get(&window.id).cloned());
        let candidates: Vec<(String, String)> = if let Some(frame) = own_frame {
            vec![frame]
        } else {
            let app = apps
                .iter()
                .find(|a| a.pid == window.app.pid && window.app.pid != 0)?;
            let root = Self::atspi_proxy(
                &conn,
                &app.bus,
                "/org/a11y/atspi/accessible/root",
                "org.a11y.atspi.Accessible",
            )?;
            root.call::<_, _, (Vec<(String, OwnedObjectPath)>,)>("GetChildren", &())
                .ok()?
                .0
                .into_iter()
                .map(|(b, p)| (b, p.to_string()))
                .collect()
        };
        let origin = (window.frame.x, window.frame.y);
        let (coord_type, px, py) =
            if window.id > 0 && self.atspi_windows.lock().ok()?.contains_key(&window.id) {
                (0u32, x as i32, y as i32)
            } else {
                (1u32, (x - origin.0) as i32, (y - origin.1) as i32)
            };
        let app_name = Some(window.app.name.clone());
        for (bus, path) in candidates {
            let mut cur = (bus, path);
            let mut best: Option<SmartElementHit> = None;
            for _ in 0..14 {
                let Some(comp) =
                    Self::atspi_proxy(&conn, &cur.0, &cur.1, "org.a11y.atspi.Component")
                else {
                    break;
                };
                let next = comp
                    .call::<_, _, ((String, OwnedObjectPath),)>(
                        "GetAccessibleAtPoint",
                        &(px, py, coord_type),
                    )
                    .ok();
                drop(comp);
                let Some(((nb, np),)) = next else {
                    break;
                };
                if nb.is_empty()
                    || np.as_str().ends_with("/null")
                    || (nb == cur.0 && np.as_str() == cur.1)
                {
                    break;
                }
                cur = (nb, np.to_string());
                let Some(next_comp) =
                    Self::atspi_proxy(&conn, &cur.0, &cur.1, "org.a11y.atspi.Component")
                else {
                    break;
                };
                let Ok(((ex, ey, ew, eh),)) =
                    next_comp.call::<_, _, ((i32, i32, i32, i32),)>("GetExtents", &(coord_type,))
                else {
                    continue;
                };
                if ew <= 0 || eh <= 0 {
                    continue;
                }
                let (bx, by) = if coord_type == 1 {
                    (f64::from(ex) + origin.0, f64::from(ey) + origin.1)
                } else {
                    (f64::from(ex), f64::from(ey))
                };
                let acc = Self::atspi_proxy(&conn, &cur.0, &cur.1, "org.a11y.atspi.Accessible");
                let role = acc
                    .as_ref()
                    .and_then(|a| a.call::<_, _, (String,)>("GetRoleName", &()).ok())
                    .map(|r| r.0)
                    .unwrap_or_else(|| "element".into());
                let label = acc
                    .as_ref()
                    .and_then(|a| a.get_property::<String>("Name").ok())
                    .filter(|s| !s.trim().is_empty());
                best = Some(SmartElementHit {
                    bounds: Rect::new(bx, by, f64::from(ew), f64::from(eh)),
                    role,
                    label,
                    app_name: app_name.clone(),
                });
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }

    // ---- capture -----------------------------------------------------------------------------

    fn shell_capture(&self, rect: Rect) -> Result<RgbaImage> {
        let proxy = self
            .shell_proxy()
            .ok_or_else(|| anyhow!("Shell bridge unavailable"))?;
        let path = self.staging_file("png");
        let result = proxy.call::<_, _, (bool,)>(
            "CaptureAreaToFile",
            &(
                rect.x.floor() as i32,
                rect.y.floor() as i32,
                rect.width.ceil().max(1.0) as i32,
                rect.height.ceil().max(1.0) as i32,
                false,
                path.to_string_lossy().as_ref(),
            ),
        );
        let loaded = match result {
            Ok((true,)) => image::open(&path)
                .map(|i| i.to_rgba8())
                .map_err(|e| anyhow!("decoding shell capture: {e}")),
            Ok((false,)) => Err(anyhow!("the Shell bridge refused the capture")),
            Err(e) => Err(anyhow!("Shell bridge call failed: {e}")),
        };
        let _ = std::fs::remove_file(&path);
        loaded
    }

    fn portal_full_screenshot(&self) -> Result<RgbaImage> {
        let uri: String = portal_runtime().block_on(async {
            let response = ashpd::desktop::screenshot::Screenshot::request()
                .interactive(false)
                .modal(false)
                .send()
                .await
                .map_err(|e| anyhow!("screenshot portal: {e}"))?
                .response()
                .map_err(|e| anyhow!("screenshot portal denied: {e}"))?;
            Ok::<String, anyhow::Error>(response.uri().to_string())
        })?;
        let path = file_uri_to_path(&uri).ok_or_else(|| anyhow!("unexpected portal URI {uri}"))?;
        let img = image::open(&path)
            .with_context(|| format!("reading portal screenshot {}", path.display()))?
            .to_rgba8();
        // The portal writes into the user's Pictures folder; this file is only our intermediate.
        let _ = std::fs::remove_file(&path);
        Ok(img)
    }

    fn grim_capture(&self, rect: Option<Rect>) -> Result<RgbaImage> {
        if !command_exists("/usr/bin/grim") && !command_exists("grim") {
            bail!("grim is not installed");
        }
        let program = if command_exists("/usr/bin/grim") {
            "/usr/bin/grim"
        } else {
            "grim"
        };
        let geometry;
        let mut args: Vec<&str> = Vec::new();
        if let Some(r) = rect {
            geometry = format!(
                "{},{} {}x{}",
                r.x.floor() as i32,
                r.y.floor() as i32,
                r.width.ceil().max(1.0) as i32,
                r.height.ceil().max(1.0) as i32
            );
            args.extend(["-g", geometry.as_str()]);
        }
        args.extend(["-t", "png", "-"]);
        let bytes = run_bytes(program, &args, None, Duration::from_secs(8))
            .ok_or_else(|| anyhow!("grim failed (compositor lacks wlr-screencopy?)"))?;
        Ok(image::load_from_memory(&bytes)?.to_rgba8())
    }

    fn x11_capture(&self, rect: Rect, cursor: bool) -> Result<RgbaImage> {
        let x = self.x11().ok_or_else(|| anyhow!("no X11 display"))?;
        let result = x.capture(rect, cursor);
        if result.is_err() {
            self.drop_x11();
        }
        result
    }

    fn overlay_cursor(&self, img: &mut RgbaImage, rect: Rect) {
        let Some((px, py, _)) = self.get_pointer() else {
            return;
        };
        let scale = f64::from(img.width()) / rect.width.max(1.0);
        let (cx, cy) = (
            (f64::from(px) - rect.x) * scale,
            (f64::from(py) - rect.y) * scale,
        );
        if cx >= 0.0 && cy >= 0.0 && cx < f64::from(img.width()) && cy < f64::from(img.height()) {
            draw_default_cursor(img, cx, cy, scale.max(1.0));
        }
    }

    /// Captures `rect` (global logical coordinates, already clamped) using the best available tier.
    fn capture_rect(&self, rect: Rect, include_cursor: bool) -> Result<RgbaImage> {
        let displays = self.list_displays();
        let desktop = union_rect(&displays);
        let rect = rect
            .intersection(desktop)
            .ok_or_else(|| anyhow!("capture area is outside every display"))?;
        let mut errors: Vec<String> = Vec::new();
        let mut x11_tried = false;

        if self.is_shell_extension_active() {
            match self.shell_capture(rect) {
                Ok(mut img) => {
                    if include_cursor {
                        self.overlay_cursor(&mut img, rect);
                    }
                    return Ok(img);
                }
                Err(e) => errors.push(format!("shell: {e}")),
            }
        }
        if is_x11_session() {
            x11_tried = true;
            match self.x11_capture(rect, include_cursor) {
                Ok(img) => return Ok(img),
                Err(e) => errors.push(format!("x11: {e}")),
            }
        }
        match self.portal_full_screenshot() {
            Ok(full) => {
                let mut img = crop_scaled(&full, desktop, rect);
                if include_cursor {
                    self.overlay_cursor(&mut img, rect);
                }
                return Ok(img);
            }
            Err(e) => errors.push(format!("portal: {e}")),
        }
        match self.grim_capture(Some(rect)) {
            Ok(mut img) => {
                if include_cursor {
                    self.overlay_cursor(&mut img, rect);
                }
                return Ok(img);
            }
            Err(e) => errors.push(format!("grim: {e}")),
        }
        if !x11_tried {
            match self.x11_capture(rect, include_cursor) {
                Ok(img) => return Ok(img),
                Err(e) => errors.push(format!("x11: {e}")),
            }
        }
        bail!(
            "screen capture failed on every backend ({})",
            errors.join("; ")
        )
    }

    pub fn capture_full_desktop(&self, include_cursor: bool) -> Result<RgbaImage> {
        let desktop = union_rect(&self.list_displays());
        self.capture_rect(desktop, include_cursor)
    }

    pub fn capture_area(&self, rect: Rect, include_cursor: bool) -> Result<RgbaImage> {
        let rect = rect.standardized();
        if rect.width < 1.0 || rect.height < 1.0 {
            bail!("capture area must be at least 1×1");
        }
        self.capture_rect(rect, include_cursor)
    }

    pub fn capture_window(
        &self,
        window_id: u32,
        include_shadow: bool,
    ) -> Result<(CliWindow, RgbaImage)> {
        let window = self
            .list_windows(true)
            .into_iter()
            .find(|w| w.id == window_id)
            .ok_or_else(|| {
                anyhow::Error::new(CliError::new(
                    CliErrorCode::TargetNotFound,
                    format!("No window with id {window_id}."),
                ))
            })?;
        if self.is_shell_extension_active()
            && let Some(proxy) = self.shell_proxy()
        {
            let path = self.staging_file("png");
            let ok = proxy
                .call::<_, _, (bool,)>(
                    "CaptureWindowToFile",
                    &(window_id, include_shadow, path.to_string_lossy().as_ref()),
                )
                .map(|r| r.0)
                .unwrap_or(false);
            let img = if ok {
                image::open(&path).ok().map(|i| i.to_rgba8())
            } else {
                None
            };
            let _ = std::fs::remove_file(&path);
            if let Some(img) = img {
                return Ok((window, img));
            }
        }
        let mut frame = cli_to_rect(window.frame);
        if include_shadow {
            frame = Rect::new(
                frame.x - 24.0,
                frame.y - 24.0,
                frame.width + 48.0,
                frame.height + 48.0,
            );
        }
        let desktop = union_rect(&self.list_displays());
        let frame = frame
            .intersection(desktop)
            .unwrap_or(cli_to_rect(window.frame));
        let img = self.capture_rect(frame, false)?;
        Ok((window, img))
    }

    pub fn capture_display_selector(
        &self,
        selector: &DisplaySelector,
        include_cursor: bool,
    ) -> Result<Vec<(CliDisplay, RgbaImage)>> {
        let displays = self.list_displays();
        let targets: Vec<DisplayInfo> = match selector {
            DisplaySelector::Named(DisplayNamedSelector::Main) => displays
                .iter()
                .filter(|d| d.is_main)
                .cloned()
                .chain(displays.first().cloned())
                .take(1)
                .collect(),
            DisplaySelector::Named(DisplayNamedSelector::All) => displays.clone(),
            DisplaySelector::Id(id) => displays.iter().filter(|d| d.id == *id).cloned().collect(),
        };
        if targets.is_empty() {
            return Err(anyhow::Error::new(
                CliError::new(
                    CliErrorCode::TargetNotFound,
                    "No display matches the selector.",
                )
                .with_hint("Run `snapshotty list displays` to see display ids."),
            ));
        }
        if targets.len() == 1 {
            let d = &targets[0];
            let img = self.capture_rect(d.frame, include_cursor)?;
            return Ok(vec![(display_to_cli(d), img)]);
        }
        let desktop = union_rect(&displays);
        let full = self.capture_rect(desktop, include_cursor)?;
        Ok(targets
            .iter()
            .map(|d| (display_to_cli(d), crop_scaled(&full, desktop, d.frame)))
            .collect())
    }

    // ---- desktop integration -------------------------------------------------------------------

    /// Hides/shows desktop icons (GNOME background setting plus Desktop Icons NG extensions).
    pub fn set_desktop_icons_visible(&self, visible: bool) {
        if visible {
            if !self.icons_hidden.swap(false, Ordering::SeqCst) {
                return;
            }
            let restore: Vec<String> = self
                .hidden_extensions
                .lock()
                .map(|mut v| std::mem::take(&mut *v))
                .unwrap_or_default();
            for uuid in restore {
                let _ = run_stdout(
                    "gnome-extensions",
                    &["enable", &uuid],
                    Duration::from_secs(4),
                );
            }
            let _ = run_stdout(
                "gsettings",
                &[
                    "set",
                    "org.gnome.desktop.background",
                    "show-desktop-icons",
                    "true",
                ],
                Duration::from_secs(3),
            );
        } else {
            if self.icons_hidden.swap(true, Ordering::SeqCst) {
                return;
            }
            let enabled = run_stdout(
                "gnome-extensions",
                &["list", "--enabled"],
                Duration::from_secs(4),
            )
            .unwrap_or_default();
            let mut disabled = Vec::new();
            for uuid in enabled.lines().map(str::trim) {
                if (uuid.starts_with("ding@")
                    || uuid.starts_with("gtk4-ding@")
                    || uuid.contains("desktop-icons")
                    || uuid.starts_with("desktopicons-neo@"))
                    && run_stdout(
                        "gnome-extensions",
                        &["disable", uuid],
                        Duration::from_secs(4),
                    )
                    .is_some()
                {
                    disabled.push(uuid.to_string());
                }
            }
            if let Ok(mut hidden) = self.hidden_extensions.lock() {
                hidden.extend(disabled);
            }
            let _ = run_stdout(
                "gsettings",
                &[
                    "set",
                    "org.gnome.desktop.background",
                    "show-desktop-icons",
                    "false",
                ],
                Duration::from_secs(3),
            );
        }
    }

    pub fn show_recording_mask(&self, rect: Rect, dim_outside: bool) -> bool {
        if let Some(proxy) = self.shell_proxy() {
            return proxy
                .call::<_, _, ()>(
                    "ShowRecordingMask",
                    &(
                        rect.x.round() as i32,
                        rect.y.round() as i32,
                        rect.width.round() as i32,
                        rect.height.round() as i32,
                        dim_outside,
                    ),
                )
                .is_ok();
        }
        false
    }

    pub fn hide_recording_mask(&self) {
        if let Some(proxy) = self.shell_proxy() {
            let _ = proxy.call::<_, _, ()>("HideRecordingMask", &());
        }
    }

    /// Scrolls the content under the pointer by `dy` (positive scrolls down).
    pub fn inject_scroll_delta(&self, dy: f64) -> Result<()> {
        if dy == 0.0 {
            return Ok(());
        }
        let mut errors = Vec::new();
        match self.portal_scroll(dy) {
            Ok(()) => return Ok(()),
            Err(e) => errors.push(format!("remote-desktop portal: {e}")),
        }
        if let Some(x) = self.x11() {
            match x.scroll(dy) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.drop_x11();
                    errors.push(format!("xtest: {e}"));
                }
            }
        }
        if command_exists("ydotool") {
            let amount = ((-dy / 40.0).round() as i32).clamp(-120, 120).to_string();
            if run_stdout(
                "ydotool",
                &["mousemove", "--wheel", "-x", "0", "-y", &amount],
                Duration::from_secs(3),
            )
            .is_some()
            {
                return Ok(());
            }
            errors.push("ydotool failed".into());
        }
        bail!("could not inject scroll input ({})", errors.join("; "))
    }

    /// Runs `f` against the RemoteDesktop portal session, creating it (and asking the user once)
    /// on first use. A failing call drops the session so the next call starts a fresh one.
    fn with_remote_desktop<T>(
        &self,
        f: impl FnOnce(&RemoteDesktopState) -> std::result::Result<T, ashpd::Error>,
    ) -> Result<T> {
        use ashpd::desktop::PersistMode;
        use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
        let mut guard = self
            .remote_desktop
            .lock()
            .map_err(|_| anyhow!("remote-desktop state poisoned"))?;
        if guard.is_none() {
            let ctx = self.ctx.clone();
            let state = portal_runtime().block_on(async move {
                let rd = RemoteDesktop::new().await.map_err(|e| anyhow!("{e}"))?;
                let session = rd
                    .create_session(Default::default())
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                let token = ctx
                    .remote_desktop_restore_token
                    .read()
                    .ok()
                    .and_then(|t| t.clone());
                rd.select_devices(
                    &session,
                    SelectDevicesOptions::default()
                        .set_devices(ashpd::enumflags2::BitFlags::from(DeviceType::Pointer))
                        .set_persist_mode(PersistMode::ExplicitlyRevoked)
                        .set_restore_token(token.as_deref()),
                )
                .await
                .map_err(|e| anyhow!("{e}"))?
                .response()
                .map_err(|e| anyhow!("{e}"))?;
                let selected = rd
                    .start(&session, None, Default::default())
                    .await
                    .map_err(|e| anyhow!("{e}"))?
                    .response()
                    .map_err(|e| anyhow!("{e}"))?;
                if let Some(new_token) = selected.restore_token()
                    && let Ok(mut slot) = ctx.remote_desktop_restore_token.write()
                {
                    *slot = Some(new_token.to_string());
                    drop(slot);
                    ctx.save_portal_tokens();
                }
                Ok::<_, anyhow::Error>(RemoteDesktopState { rd, session })
            })?;
            *guard = Some(state);
        }
        let state = guard
            .as_ref()
            .ok_or_else(|| anyhow!("no remote-desktop session"))?;
        match f(state) {
            Ok(v) => Ok(v),
            Err(e) => {
                *guard = None; // force a fresh session next time
                bail!("{e}")
            }
        }
    }

    fn portal_scroll(&self, dy: f64) -> Result<()> {
        use ashpd::desktop::remote_desktop::NotifyPointerAxisOptions;
        self.with_remote_desktop(|state| {
            portal_runtime().block_on(state.rd.notify_pointer_axis(
                &state.session,
                0.0,
                dy,
                NotifyPointerAxisOptions::default().set_finish(true),
            ))
        })
    }

    /// Moves the pointer by (`dx`, `dy`) logical pixels through the RemoteDesktop portal.
    fn portal_pointer_move(&self, dx: f64, dy: f64) -> Result<()> {
        use ashpd::desktop::remote_desktop::NotifyPointerMotionOptions;
        self.with_remote_desktop(|state| {
            portal_runtime().block_on(state.rd.notify_pointer_motion(
                &state.session,
                dx,
                dy,
                NotifyPointerMotionOptions::default(),
            ))
        })
    }

    /// Scrolls the content at `target` (global logical coordinates) by `dy`. Wheel events go to
    /// whatever is under the pointer, so the pointer is first moved onto the content if it is
    /// not there already (after clicking a button in the capture panel it is not).
    pub fn scroll_at(&self, target: Rect, dy: f64) -> Result<()> {
        let pointer = self.get_pointer().map(|(x, y, _)| (x, y));
        if let Some((mx, my)) = plan_pointer_move(pointer, target) {
            let moved = self.portal_pointer_move(mx, my).or_else(|portal_err| {
                let (px, py) = pointer.unwrap_or_default();
                let to = (f64::from(px) + mx, f64::from(py) + my);
                match self.x11() {
                    Some(x) => x.move_pointer(to.0.round() as i16, to.1.round() as i16),
                    None => Err(portal_err),
                }
            });
            if let Err(err) = moved {
                tracing::debug!("could not move the pointer onto the scroll target: {err:#}");
            }
        }
        self.inject_scroll_delta(dy)
    }
}

/// How far to move the pointer so wheel events reach the content in `target`: `None` when the
/// pointer is already over it (with a small margin) or its position is unknown, otherwise the
/// relative move to the middle of the target.
pub fn plan_pointer_move(pointer: Option<(i32, i32)>, target: Rect) -> Option<(f64, f64)> {
    let (px, py) = pointer?;
    let (px, py) = (f64::from(px), f64::from(py));
    let inside = target.inset(8.0, 8.0);
    if inside.width > 0.0 && inside.height > 0.0 && inside.contains_point(Point::new(px, py)) {
        return None;
    }
    let c = target.center();
    Some((c.x - px, c.y - py))
}

fn display_to_cli(d: &DisplayInfo) -> CliDisplay {
    CliDisplay {
        id: d.id,
        name: d.name.clone(),
        frame: rect_to_cli(d.frame),
        scale: d.scale,
        is_main: d.is_main,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lite_regex_basics() {
        let re = LiteRegex::new("^docs").unwrap();
        assert!(re.is_match("Docs - Guide"));
        assert!(!re.is_match("My docs"));
        let re = LiteRegex::new("(foo|bar)\\d+$").unwrap();
        assert!(re.is_match("a Bar42"));
        assert!(!re.is_match("bar"));
        let re = LiteRegex::new("c[a-d]+t").unwrap();
        assert!(re.is_match("xxcabdtxx"));
        assert!(!re.is_match("cet"));
        assert!(LiteRegex::new("(unclosed").is_none());
        assert!(title_matches("(unclosed", "text (unclosed paren"));
    }

    #[test]
    fn crop_scaled_handles_hidpi() {
        let full = RgbaImage::new(400, 200);
        let logical = Rect::new(0.0, 0.0, 200.0, 100.0);
        let out = crop_scaled(&full, logical, Rect::new(50.0, 25.0, 100.0, 50.0));
        assert_eq!((out.width(), out.height()), (200, 100));
    }

    #[test]
    fn window_json_parsing_tolerates_nulls() {
        let v = serde_json::json!({
            "id": 7, "title": null,
            "app": {"name": "Files", "bundleId": "org.gnome.Nautilus.desktop", "pid": 12},
            "frame": {"x": 1, "y": 2, "width": 300, "height": 200},
            "displayId": -1, "isOnScreen": true, "isActive": false
        });
        let w = window_from_json(&v).unwrap();
        assert_eq!(w.id, 7);
        assert!(w.title.is_none());
        assert_eq!(w.app.bundle_id.as_deref(), Some("org.gnome.Nautilus"));
    }

    #[test]
    fn display_ids_put_primary_first() {
        let mk = |x: f64, main: bool| DisplayInfo {
            id: 0,
            name: "d".into(),
            frame: Rect::new(x, 0.0, 100.0, 100.0),
            work_area: Rect::new(x, 0.0, 100.0, 100.0),
            scale: 1.0,
            is_main: main,
            refresh_hz: 60.0,
        };
        let mut list = vec![mk(0.0, false), mk(100.0, true)];
        finalize_display_ids(&mut list);
        assert_eq!(list[0].id, 1);
        assert!(list[0].is_main);
        assert_eq!(list[1].id, 2);
    }
}

#[cfg(test)]
mod scroll_target_tests {
    use super::*;

    #[test]
    fn pointer_already_over_the_content_is_left_alone() {
        let area = Rect::new(100.0, 100.0, 400.0, 300.0);
        assert_eq!(plan_pointer_move(Some((300, 250)), area), None);
        assert_eq!(plan_pointer_move(None, area), None, "position unknown");
    }

    #[test]
    fn pointer_on_a_panel_outside_moves_to_the_middle() {
        let area = Rect::new(100.0, 100.0, 400.0, 300.0);
        // Resting on the capture panel below the area, as after clicking "Auto Scroll".
        assert_eq!(
            plan_pointer_move(Some((300, 450)), area),
            Some((0.0, -200.0))
        );
        // On the edge itself counts as outside: the margin keeps wheel events off the border.
        assert_eq!(
            plan_pointer_move(Some((102, 250)), area),
            Some((198.0, 0.0))
        );
    }
}
