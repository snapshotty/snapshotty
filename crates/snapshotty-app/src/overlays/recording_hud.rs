//! Recording HUD: Pre-recording control toolbar (format/FPS/GIF/Clicks/system-audio/mic/camera/cursor),
//! active recording status pill placed strictly OUTSIDE the recorded area on Wayland (auto-hidden
//! into the system tray when no outside margin exists so controls are NEVER recorded in the video),
//! click-through recording border frame, real-time pointer click-ripple highlighter, and live pen.

use super::OverlayCoordinator;
use super::common::{
    after_ms, dimension_label, format_timer, icon_button, pill_button, run_blocking,
};
use crate::backend::{DisplayBackend, RecordingLifecycleState, StartRecordingRequest};
use crate::design_system::{apply_surface_input_region, rounded_rect_path};
use crate::keystrokes::{KeyTracker, KeystrokeMonitor};
use crate::state::AppAction;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::{
    KeystrokeOverlayConfig, KeystrokeOverlayPosition, MouseHighlightConfig, VideoFormat,
};
use snapshotty_core::{Color, Rect};
use snapshotty_proto::CliWindow;
use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A key (or combination) being shown in the recording, and when it appeared.
struct ShownKey {
    text: String,
    at: Instant,
}

type KeyLog = Rc<RefCell<Vec<ShownKey>>>;

/// The name of the key with evdev code `code` in the current layout, for letters, digits and
/// punctuation (`None` for keys without a character).
fn layout_text_of(code: u16) -> Option<String> {
    let display = gdk::Display::default()?;
    let keys = display.map_keycode(u32::from(code) + 8)?;
    keys.into_iter()
        .find(|(k, _)| k.group() == 0 && k.level() == 0)
        .and_then(|(_, keyval)| keyval.to_unicode())
        .filter(|c| !c.is_control())
        .map(|c| c.to_string())
}

/// Draws the shown keys (newest at the bottom or top, as configured) inside the recorded area.
fn draw_keystrokes(cr: &cairo::Context, keys: &KeyLog, cfg: &KeystrokeOverlayConfig, area: Rect) {
    let hold = cfg.display_duration.clamp(0.3, 10.0);
    let font = cfg.font_size.clamp(10.0, 64.0);
    let log = keys.borrow();
    let mut live: Vec<(&str, f64)> = log
        .iter()
        .filter_map(|k| {
            let age = k.at.elapsed().as_secs_f64();
            (age < hold).then(|| (k.text.as_str(), (hold - age).min(0.3) / 0.3))
        })
        .collect();
    live.truncate(3);
    if live.is_empty() {
        return;
    }
    let margin = 24.0;
    let row_h = font + 22.0;
    for (i, (text, alpha)) in live.iter().enumerate() {
        crate::overlays::common::set_font(cr, font, true, false);
        let (tw, _) = crate::overlays::common::text_size(cr, text);
        let w = tw + 28.0;
        let top = matches!(
            cfg.position,
            KeystrokeOverlayPosition::TopCenter
                | KeystrokeOverlayPosition::TopLeft
                | KeystrokeOverlayPosition::TopRight
        );
        let x = match cfg.position {
            KeystrokeOverlayPosition::BottomLeft | KeystrokeOverlayPosition::TopLeft => {
                area.x + margin
            }
            KeystrokeOverlayPosition::BottomRight | KeystrokeOverlayPosition::TopRight => {
                area.max_x() - margin - w
            }
            _ => area.x + (area.width - w) / 2.0,
        };
        let step = row_h * i as f64;
        let y = if top {
            area.y + margin + step
        } else {
            area.max_y() - margin - row_h - step
        };
        let _ = cr.save();
        cr.set_source_rgba(0.05, 0.05, 0.07, 0.78 * alpha);
        let r = (font + 12.0) / 2.0;
        cr.new_sub_path();
        cr.arc(
            x + r,
            y + r,
            r,
            std::f64::consts::FRAC_PI_2,
            3.0 * std::f64::consts::FRAC_PI_2,
        );
        cr.arc(
            x + w - r,
            y + r,
            r,
            -std::f64::consts::FRAC_PI_2,
            std::f64::consts::FRAC_PI_2,
        );
        cr.close_path();
        let _ = cr.fill();
        cr.set_source_rgba(1.0, 1.0, 1.0, *alpha);
        cr.move_to(x + 14.0, y + r + font * 0.35);
        let _ = cr.show_text(text);
        let _ = cr.restore();
    }
}

#[derive(Debug, Clone)]
pub struct RecordingTarget {
    pub rect: Rect,
    pub display_id: Option<u32>,
    pub window: Option<CliWindow>,
    pub gif: bool,
}

#[derive(Debug, Clone, Copy)]
struct LiveClickRipple {
    x: f64,
    y: f64,
    is_right: bool,
    started_at: Instant,
}

struct PenStroke {
    points: Vec<(f64, f64)>,
}

type StrokeList = Rc<RefCell<Vec<PenStroke>>>;
type ActiveStroke = Rc<RefCell<Option<Vec<(f64, f64)>>>>;

/// Computes window-local `(x, y)` coordinates for a floating toolbar pill strictly OUTSIDE `rect`
/// within `viewport` (global logical coordinates). Returns `None` if `rect` leaves no outside margin
/// large enough to host the pill without overlapping the recorded area.
pub fn find_outside_pill_origin(
    rect: Rect,
    viewport: Rect,
    pill_w: f64,
    pill_h: f64,
) -> Option<(f64, f64)> {
    const GAP: f64 = 14.0;
    const EDGE: f64 = 10.0;
    let r = rect.standardized();
    let pw = pill_w.max(1.0);
    let ph = pill_h.max(1.0);

    // Helper: clamp along an axis within viewport edges.
    let clamp_x = |ideal: f64| -> Option<f64> {
        if pw + EDGE * 2.0 > viewport.width {
            return None;
        }
        Some(ideal.clamp(viewport.x + EDGE, viewport.max_x() - pw - EDGE))
    };
    let clamp_y = |ideal: f64| -> Option<f64> {
        if ph + EDGE * 2.0 > viewport.height {
            return None;
        }
        Some(ideal.clamp(viewport.y + EDGE, viewport.max_y() - ph - EDGE))
    };

    // 1. Below rect
    let below_y = r.max_y() + GAP;
    if below_y + ph + EDGE <= viewport.max_y()
        && let Some(x) = clamp_x(r.center().x - pw * 0.5)
    {
        return Some((x - viewport.x, below_y - viewport.y));
    }

    // 2. Above rect
    let above_y = r.y - ph - GAP;
    if above_y >= viewport.y + EDGE
        && let Some(x) = clamp_x(r.center().x - pw * 0.5)
    {
        return Some((x - viewport.x, above_y - viewport.y));
    }

    // 3. Right of rect
    let right_x = r.max_x() + GAP;
    if right_x + pw + EDGE <= viewport.max_x()
        && let Some(y) = clamp_y(r.center().y - ph * 0.5)
    {
        return Some((right_x - viewport.x, y - viewport.y));
    }

    // 4. Left of rect
    let left_x = r.x - pw - GAP;
    if left_x >= viewport.x + EDGE
        && let Some(y) = clamp_y(r.center().y - ph * 0.5)
    {
        return Some((left_x - viewport.x, y - viewport.y));
    }

    None
}

/// Spawns a lightweight background thread detecting global mouse button presses on Linux
/// (using non-blocking `/dev/input/event*` `BTN_LEFT`/`BTN_RIGHT`/`BTN_MIDDLE` when readable,
/// plus `DisplayBackend::get_pointer` button-mask transitions as fallback) and pushes animated
/// click ripples into `ripples`.
fn spawn_click_monitor(
    display: Arc<DisplayBackend>,
    ripples: Arc<Mutex<Vec<LiveClickRipple>>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut evdev_files: Vec<File> = Vec::new();
        if let Ok(entries) = fs::read_dir("/dev/input") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_s = name.to_string_lossy();
                if !name_s.starts_with("event") {
                    continue;
                }
                if let Ok(f) = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(entry.path())
                {
                    evdev_files.push(f);
                }
            }
        }

        let mut last_mask: u32 = 0;
        let mut buf = [0u8; 24 * 16]; // 64-bit Linux `struct input_event` is 24 bytes
        const EV_KEY: u16 = 1;
        const BTN_LEFT: u16 = 0x110;
        const BTN_RIGHT: u16 = 0x111;
        const BTN_MIDDLE: u16 = 0x112;

        while !stop.load(Ordering::Relaxed) {
            let mut got_evdev_click: Option<bool> = None;
            for f in &mut evdev_files {
                loop {
                    match f.read(&mut buf) {
                        Ok(n) if n >= 24 => {
                            for chunk in buf[..n].as_chunks::<24>().0 {
                                let ev_type = u16::from_ne_bytes([chunk[16], chunk[17]]);
                                let code = u16::from_ne_bytes([chunk[18], chunk[19]]);
                                let value = i32::from_ne_bytes([
                                    chunk[20], chunk[21], chunk[22], chunk[23],
                                ]);
                                if ev_type == EV_KEY
                                    && value == 1
                                    && matches!(code, BTN_LEFT | BTN_RIGHT | BTN_MIDDLE)
                                {
                                    got_evdev_click = Some(code == BTN_RIGHT);
                                }
                            }
                        }
                        _ => break,
                    }
                }
            }

            if let Some(is_right) = got_evdev_click {
                if let Some((px, py, _)) = display.get_pointer()
                    && let Ok(mut guard) = ripples.lock()
                {
                    guard.push(LiveClickRipple {
                        x: f64::from(px),
                        y: f64::from(py),
                        is_right,
                        started_at: Instant::now(),
                    });
                }
            } else if evdev_files.is_empty()
                && let Some((px, py, mods)) = display.get_pointer()
            {
                let left_now = (mods & 256) != 0;
                let left_prev = (last_mask & 256) != 0;
                let right_now = (mods & 1024) != 0;
                let right_prev = (last_mask & 1024) != 0;
                last_mask = mods;
                let clicked = (left_now && !left_prev) || (right_now && !right_prev);
                if clicked && let Ok(mut guard) = ripples.lock() {
                    guard.push(LiveClickRipple {
                        x: f64::from(px),
                        y: f64::from(py),
                        is_right: right_now && !right_prev,
                        started_at: Instant::now(),
                    });
                }
            }

            std::thread::sleep(Duration::from_millis(12));
        }
    })
}

fn draw_click_ripples(
    cr: &cairo::Context,
    ripples: &Arc<Mutex<Vec<LiveClickRipple>>>,
    cfg: &MouseHighlightConfig,
    origin_x: f64,
    origin_y: f64,
) {
    let dur = cfg.animation_duration.clamp(0.15, 3.0);
    let max_radius = (cfg.size * 0.5).clamp(12.0, 96.0);
    let count = cfg.ripple_count.clamp(1, 4);
    let base_opacity = cfg.opacity.clamp(0.15, 1.0);
    let left_color =
        Color::from_hex_str(&cfg.color).unwrap_or_else(|| Color::rgba(0.07, 0.45, 1.0, 1.0));
    let right_color = Color::rgba(0.96, 0.62, 0.04, 1.0);

    let now = Instant::now();
    let active: Vec<LiveClickRipple> = {
        let Ok(mut guard) = ripples.lock() else {
            return;
        };
        guard.retain(|r| now.duration_since(r.started_at).as_secs_f64() < dur);
        guard.clone()
    };

    for r in active {
        let t = (now.duration_since(r.started_at).as_secs_f64() / dur).clamp(0.0, 1.0);
        let lx = r.x - origin_x;
        let ly = r.y - origin_y;
        let col = if r.is_right { right_color } else { left_color };

        // Soft pulsing center dot
        let center_alpha = (1.0 - t).powf(1.5) * base_opacity * 0.55;
        if center_alpha > 0.01 {
            cr.arc(
                lx,
                ly,
                (max_radius * 0.32) * (1.0 - t * 0.4),
                0.0,
                std::f64::consts::TAU,
            );
            cr.set_source_rgba(col.r, col.g, col.b, center_alpha);
            let _ = cr.fill();
        }

        // Expanding concentric rings
        for i in 0..count {
            let phase_delay = f64::from(i) * 0.14;
            if t < phase_delay {
                continue;
            }
            let rt = ((t - phase_delay) / (1.0 - phase_delay).max(0.05)).clamp(0.0, 1.0);
            let eased = 1.0 - (1.0 - rt).powi(3);
            let radius = 6.0 + eased * max_radius;
            let alpha = (1.0 - rt).powf(1.4) * (base_opacity + 0.35).min(0.95);
            if alpha <= 0.01 {
                continue;
            }
            cr.arc(lx, ly, radius, 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(col.r, col.g, col.b, alpha);
            cr.set_line_width((3.2 - rt * 1.6).max(1.2));
            let _ = cr.stroke();
        }
    }
}

pub struct RecordingHud {
    coord: Weak<OverlayCoordinator>,
    pre_window: RefCell<Option<gtk4::Window>>,
    live_window: RefCell<Option<gtk4::Window>>,
    frame_window: RefCell<Option<gtk4::Window>>,
    pen_window: RefCell<Option<gtk4::Window>>,
    pen_active: Cell<bool>,
    strokes: StrokeList,
    current_stroke: ActiveStroke,
    timer_source: RefCell<Option<glib::SourceId>>,
    ripple_source: RefCell<Option<glib::SourceId>>,
    click_stop: RefCell<Option<Arc<AtomicBool>>>,
    click_thread: RefCell<Option<JoinHandle<()>>>,
    key_log: RefCell<Option<KeyLog>>,
    key_monitor: RefCell<Option<KeystrokeMonitor>>,
    key_source: RefCell<Option<glib::SourceId>>,
}

impl RecordingHud {
    pub fn new(coord: Weak<OverlayCoordinator>) -> Rc<Self> {
        Rc::new(Self {
            coord,
            pre_window: RefCell::new(None),
            live_window: RefCell::new(None),
            frame_window: RefCell::new(None),
            pen_window: RefCell::new(None),
            pen_active: Cell::new(false),
            strokes: Rc::new(RefCell::new(Vec::new())),
            current_stroke: Rc::new(RefCell::new(None)),
            timer_source: RefCell::new(None),
            ripple_source: RefCell::new(None),
            click_stop: RefCell::new(None),
            click_thread: RefCell::new(None),
            key_log: RefCell::new(None),
            key_monitor: RefCell::new(None),
            key_source: RefCell::new(None),
        })
    }

    pub fn is_pre_toolbar_open(&self) -> bool {
        self.pre_window
            .borrow()
            .as_ref()
            .is_some_and(|w| w.is_visible())
    }

    /// Closes the pre-recording toolbar because the user backed out: an automation that was waiting
    /// for this recording is cancelled.
    pub fn cancel_pre_toolbar(&self) {
        self.dismiss_pre_toolbar();
        if let Some(coord) = self.coord.upgrade() {
            coord.abandon_automation_capture();
        }
    }

    pub fn dismiss_pre_toolbar(&self) {
        if let Some(w) = self.pre_window.borrow_mut().take() {
            w.close();
        }
        self.dismiss_area_border();
    }

    pub fn dismiss_area_border(&self) {
        if let Some(id) = self.key_source.borrow_mut().take() {
            id.remove();
        }
        // Dropping the monitor stops reading the keyboard.
        self.key_monitor.borrow_mut().take();
        self.key_log.borrow_mut().take();
        if let Some(id) = self.ripple_source.borrow_mut().take() {
            id.remove();
        }
        if let Some(stop) = self.click_stop.borrow_mut().take() {
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.click_thread.borrow_mut().take() {
            let _ = handle.join();
        }
        if let Some(w) = self.frame_window.borrow_mut().take() {
            w.close();
        }
    }

    /// Shows a 100% click-through transparent border strictly OUTSIDE `rect` (indigo preview).
    pub fn show_area_border(self: &Rc<Self>, rect: Rect, active_recording: bool) {
        self.show_recording_stage(rect, active_recording, None, None);
    }

    /// Unified maximized transparent recording overlay hosting:
    /// 1) The recording area border strictly OUTSIDE `rect` (when GNOME Shell bridge is inactive).
    /// 2) Real-time animated pointer click ripples when `highlight_clicks` is enabled.
    /// 3) Optional floating control pill placed strictly OUTSIDE `rect` via `GtkFixed`, with
    ///    `apply_surface_input_region` restricted ONLY to the pill's bounding box so the entire
    ///    recorded area and desktop remain 100% click-through and the pill is NEVER recorded!
    fn show_recording_stage(
        self: &Rc<Self>,
        rect: Rect,
        active_recording: bool,
        docked_pill: Option<gtk4::Box>,
        ripples: Option<Arc<Mutex<Vec<LiveClickRipple>>>>,
    ) {
        self.dismiss_area_border();
        let Some(coord) = self.coord.upgrade() else {
            return;
        };
        let prefs = coord.ctx.prefs();
        // The shell extension draws its own frame only while it is actually answering on D-Bus;
        // a constructible proxy alone does not mean the extension is running.
        let draw_border = prefs.recording.recording_show_area_border
            && !coord.display.is_shell_extension_active();
        let draw_ripples = active_recording && ripples.is_some();
        let key_log = self.key_log.borrow().clone();
        if !draw_border && !draw_ripples && docked_pill.is_none() && key_log.is_none() {
            return;
        }
        let rect = rect.standardized();
        if rect.width < 4.0 || rect.height < 4.0 {
            return;
        }

        let mon = coord.pointer_monitor();
        let work_h = (mon.frame.height - 48.0).max(480.0);
        let viewport = Rect::new(mon.frame.x, mon.frame.y, mon.frame.width, work_h);

        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Snapshotty Recording Frame")
            .decorated(false)
            .focusable(docked_pill.is_some())
            .can_focus(docked_pill.is_some())
            .default_width(mon.frame.width.max(640.0) as i32)
            .default_height(work_h as i32)
            .build();
        win.add_css_class("snapshotty-transparent");
        win.maximize();

        let overlay = gtk4::Overlay::new();
        let area = gtk4::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_can_target(false);

        let origin_x = mon.frame.x;
        let origin_y = mon.frame.y;
        let dim_outside = active_recording && prefs.recording.recording_dim_non_selected_area;
        let is_sub_region =
            rect.width + 8.0 < mon.frame.width || rect.height + 8.0 < mon.frame.height;
        let mouse_hl_cfg = prefs.recording.mouse_highlight.clone();
        let ripples_draw = ripples.clone();
        let keys_draw = key_log.clone();
        let key_cfg = prefs.recording.keystroke_overlay.clone();

        area.set_draw_func(move |_, cr, w, h| {
            let _ = cr.save();
            cr.set_operator(cairo::Operator::Source);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
            let _ = cr.paint();
            let _ = cr.restore();

            let fw = f64::from(w);
            let fh = f64::from(h);
            let rx = (rect.x - origin_x).clamp(0.0, fw);
            let ry = (rect.y - origin_y).clamp(0.0, fh);
            let rw = rect.width.min((fw - rx).max(0.0));
            let rh = rect.height.min((fh - ry).max(0.0));

            if draw_border {
                let border_w = 3.0;
                if !is_sub_region {
                    if active_recording {
                        cr.set_source_rgba(0.94, 0.27, 0.27, 0.92);
                    } else {
                        cr.set_source_rgba(0.39, 0.40, 0.95, 0.88);
                    }
                    cr.set_line_width(border_w);
                    cr.rectangle(
                        border_w * 0.5,
                        border_w * 0.5,
                        (fw - border_w).max(1.0),
                        (fh - border_w).max(1.0),
                    );
                    let _ = cr.stroke();
                } else {
                    // Strictly clip to OUTSIDE `(rx, ry, rw, rh)` so zero border pixels bleed in.
                    let _ = cr.save();
                    cr.rectangle(0.0, 0.0, fw, fh);
                    cr.rectangle(rx, ry, rw, rh);
                    cr.set_fill_rule(cairo::FillRule::EvenOdd);
                    cr.clip();
                    cr.set_fill_rule(cairo::FillRule::Winding);

                    if dim_outside {
                        cr.set_source_rgba(0.0, 0.0, 0.0, 0.16);
                        let _ = cr.paint();
                    }

                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
                    cr.set_line_width(border_w + 2.0);
                    cr.rectangle(
                        rx - (border_w * 0.5 + 1.0),
                        ry - (border_w * 0.5 + 1.0),
                        rw + border_w + 2.0,
                        rh + border_w + 2.0,
                    );
                    let _ = cr.stroke();

                    if active_recording {
                        cr.set_source_rgba(0.94, 0.27, 0.27, 0.96);
                    } else {
                        cr.set_source_rgba(0.39, 0.40, 0.95, 0.94);
                    }
                    cr.set_line_width(border_w);
                    cr.rectangle(
                        rx - border_w * 0.5,
                        ry - border_w * 0.5,
                        rw + border_w,
                        rh + border_w,
                    );
                    let _ = cr.stroke();

                    let arm = 16.0_f64.min(rw * 0.25).min(rh * 0.25);
                    let pad = border_w + 1.0;
                    cr.set_line_width(3.0);
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.92);
                    let corners = [
                        (rx - pad, ry - pad, 1.0, 1.0),
                        (rx + rw + pad, ry - pad, -1.0, 1.0),
                        (rx - pad, ry + rh + pad, 1.0, -1.0),
                        (rx + rw + pad, ry + rh + pad, -1.0, -1.0),
                    ];
                    for (cx, cy, dx, dy) in corners {
                        cr.move_to(cx + dx * arm, cy);
                        cr.line_to(cx, cy);
                        cr.line_to(cx, cy + dy * arm);
                        let _ = cr.stroke();
                    }
                    let _ = cr.restore();
                }
            }

            if let Some(ref r_arc) = ripples_draw {
                draw_click_ripples(cr, r_arc, &mouse_hl_cfg, origin_x, origin_y);
            }
            if let Some(ref keys) = keys_draw {
                draw_keystrokes(cr, keys, &key_cfg, Rect::new(rx, ry, rw, rh));
            }
        });

        overlay.set_child(Some(&area));

        // Mount the floating pill strictly OUTSIDE `rect` when it fits without overlapping.
        let mounted_pill: Option<gtk4::Box> = if let Some(pill) = docked_pill {
            let (_, nat_w, _, _) = pill.measure(gtk4::Orientation::Horizontal, -1);
            let (_, nat_h, _, _) = pill.measure(gtk4::Orientation::Vertical, -1);
            let pw = f64::from(nat_w.max(240));
            let ph = f64::from(nat_h.max(44));
            if let Some((lx, ly)) = find_outside_pill_origin(rect, viewport, pw, ph) {
                let fixed = gtk4::Fixed::new();
                fixed.set_can_target(true);
                fixed.put(&pill, lx, ly);
                overlay.add_overlay(&fixed);
                Some(pill)
            } else {
                None
            }
        } else {
            None
        };

        win.set_child(Some(&overlay));

        let sync_input_region = {
            let win_c = win.clone();
            let pill_c = mounted_pill.clone();
            move || {
                if let Some(ref p) = pill_c
                    && p.is_visible()
                    && let Some(b) = p.compute_bounds(win_c.upcast_ref::<gtk4::Widget>())
                {
                    let r = Rect::new(
                        f64::from(b.x()),
                        f64::from(b.y()),
                        f64::from(b.width()),
                        f64::from(b.height()),
                    );
                    apply_surface_input_region(&win_c, &[r]);
                    return;
                }
                apply_surface_input_region(&win_c, &[]);
            }
        };

        {
            let sync = sync_input_region.clone();
            win.connect_map(move |_| sync());
        }

        // Start 60 Hz redraw loop when live pointer click ripples are active.
        if let Some(r_arc) = ripples {
            let stop = Arc::new(AtomicBool::new(false));
            let handle = spawn_click_monitor(coord.display.clone(), r_arc.clone(), stop.clone());
            *self.click_stop.borrow_mut() = Some(stop);
            *self.click_thread.borrow_mut() = Some(handle);

            let area_tick = area.clone();
            let had_ripples = Cell::new(false);
            let src = glib::timeout_add_local(Duration::from_millis(16), move || {
                let non_empty = r_arc.lock().map(|g| !g.is_empty()).unwrap_or(false);
                if non_empty || had_ripples.replace(non_empty) {
                    area_tick.queue_draw();
                }
                glib::ControlFlow::Continue
            });
            *self.ripple_source.borrow_mut() = Some(src);
        }

        if let Some(log) = key_log {
            let area_tick = area.clone();
            let weak = Rc::downgrade(self);
            let mut tracker = KeyTracker::new(prefs.recording.keystroke_overlay.show_all_keys);
            let hold = prefs
                .recording
                .keystroke_overlay
                .display_duration
                .clamp(0.3, 10.0);
            let src = glib::timeout_add_local(Duration::from_millis(16), move || {
                let Some(hud) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if let Some(monitor) = hud.key_monitor.borrow().as_ref() {
                    for ev in monitor.drain() {
                        if let Some(text) = tracker.on_event(ev, layout_text_of) {
                            let mut entries = log.borrow_mut();
                            entries.insert(
                                0,
                                ShownKey {
                                    text,
                                    at: Instant::now(),
                                },
                            );
                            entries.truncate(6);
                        }
                    }
                }
                let busy = {
                    let mut entries = log.borrow_mut();
                    let before = entries.len();
                    entries.retain(|k| k.at.elapsed().as_secs_f64() < hold);
                    before > 0 || !entries.is_empty()
                };
                if busy {
                    area_tick.queue_draw();
                }
                glib::ControlFlow::Continue
            });
            *self.key_source.borrow_mut() = Some(src);
        }

        coord.retain_window(&win);
        *self.frame_window.borrow_mut() = Some(win.clone());
        win.present();

        let sync60 = sync_input_region.clone();
        after_ms(60, sync60);
        let sync260 = sync_input_region;
        after_ms(260, sync260);
    }

    pub fn show_pre_toolbar(self: &Rc<Self>, target: RecordingTarget) {
        self.dismiss_pre_toolbar();
        let Some(coord) = self.coord.upgrade() else {
            return;
        };
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Recording Controls")
            .decorated(false)
            .resizable(false)
            .build();
        win.add_css_class("snapshotty-overlay-hud");

        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        root.add_css_class("snapshotty-glass");

        let prefs = coord.ctx.prefs();
        let target_kind = if let Some(w) = &target.window {
            format!("Window · {}", w.app.name)
        } else if target.display_id.is_some()
            && coord.monitors().iter().any(|m| {
                (m.frame.width - target.rect.width).abs() < 2.0
                    && (m.frame.height - target.rect.height).abs() < 2.0
            })
        {
            format!("Screen · {}", dimension_label(target.rect))
        } else {
            format!("Area · {}", dimension_label(target.rect))
        };
        let dim_lbl = gtk4::Label::new(Some(&target_kind));
        dim_lbl.add_css_class("snapshotty-hud-title");

        let gif_btn = gtk4::ToggleButton::with_label("GIF");
        // "Default Output Mode" in Settings picks the starting choice.
        gif_btn.set_active(
            target.gif
                || coord.ctx.prefs().recording.recording_output_mode
                    == snapshotty_config::RecordingOutputMode::Gif,
        );

        let clicks_btn = gtk4::ToggleButton::with_label("Clicks");
        clicks_btn.set_tooltip_text(Some("Highlight pointer clicks with ripple rings"));
        clicks_btn.set_active(prefs.recording.recording_highlight_clicks);

        // Camera picture-in-picture: only offered when the system has a camera.
        let cameras = crate::backend::camera::list_cameras();
        let cam_btn = gtk4::ToggleButton::with_label("Camera");
        cam_btn.set_sensitive(!cameras.is_empty());
        cam_btn.set_active(prefs.recording.record_camera && !cameras.is_empty());
        cam_btn.set_tooltip_text(Some(if cameras.is_empty() {
            "No camera was found"
        } else {
            "Show your camera in a corner of the recording"
        }));

        let mic_btn = gtk4::ToggleButton::with_label("Mic");
        mic_btn.set_active(prefs.recording.recording_capture_microphone);

        let sys_btn = gtk4::ToggleButton::with_label("System Audio");
        sys_btn.set_active(prefs.recording.recording_capture_audio);

        let cur_btn = gtk4::ToggleButton::with_label("Cursor");
        cur_btn.set_active(prefs.recording.recording_show_cursor);

        let rec_btn = pill_button("Record", true);
        let cancel_btn = pill_button("Cancel", false);

        root.append(&dim_lbl);
        root.append(&gif_btn);
        root.append(&clicks_btn);
        root.append(&cam_btn);
        root.append(&mic_btn);
        root.append(&sys_btn);
        root.append(&cur_btn);
        root.append(&rec_btn);
        root.append(&cancel_btn);
        win.set_child(Some(&root));

        let this = self.clone();
        let target_c = target.clone();
        let coord_click = coord.clone();
        rec_btn.connect_clicked(move |_| {
            let hl_clicks = clicks_btn.is_active();
            let with_camera = cam_btn.is_active();
            coord_click.ctx.update_preferences(|p| {
                p.recording.recording_highlight_clicks = hl_clicks;
                p.recording.record_camera = with_camera;
            });
            let prefs_now = coord_click.ctx.prefs();
            let req = StartRecordingRequest {
                rect: target_c.rect,
                display_id: target_c.display_id,
                window: target_c.window.clone(),
                matched_candidates: None,
                format: prefs_now.recording.recording_format,
                quality: prefs_now.recording.recording_quality,
                fps: prefs_now.recording.recording_fps.max(15),
                convert_to_gif: gif_btn.is_active(),
                show_cursor: cur_btn.is_active(),
                system_audio: sys_btn.is_active(),
                microphone: mic_btn.is_active(),
                record_camera: with_camera,
                output_override: None,
                is_cli_session: false,
            };
            this.dismiss_pre_toolbar();
            // Let Mutter finish unmapping the pre-recording controls before frame 1 is captured!
            let this_delayed = this.clone();
            after_ms(160, move || {
                this_delayed.start_recording_request(req);
            });
        });

        let this_cancel = self.clone();
        cancel_btn.connect_clicked(move |_| this_cancel.cancel_pre_toolbar());

        let key_ctl = gtk4::EventControllerKey::new();
        let this_esc = self.clone();
        key_ctl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                this_esc.cancel_pre_toolbar();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key_ctl);

        self.show_area_border(target.rect, false);
        coord.retain_window(&win);
        *self.pre_window.borrow_mut() = Some(win.clone());
        win.present();
    }

    pub fn start_recording_request(self: &Rc<Self>, req: StartRecordingRequest) {
        let Some(coord) = self.coord.upgrade() else {
            return;
        };
        let recorder = coord.recorder.clone();
        let this = self.clone();
        run_blocking(
            move || recorder.start_recording(req),
            move |res| match res {
                Ok(_) => this.show_live_toolbar(),
                Err(err) => {
                    if let Some(c) = this.coord.upgrade() {
                        c.abandon_automation_capture();
                        c.show_toast("Could not start recording", Some(&err.to_string()), true);
                    }
                }
            },
        );
    }

    pub fn show_live_toolbar(self: &Rc<Self>) {
        self.dismiss_live_toolbar();
        let Some(coord) = self.coord.upgrade() else {
            return;
        };
        let Some(snap) = coord.recorder.status() else {
            return;
        };
        let prefs = coord.ctx.prefs();

        let root = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        root.add_css_class("snapshotty-glass");

        let dot = gtk4::Label::new(Some("●"));
        dot.add_css_class("snapshotty-status-err");
        let time_lbl = gtk4::Label::new(Some("00:00"));
        time_lbl.add_css_class("snapshotty-hud-title");

        let pause_btn = icon_button("media-playback-pause-symbolic", "Pause / Resume");
        let pen_btn = icon_button("document-edit-symbolic", "Toggle Screen Pen");
        let restart_btn = icon_button("view-refresh-symbolic", "Restart Recording");
        let cancel_btn = icon_button("edit-delete-symbolic", "Discard Recording");
        let hide_btn = icon_button(
            "window-minimize-symbolic",
            "Hide bar (controls remain in tray icon)",
        );
        let stop_btn = pill_button("Stop", true);

        root.append(&dot);
        root.append(&time_lbl);
        root.append(&pause_btn);
        root.append(&pen_btn);
        root.append(&restart_btn);
        root.append(&cancel_btn);
        root.append(&hide_btn);
        root.append(&stop_btn);

        {
            // Same action as the tray, controls and hotkeys; the tick below updates the icon.
            let this = self.clone();
            pause_btn.connect_clicked(move |_| {
                if let Some(c) = this.coord.upgrade() {
                    c.ctx.dispatch(AppAction::PauseResumeRecording);
                }
            });
        }
        {
            let this = self.clone();
            pen_btn.connect_clicked(move |_| this.toggle_pen());
        }
        {
            let this = self.clone();
            restart_btn.connect_clicked(move |_| {
                if let Some(c) = this.coord.upgrade() {
                    c.ctx.dispatch(AppAction::RestartRecording);
                }
            });
        }
        {
            // Deleting footage asks first; the toolbar stays until the user confirms.
            let this = self.clone();
            cancel_btn.connect_clicked(move |_| {
                if let Some(c) = this.coord.upgrade() {
                    c.ctx
                        .dispatch(AppAction::ConfirmDiscardRecording { restart: false });
                }
            });
        }
        {
            let this = self.clone();
            let pill_c = root.clone();
            hide_btn.connect_clicked(move |_| {
                pill_c.set_visible(false);
                if let Some(win) = this.frame_window.borrow().as_ref() {
                    apply_surface_input_region(win, &[]);
                }
            });
        }
        {
            let this = self.clone();
            stop_btn.connect_clicked(move |_| {
                this.dismiss_live_toolbar();
                if let Some(c) = this.coord.upgrade() {
                    let rec = c.recorder.clone();
                    let c2 = c.clone();
                    run_blocking(
                        move || rec.stop(None),
                        move |res| {
                            if let Err(err) = res {
                                c2.show_toast(
                                    "Stop recording failed",
                                    Some(&err.to_string()),
                                    true,
                                );
                            }
                        },
                    );
                }
            });
        }

        let this_t = self.clone();
        let pill_tick = root.clone();
        let pause_tick = pause_btn.clone();
        let src_id = glib::timeout_add_local(Duration::from_millis(400), move || {
            let Some(c) = this_t.coord.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let Some(snap_now) = c.recorder.status() else {
                this_t.dismiss_live_toolbar();
                return glib::ControlFlow::Break;
            };
            let suffix = if snap_now.state == RecordingLifecycleState::Paused {
                " (Paused)"
            } else {
                ""
            };
            time_lbl.set_text(&format!(
                "{}{}",
                format_timer(snap_now.elapsed_seconds),
                suffix
            ));
            // Pausing can also come from the tray, the panel controls or a hotkey.
            pause_tick.set_icon_name(if snap_now.state == RecordingLifecycleState::Paused {
                "media-playback-start-symbolic"
            } else {
                "media-playback-pause-symbolic"
            });
            if let Some(win) = this_t.frame_window.borrow().as_ref() {
                if pill_tick.is_visible()
                    && let Some(b) = pill_tick.compute_bounds(win.upcast_ref::<gtk4::Widget>())
                {
                    let r = Rect::new(
                        f64::from(b.x()),
                        f64::from(b.y()),
                        f64::from(b.width()),
                        f64::from(b.height()),
                    );
                    apply_surface_input_region(win, &[r]);
                } else {
                    apply_surface_input_region(win, &[]);
                }
            }
            glib::ControlFlow::Continue
        });
        *self.timer_source.borrow_mut() = Some(src_id);

        let docked = prefs.recording.recording_hover_bar_visible.then_some(root);
        let ripples = prefs
            .recording
            .recording_highlight_clicks
            .then(|| Arc::new(Mutex::new(Vec::<LiveClickRipple>::new())));

        // Keystroke overlay: read the keyboards only while this recording runs.
        if prefs.recording.recording_show_keystrokes {
            match KeystrokeMonitor::start() {
                Ok(monitor) => {
                    *self.key_monitor.borrow_mut() = Some(monitor);
                    *self.key_log.borrow_mut() = Some(Rc::new(RefCell::new(Vec::new())));
                }
                Err(why) => coord.show_toast(
                    "Keystrokes are not shown",
                    Some(&format!("The keystroke overlay could not start: {why}.")),
                    true,
                ),
            }
        }

        // Mount border + optional click ripples + strictly-outside docked controls in one
        // click-through overlay window. If no outside margin exists (e.g. full screen), the pill
        // is automatically omitted so controls are NEVER recorded; tray icon + hotkeys control it.
        self.show_recording_stage(snap.rect, true, docked, ripples);
    }

    pub fn dismiss_live_toolbar(&self) {
        if let Some(id) = self.timer_source.borrow_mut().take() {
            id.remove();
        }
        if let Some(w) = self.live_window.borrow_mut().take() {
            w.close();
        }
        self.dismiss_area_border();
        self.close_pen();
    }

    pub fn toggle_pen(self: &Rc<Self>) {
        if self.pen_active.get() {
            self.close_pen();
        } else {
            self.open_pen();
        }
    }

    fn close_pen(&self) {
        self.pen_active.set(false);
        self.strokes.borrow_mut().clear();
        *self.current_stroke.borrow_mut() = None;
        if let Some(w) = self.pen_window.borrow_mut().take() {
            w.close();
        }
    }

    fn open_pen(self: &Rc<Self>) {
        let Some(coord) = self.coord.upgrade() else {
            return;
        };
        let mon = coord.pointer_monitor();
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Recording Pen")
            .decorated(false)
            .default_width(mon.frame.width.max(640.0) as i32)
            .default_height((mon.frame.height as i32 - 32).max(480))
            .build();
        win.add_css_class("snapshotty-transparent");
        win.add_css_class("snapshotty-overlay-surface");
        win.maximize();

        let area = gtk4::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);

        let strokes = self.strokes.clone();
        let cur = self.current_stroke.clone();
        area.set_draw_func(move |_, cr, _w, _h| {
            cr.set_source_rgba(1.0, 0.24, 0.22, 0.94);
            cr.set_line_width(4.0);
            cr.set_line_cap(cairo::LineCap::Round);
            cr.set_line_join(cairo::LineJoin::Round);
            for stroke in strokes.borrow().iter() {
                Self::paint_points(cr, &stroke.points);
            }
            if let Some(pts) = cur.borrow().as_ref() {
                Self::paint_points(cr, pts);
            }
        });

        let drag = gtk4::GestureDrag::new();
        {
            let cur_s = self.current_stroke.clone();
            let area_s = area.clone();
            drag.connect_drag_begin(move |_, x, y| {
                *cur_s.borrow_mut() = Some(vec![(x, y)]);
                area_s.queue_draw();
            });
        }
        {
            let cur_u = self.current_stroke.clone();
            let area_u = area.clone();
            drag.connect_drag_update(move |gesture, dx, dy| {
                if let Some((sx, sy)) = gesture.start_point() {
                    if let Some(pts) = cur_u.borrow_mut().as_mut() {
                        pts.push((sx + dx, sy + dy));
                    }
                    area_u.queue_draw();
                }
            });
        }
        {
            let cur_e = self.current_stroke.clone();
            let strokes_e = self.strokes.clone();
            let area_e = area.clone();
            drag.connect_drag_end(move |_, _, _| {
                if let Some(points) = cur_e.borrow_mut().take() {
                    strokes_e.borrow_mut().push(PenStroke { points });
                }
                area_e.queue_draw();
            });
        }
        area.add_controller(drag);

        let key_ctl = gtk4::EventControllerKey::new();
        let this = self.clone();
        key_ctl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                this.close_pen();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key_ctl);

        win.set_child(Some(&area));
        coord.retain_window(&win);
        self.pen_active.set(true);
        *self.pen_window.borrow_mut() = Some(win.clone());
        win.present();
    }

    fn paint_points(cr: &cairo::Context, pts: &[(f64, f64)]) {
        let Some((first, rest)) = pts.split_first() else {
            return;
        };
        cr.move_to(first.0, first.1);
        for &(x, y) in rest {
            cr.line_to(x, y);
        }
        let _ = cr.stroke();
        let _ = rounded_rect_path;
    }
}

#[allow(dead_code)]
fn _default_video_format() -> VideoFormat {
    VideoFormat::Mp4
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_pill_never_overlaps_recording_rect() {
        let vp = Rect::new(0.0, 0.0, 2560.0, 1392.0);
        let pill_w = 280.0;
        let pill_h = 48.0;

        // 1. Centered area (like user's 1552x962): places cleanly below rect!
        let r_center = Rect::new(500.0, 180.0, 1552.0, 962.0);
        let (x, y) = find_outside_pill_origin(r_center, vp, pill_w, pill_h).expect("fits below");
        let pill = Rect::new(x, y, pill_w, pill_h);
        assert!(pill.intersection(r_center).is_none());
        assert!(y >= r_center.max_y());

        // 2. Area touching bottom: places cleanly above rect!
        let r_bottom = Rect::new(500.0, 400.0, 1552.0, 992.0);
        let (x2, y2) = find_outside_pill_origin(r_bottom, vp, pill_w, pill_h).expect("fits above");
        let pill2 = Rect::new(x2, y2, pill_w, pill_h);
        assert!(pill2.intersection(r_bottom).is_none());
        assert!(y2 + pill_h <= r_bottom.y);

        // 3. Full-height left area: places cleanly to the right!
        let r_left = Rect::new(0.0, 0.0, 1800.0, 1392.0);
        let (x3, y3) = find_outside_pill_origin(r_left, vp, pill_w, pill_h).expect("fits right");
        let pill3 = Rect::new(x3, y3, pill_w, pill_h);
        assert!(pill3.intersection(r_left).is_none());
        assert!(x3 >= r_left.max_x());

        // 4. Full-screen monitor recording: returns None (docks into tray instead of recording over video!)
        let r_full = Rect::new(0.0, 0.0, 2560.0, 1440.0);
        assert!(find_outside_pill_origin(r_full, vp, pill_w, pill_h).is_none());
    }
}
