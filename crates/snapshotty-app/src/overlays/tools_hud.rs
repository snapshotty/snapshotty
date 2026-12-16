//! Overlay tools, HUDs & popups: notification toasts, delayed countdown HUD, Smart Element
//! capture (AT-SPI2/window inspector), Color Picker + multi-format result window, Screen Ruler
//! (pixel measurement via `snapshotty_measure`), Shortcut Cheat Sheet, Automation Picker HUD,
//! OCR + QR + translation result window, and Object Cutout background removal pipeline.

use super::common::*;
use super::pool::{OverlayEvent, OverlayHandler};
use super::{CaptureMeta, CompletionIntent, OverlayCoordinator};
use crate::backend::SystemClipboard;
use crate::design_system::rounded_rect_path;
use crate::state::AppAction;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use image::{DynamicImage, RgbaImage};
use snapshotty_config::GlobalShortcutKind;
use snapshotty_core::{Color, ColorPickerFormat, Point, Rect};
use snapshotty_measure::{
    MeasureAxis, MeasureEdgeScanner, MeasureFormatter, MeasurePixel, MeasureRaster, MeasureUnit,
};
use snapshotty_media::{
    ForegroundAutoCropDecision, ForegroundCutoutService, OcrContentType, OcrProviderConfig,
    OcrQrPayloadComposer, OcrService, QrCodeService, TranslationEngineSelection,
};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

// =============================================================================================
// ToastHost
// =============================================================================================

pub struct ToastHost {
    app: gtk4::Application,
    active: RefCell<Option<gtk4::Window>>,
    generation: Cell<u64>,
}

impl ToastHost {
    pub fn new(app: &gtk4::Application) -> Self {
        Self {
            app: app.clone(),
            active: RefCell::new(None),
            generation: Cell::new(0),
        }
    }

    pub fn show(&self, monitor: &OverlayMonitor, title: &str, body: Option<&str>, is_error: bool) {
        if let Some(prev) = self.active.borrow_mut().take() {
            prev.close();
        }
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);

        let win = gtk4::Window::builder()
            .application(&self.app)
            .title("Snapshotty Notification")
            .decorated(false)
            .resizable(false)
            .default_width(340)
            .build();
        win.add_css_class("snapshotty-overlay-hud");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        root.add_css_class("snapshotty-glass");
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let badge = gtk4::Label::new(Some(if is_error { "!" } else { "✓" }));
        badge.add_css_class(if is_error {
            "snapshotty-status-err"
        } else {
            "snapshotty-status-ok"
        });
        let title_lbl = gtk4::Label::new(Some(title));
        title_lbl.add_css_class("snapshotty-hud-title");
        title_lbl.set_xalign(0.0);
        title_lbl.set_hexpand(true);
        header.append(&badge);
        header.append(&title_lbl);
        root.append(&header);

        if let Some(b) = body.filter(|s| !s.trim().is_empty()) {
            let body_lbl = gtk4::Label::new(Some(b));
            body_lbl.add_css_class("snapshotty-hud-body");
            body_lbl.set_xalign(0.0);
            body_lbl.set_wrap(true);
            body_lbl.set_max_width_chars(46);
            root.append(&body_lbl);
        }

        let click = gtk4::GestureClick::new();
        let win_c = win.clone();
        click.connect_released(move |_, _, _, _| win_c.close());
        root.add_controller(click);

        win.set_child(Some(&root));
        let _ = monitor;
        win.present();
        *self.active.borrow_mut() = Some(win.clone());

        glib::timeout_add_local_once(
            Duration::from_millis(if is_error { 4200 } else { 2600 }),
            move || {
                win.close();
            },
        );
    }
}

// =============================================================================================
// CountdownHud
// =============================================================================================

pub struct CountdownHud;

impl CountdownHud {
    pub fn start(coord: &Rc<OverlayCoordinator>, seconds: u32, proceed: Box<dyn FnOnce(bool)>) {
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Delayed Capture")
            .decorated(false)
            .resizable(false)
            .default_width(220)
            .default_height(220)
            .build();
        win.add_css_class("snapshotty-overlay-hud");

        let box_v = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        box_v.add_css_class("snapshotty-glass");
        box_v.set_margin_top(24);
        box_v.set_margin_bottom(24);
        box_v.set_margin_start(28);
        box_v.set_margin_end(28);
        box_v.set_halign(gtk4::Align::Center);
        box_v.set_valign(gtk4::Align::Center);

        let num_lbl = gtk4::Label::new(Some(&seconds.to_string()));
        num_lbl.add_css_class("snapshotty-countdown-digit");
        let sub_lbl = gtk4::Label::new(Some("Capturing shortly · Esc to cancel"));
        sub_lbl.add_css_class("snapshotty-hud-body");
        let cancel_btn = pill_button("Cancel", false);

        box_v.append(&num_lbl);
        box_v.append(&sub_lbl);
        box_v.append(&cancel_btn);
        win.set_child(Some(&box_v));
        coord.retain_window(&win);
        win.present();

        let remaining = Rc::new(Cell::new(seconds));
        let finished = Rc::new(Cell::new(false));
        let callback = Rc::new(RefCell::new(Some(proceed)));

        let finish = {
            let win_c = win.clone();
            let finished_c = finished.clone();
            let cb_c = callback.clone();
            move |ok: bool| {
                if finished_c.replace(true) {
                    return;
                }
                win_c.close();
                if let Some(cb) = cb_c.borrow_mut().take() {
                    cb(ok);
                }
            }
        };

        let finish_cancel = finish.clone();
        cancel_btn.connect_clicked(move |_| finish_cancel(false));

        let key_ctl = gtk4::EventControllerKey::new();
        let finish_esc = finish.clone();
        key_ctl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                finish_esc(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key_ctl);

        let finish_tick = finish.clone();
        glib::timeout_add_local(Duration::from_secs(1), move || {
            if finished.get() {
                return glib::ControlFlow::Break;
            }
            let next = remaining.get().saturating_sub(1);
            remaining.set(next);
            if next == 0 {
                finish_tick(true);
                glib::ControlFlow::Break
            } else {
                num_lbl.set_text(&next.to_string());
                glib::ControlFlow::Continue
            }
        });
    }
}

// =============================================================================================
// SmartElementSession (AT-SPI2 + window hit highlighting)
// =============================================================================================

pub struct SmartElementSession {
    coord: Rc<OverlayCoordinator>,
    snapshot: Rc<DesktopSnapshot>,
    hover_bounds: RefCell<Option<Rect>>,
    hover_label: RefCell<String>,
    pointer: Cell<Point>,
    last_probe: Cell<Option<Instant>>,
}

impl SmartElementSession {
    pub fn start(coord: &Rc<OverlayCoordinator>) {
        if !coord.begin_session() {
            return;
        }
        let Ok(desktop_img) = coord.display.capture_full_desktop(false) else {
            coord.end_session();
            coord.show_toast(
                "Smart Element failed",
                Some("Could not snapshot the desktop."),
                true,
            );
            return;
        };
        let monitors = coord.monitors();
        let snapshot = Rc::new(DesktopSnapshot::new(desktop_img, &monitors));
        let session = Rc::new(Self {
            coord: coord.clone(),
            snapshot,
            hover_bounds: RefCell::new(None),
            hover_label: RefCell::new(String::from("Hover any UI element or press Esc")),
            pointer: Cell::new(Point::new(0.0, 0.0)),
            last_probe: Cell::new(None),
        });
        coord.pool.present(&monitors, session, "crosshair");
    }

    fn update_probe(&self, x: f64, y: f64) {
        self.pointer.set(Point::new(x, y));
        let now = Instant::now();
        if self
            .last_probe
            .get()
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(65))
        {
            return;
        }
        self.last_probe.set(Some(now));
        if let Some(hit) = self.coord.display.inspect_smart_element_at(x, y) {
            *self.hover_bounds.borrow_mut() = Some(hit.bounds);
            let mut label = hit.role;
            if let Some(l) = hit.label.filter(|s| !s.is_empty()) {
                label = format!("{label}: {l}");
            }
            if let Some(app) = hit.app_name.filter(|s| !s.is_empty()) {
                label = format!("{app} · {label}");
            }
            *self.hover_label.borrow_mut() = label;
        }
        self.coord.pool.queue_draw();
    }
}

impl OverlayHandler for SmartElementSession {
    fn draw(&self, cr: &cairo::Context, frame: Rect, _surface_index: usize) {
        self.snapshot.paint_for_frame(cr, frame);
        let rect_opt = *self.hover_bounds.borrow();
        cr.set_source_rgba(0.04, 0.06, 0.1, 0.36);
        cr.paint().ok();

        if let Some(r) = rect_opt {
            let lx = r.min_x() - frame.min_x();
            let ly = r.min_y() - frame.min_y();
            let w = r.width.max(2.0);
            let h = r.height.max(2.0);
            cr.save().ok();
            rounded_rect_path(cr, lx, ly, w, h, 8.0);
            cr.clip();
            self.snapshot.paint_for_frame(cr, frame);
            cr.restore().ok();

            rounded_rect_path(cr, lx, ly, w, h, 8.0);
            cr.set_source_rgba(0.24, 0.62, 1.0, 0.96);
            cr.set_line_width(2.5);
            cr.stroke().ok();

            let label = format!("{}  ({})", self.hover_label.borrow(), dimension_label(r));
            draw_label_pill(
                cr,
                &label,
                lx.clamp(12.0, (frame.width - 320.0).max(12.0)),
                (ly - 34.0).max(14.0),
                12.0,
                false,
            );
        } else {
            draw_label_pill(cr, &self.hover_label.borrow(), 24.0, 24.0, 12.0, false);
        }
    }

    fn on_event(&self, event: OverlayEvent) -> bool {
        match event {
            OverlayEvent::Motion { x, y, .. } => {
                self.update_probe(x, y);
                true
            }
            OverlayEvent::Press {
                button: 1, x, y, ..
            } => {
                self.update_probe(x, y);
                let chosen = *self.hover_bounds.borrow();
                self.coord.end_session();
                if let Some(rect) = chosen
                    && let Some(cropped) = self.snapshot.crop(rect)
                {
                    self.coord.complete_screenshot(
                        cropped,
                        CaptureMeta::default(),
                        CompletionIntent::AfterCapture,
                    );
                }
                true
            }
            OverlayEvent::Key {
                key: gdk::Key::Escape,
                pressed: true,
                ..
            }
            | OverlayEvent::Press { button: 3, .. } => {
                self.coord.end_session();
                true
            }
            _ => false,
        }
    }
}

// =============================================================================================
// ColorPickerSession & ColorResultWindow
// =============================================================================================

pub struct ColorResultWindow {
    window: gtk4::Window,
}

impl ColorResultWindow {
    pub fn open(coord: &Rc<OverlayCoordinator>, color: Color) -> Rc<Self> {
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Picked Color")
            .default_width(360)
            .resizable(false)
            .build();
        win.add_css_class("snapshotty-panel");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        let swatch = gtk4::DrawingArea::new();
        swatch.set_content_width(56);
        swatch.set_content_height(56);
        swatch.set_draw_func(move |_, cr, w, h| {
            rounded_rect_path(cr, 0.0, 0.0, f64::from(w), f64::from(h), 12.0);
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.25);
            cr.set_line_width(1.0);
            let _ = cr.stroke();
        });
        let primary_hex = color.format_as(ColorPickerFormat::Hex);
        let title_col = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
        let hex_lbl = gtk4::Label::new(Some(&primary_hex));
        hex_lbl.add_css_class("snapshotty-title");
        hex_lbl.set_xalign(0.0);
        let sub_lbl = gtk4::Label::new(Some(&color.format_as(ColorPickerFormat::Rgb)));
        sub_lbl.add_css_class("snapshotty-muted");
        sub_lbl.set_xalign(0.0);
        title_col.append(&hex_lbl);
        title_col.append(&sub_lbl);
        top.append(&swatch);
        top.append(&title_col);
        root.append(&top);

        for fmt in ColorPickerFormat::ALL {
            let formatted = color.format_as(fmt);
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
            let name = gtk4::Label::new(Some(fmt.label()));
            name.set_width_chars(9);
            name.set_xalign(0.0);
            name.add_css_class("snapshotty-muted");
            let val = gtk4::Label::new(Some(&formatted));
            val.set_hexpand(true);
            val.set_xalign(0.0);
            val.set_selectable(true);
            let copy_btn = pill_button("Copy", fmt == ColorPickerFormat::Hex);
            let txt = formatted.clone();
            let c_coord = coord.clone();
            copy_btn.connect_clicked(move |_| {
                let _ = SystemClipboard::copy_text(&txt);
                c_coord.show_toast("Copied color", Some(&txt), false);
            });
            row.append(&name);
            row.append(&val);
            row.append(&copy_btn);
            root.append(&row);
        }

        win.set_child(Some(&root));
        coord.retain_window(&win);
        win.present();
        Rc::new(Self { window: win })
    }

    pub fn close(&self) {
        self.window.close();
    }
}

pub struct ColorPickerSession {
    coord: Rc<OverlayCoordinator>,
    snapshot: Rc<DesktopSnapshot>,
    pointer: Cell<Point>,
    format: Cell<ColorPickerFormat>,
    sampled: Cell<Color>,
}

impl ColorPickerSession {
    pub fn start(coord: &Rc<OverlayCoordinator>) {
        if !coord.begin_session() {
            return;
        }
        let Ok(desktop_img) = coord.display.capture_full_desktop(false) else {
            coord.end_session();
            coord.show_toast(
                "Color Picker failed",
                Some("Could not snapshot desktop."),
                true,
            );
            return;
        };
        let monitors = coord.monitors();
        let snapshot = Rc::new(DesktopSnapshot::new(desktop_img, &monitors));
        let default_fmt = coord.ctx.prefs().capture.color_picker_copy_format;
        let initial_ptr = coord
            .display
            .get_pointer()
            .map(|(x, y, _)| Point::new(f64::from(x), f64::from(y)))
            .unwrap_or_else(|| monitors[0].frame.center());
        let initial_color = snapshot
            .pixel_at(initial_ptr.x, initial_ptr.y)
            .map(|[r, g, b, a]| Color::from_u8(r, g, b, a))
            .unwrap_or_else(|| Color::from_u8(255, 255, 255, 255));
        let session = Rc::new(Self {
            coord: coord.clone(),
            snapshot,
            pointer: Cell::new(initial_ptr),
            format: Cell::new(default_fmt),
            sampled: Cell::new(initial_color),
        });
        coord.pool.present(&monitors, session, "crosshair");
    }

    fn update_sample(&self, x: f64, y: f64) {
        self.pointer.set(Point::new(x, y));
        if let Some([r, g, b, a]) = self.snapshot.pixel_at(x, y) {
            self.sampled.set(Color::from_u8(r, g, b, a));
        }
        self.coord.pool.queue_draw();
    }
}

impl OverlayHandler for ColorPickerSession {
    fn draw(&self, cr: &cairo::Context, frame: Rect, _surface_index: usize) {
        self.snapshot.paint_for_frame(cr, frame);
        let pt = self.pointer.get();
        if pt.x < frame.min_x()
            || pt.x > frame.max_x()
            || pt.y < frame.min_y()
            || pt.y > frame.max_y()
        {
            return;
        }
        let lx = pt.x - frame.min_x();
        let ly = pt.y - frame.min_y();
        let radius = 58.0;
        let cx = (lx + 78.0).min(frame.width - radius - 16.0);
        let cy = (ly - 78.0).max(radius + 16.0);

        cr.save().ok();
        cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
        cr.clip();
        let grid = 11i32;
        let cell = (radius * 2.0) / f64::from(grid);
        let half = grid / 2;
        for dy in -half..=half {
            for dx in -half..=half {
                let px = pt.x + f64::from(dx);
                let py = pt.y + f64::from(dy);
                let rgba = self.snapshot.pixel_at(px, py).unwrap_or([32, 32, 32, 255]);
                cr.set_source_rgba(
                    f64::from(rgba[0]) / 255.0,
                    f64::from(rgba[1]) / 255.0,
                    f64::from(rgba[2]) / 255.0,
                    1.0,
                );
                cr.rectangle(
                    cx + (f64::from(dx + half) * cell) - cell * 0.5,
                    cy + (f64::from(dy + half) * cell) - cell * 0.5,
                    cell + 0.5,
                    cell + 0.5,
                );
                cr.fill().ok();
            }
        }
        cr.restore().ok();

        cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
        cr.set_line_width(2.0);
        cr.stroke().ok();

        cr.rectangle(cx - cell * 0.5, cy - cell * 0.5, cell, cell);
        cr.set_source_rgba(1.0, 0.9, 0.2, 0.95);
        cr.set_line_width(1.5);
        cr.stroke().ok();

        let txt = self.sampled.get().format_as(self.format.get());
        draw_label_pill(
            cr,
            &format!("{txt} · Tab: format · Click: copy"),
            (cx - 110.0).max(12.0),
            (cy + radius + 10.0).min(frame.height - 36.0),
            12.0,
            true,
        );
    }

    fn on_event(&self, event: OverlayEvent) -> bool {
        match event {
            OverlayEvent::Motion { x, y, .. } => {
                self.update_sample(x, y);
                true
            }
            OverlayEvent::Key {
                key: gdk::Key::Tab,
                pressed: true,
                ..
            } => {
                let all = ColorPickerFormat::ALL;
                let pos = all
                    .iter()
                    .position(|f| *f == self.format.get())
                    .unwrap_or(0);
                self.format.set(all[(pos + 1) % all.len()]);
                self.coord.pool.queue_draw();
                true
            }
            OverlayEvent::Press {
                button: 1, x, y, ..
            } => {
                self.update_sample(x, y);
                let color = self.sampled.get();
                let formatted = color.format_as(self.format.get());
                self.coord.end_session();
                let _ = SystemClipboard::copy_text(&formatted);
                let win = ColorResultWindow::open(&self.coord, color);
                self.coord.set_color_result(Some(win));
                self.coord
                    .show_toast("Color copied", Some(&formatted), false);
                true
            }
            OverlayEvent::Key {
                key: gdk::Key::Escape,
                pressed: true,
                ..
            }
            | OverlayEvent::Press { button: 3, .. } => {
                self.coord.end_session();
                true
            }
            _ => false,
        }
    }
}

// =============================================================================================
// RulerSession (Edge-snapping pixel measurement via `snapshotty_measure`)
// =============================================================================================

pub struct RulerSession {
    coord: Rc<OverlayCoordinator>,
    snapshot: Rc<DesktopSnapshot>,
    raster: MeasureRaster,
    pointer: Cell<Point>,
    unit: Cell<MeasureUnit>,
    anchor: Cell<Option<MeasurePixel>>,
    locked_span: RefCell<Option<snapshotty_measure::MeasureSpan>>,
}

impl RulerSession {
    pub fn start(coord: &Rc<OverlayCoordinator>) {
        if !coord.begin_session() {
            return;
        }
        let Ok(desktop_img) = coord.display.capture_full_desktop(false) else {
            coord.end_session();
            coord.show_toast("Measure failed", Some("Could not snapshot desktop."), true);
            return;
        };
        let Ok(raster) = MeasureRaster::from_rgba_image(desktop_img.clone()) else {
            coord.end_session();
            return;
        };
        let monitors = coord.monitors();
        let snapshot = Rc::new(DesktopSnapshot::new(desktop_img, &monitors));
        let initial_ptr = coord
            .display
            .get_pointer()
            .map(|(x, y, _)| Point::new(f64::from(x), f64::from(y)))
            .unwrap_or_else(|| monitors[0].frame.center());
        let session = Rc::new(Self {
            coord: coord.clone(),
            snapshot,
            raster,
            pointer: Cell::new(initial_ptr),
            // Starts in the unit chosen in Settings; Tab switches and the choice is remembered.
            unit: Cell::new(match coord.ctx.prefs().capture.screen_ruler_unit {
                snapshotty_config::MeasureUnit::Pixels => MeasureUnit::Pixels,
                snapshotty_config::MeasureUnit::Points => MeasureUnit::Points,
            }),
            anchor: Cell::new(None),
            locked_span: RefCell::new(None),
        });
        coord.pool.present(&monitors, session, "crosshair");
    }

    fn current_measurement(&self) -> Option<(Point, String)> {
        let pt = self.pointer.get();
        let (px, py) = self.snapshot.to_pixel(pt.x, pt.y);
        let scale = self.snapshot.scale().max(1.0);
        if let Some(a) = self.anchor.get() {
            let rect =
                snapshotty_measure::MeasurePixelRect::from_corners(a, MeasurePixel::new(px, py));
            let text = MeasureFormatter::label_uniform(
                snapshotty_measure::PixelMeasurement::Box(rect),
                scale,
                self.unit.get(),
            );
            return Some((pt, text));
        }
        let span = MeasureEdgeScanner::span(
            &self.raster,
            MeasurePixel::new(px, py),
            MeasureAxis::Both,
            12,
        );
        let meas = snapshotty_measure::PixelMeasurement::Span(span);
        let text = MeasureFormatter::label_uniform(meas, scale, self.unit.get());
        let label = if text.is_empty() {
            String::from("Move pointer over UI · Click to drag measure · Tab: px/pt")
        } else {
            text
        };
        *self.locked_span.borrow_mut() = Some(span);
        Some((pt, label))
    }
}

impl OverlayHandler for RulerSession {
    fn draw(&self, cr: &cairo::Context, frame: Rect, _surface_index: usize) {
        self.snapshot.paint_for_frame(cr, frame);
        let pt = self.pointer.get();
        if pt.x < frame.min_x()
            || pt.x > frame.max_x()
            || pt.y < frame.min_y()
            || pt.y > frame.max_y()
        {
            return;
        }
        let lx = pt.x - frame.min_x();
        let ly = pt.y - frame.min_y();
        let scale = self.snapshot.scale().max(1.0);

        if let Some(a) = self.anchor.get() {
            let ax = f64::from(a.x) / scale - frame.min_x();
            let ay = f64::from(a.y) / scale - frame.min_y();
            let rx = ax.min(lx);
            let ry = ay.min(ly);
            let rw = (ax - lx).abs().max(1.0);
            let rh = (ay - ly).abs().max(1.0);
            cr.set_source_rgba(0.24, 0.62, 1.0, 0.22);
            cr.rectangle(rx, ry, rw, rh);
            cr.fill_preserve().ok();
            cr.set_source_rgba(0.24, 0.62, 1.0, 0.95);
            cr.set_line_width(1.5);
            cr.stroke().ok();
        } else if let Some(span) = *self.locked_span.borrow() {
            cr.set_source_rgba(0.95, 0.35, 0.35, 0.92);
            cr.set_line_width(1.5);
            if span.right > span.left {
                cr.move_to(f64::from(span.left) / scale - frame.min_x(), ly);
                cr.line_to(f64::from(span.right) / scale - frame.min_x(), ly);
                cr.stroke().ok();
            }
            if span.bottom > span.top {
                cr.move_to(lx, f64::from(span.top) / scale - frame.min_y());
                cr.line_to(lx, f64::from(span.bottom) / scale - frame.min_y());
                cr.stroke().ok();
            }
        }

        if let Some((_, text)) = self.current_measurement() {
            draw_label_pill(
                cr,
                &text,
                (lx + 16.0).min((frame.width - 260.0).max(12.0)),
                (ly + 16.0).min((frame.height - 36.0).max(12.0)),
                12.0,
                true,
            );
        }
    }

    fn on_event(&self, event: OverlayEvent) -> bool {
        match event {
            OverlayEvent::Motion { x, y, .. } => {
                self.pointer.set(Point::new(x, y));
                let _ = self.current_measurement();
                self.coord.pool.queue_draw();
                true
            }
            OverlayEvent::Press {
                button: 1, x, y, ..
            } => {
                let (px, py) = self.snapshot.to_pixel(x, y);
                if let Some(a) = self.anchor.get() {
                    let rect = snapshotty_measure::MeasurePixelRect::from_corners(
                        a,
                        MeasurePixel::new(px, py),
                    );
                    let copied = MeasureFormatter::copy_text_uniform(
                        snapshotty_measure::PixelMeasurement::Box(rect),
                        self.snapshot.scale().max(1.0),
                        self.unit.get(),
                    );
                    let _ = SystemClipboard::copy_text(&copied);
                    self.coord
                        .show_toast("Copied measurement", Some(&copied), false);
                    self.anchor.set(None);
                } else {
                    self.anchor.set(Some(MeasurePixel::new(px, py)));
                }
                self.coord.pool.queue_draw();
                true
            }
            OverlayEvent::Key {
                key: gdk::Key::Tab,
                pressed: true,
                ..
            } => {
                let next = self.unit.get().toggled();
                self.unit.set(next);
                self.coord.ctx.update_preferences(|p| {
                    p.capture.screen_ruler_unit = match next {
                        MeasureUnit::Pixels => snapshotty_config::MeasureUnit::Pixels,
                        MeasureUnit::Points => snapshotty_config::MeasureUnit::Points,
                    };
                });
                self.coord.pool.queue_draw();
                true
            }
            OverlayEvent::Key {
                key: gdk::Key::Escape,
                pressed: true,
                ..
            }
            | OverlayEvent::Press { button: 3, .. } => {
                self.coord.end_session();
                true
            }
            _ => false,
        }
    }
}

// =============================================================================================
// ShortcutCheatSheet
// =============================================================================================

pub struct ShortcutCheatSheet {
    window: gtk4::Window,
}

impl ShortcutCheatSheet {
    pub fn open(coord: &Rc<OverlayCoordinator>) -> Rc<Self> {
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Snapshotty Keyboard Shortcuts")
            .default_width(540)
            .default_height(480)
            .build();
        win.add_css_class("snapshotty-panel");

        let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        vbox.set_margin_top(18);
        vbox.set_margin_bottom(18);
        vbox.set_margin_start(18);
        vbox.set_margin_end(18);

        let title = gtk4::Label::new(Some("Keyboard Shortcuts"));
        title.add_css_class("snapshotty-title");
        title.set_xalign(0.0);
        vbox.append(&title);

        let scroller = gtk4::ScrolledWindow::builder().vexpand(true).build();
        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let prefs = coord.ctx.prefs();
        for kind in GlobalShortcutKind::ALL {
            let chord = prefs
                .shortcuts
                .global_bindings
                .get(&kind)
                .and_then(|opt| opt.as_ref())
                .map(|s| s.format_display())
                .unwrap_or_else(|| "Unbound".to_string());
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            let lbl = gtk4::Label::new(Some(kind.display_name()));
            lbl.set_hexpand(true);
            lbl.set_xalign(0.0);
            let kbd = gtk4::Label::new(Some(&chord));
            kbd.add_css_class("snapshotty-keycap");
            row.append(&lbl);
            row.append(&kbd);
            list.append(&row);
        }
        scroller.set_child(Some(&list));
        vbox.append(&scroller);

        let close_btn = pill_button("Close", true);
        let win_c = win.clone();
        close_btn.connect_clicked(move |_| win_c.close());
        vbox.append(&close_btn);

        let key_ctl = gtk4::EventControllerKey::new();
        let win_esc = win.clone();
        key_ctl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                win_esc.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key_ctl);

        win.set_child(Some(&vbox));
        coord.retain_window(&win);
        win.present();
        Rc::new(Self { window: win })
    }

    pub fn is_open(&self) -> bool {
        self.window.is_visible()
    }

    pub fn close(&self) {
        self.window.close();
    }
}

// =============================================================================================
// AutomationPickerHud
// =============================================================================================

pub struct AutomationPickerHud {
    _window: gtk4::Window,
}

impl AutomationPickerHud {
    pub fn open(coord: &Rc<OverlayCoordinator>, files: Vec<PathBuf>) -> Rc<Self> {
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Run Automation")
            .default_width(420)
            .default_height(380)
            .build();
        win.add_css_class("snapshotty-panel");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.set_margin_top(16);
        root.set_margin_bottom(16);
        root.set_margin_start(16);
        root.set_margin_end(16);

        let title = gtk4::Label::new(Some(&format!("Run Automation ({} file(s))", files.len())));
        title.add_css_class("snapshotty-title");
        title.set_xalign(0.0);
        root.append(&title);

        let list = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let store = coord.ctx.automations.read().expect("automations lock");
        let autos = store.automations().to_vec();
        drop(store);

        for auto in autos.into_iter().filter(|a| a.enabled) {
            let btn = gtk4::Button::with_label(auto.display_name());
            btn.set_halign(gtk4::Align::Fill);
            let ctx = coord.ctx.clone();
            let id = auto.id.to_string();
            let f = files.clone();
            let win_c = win.clone();
            btn.connect_clicked(move |_| {
                ctx.dispatch(AppAction::RunAutomation {
                    ref_str: id.clone(),
                    files: f.clone(),
                    external: false,
                });
                win_c.close();
            });
            list.append(&btn);
        }

        let scroller = gtk4::ScrolledWindow::builder()
            .vexpand(true)
            .child(&list)
            .build();
        root.append(&scroller);

        win.set_child(Some(&root));
        coord.retain_window(&win);
        win.present();
        Rc::new(Self { _window: win })
    }
}

// =============================================================================================
// OCR + QR + Translation & Object Cutout Pipelines
// =============================================================================================

/// Asks whether to open the first link found in recognized text ("Detect links" in Settings). The
/// other links, if any, are listed so they can be copied from the text on the clipboard.
fn offer_links(links: &[String]) {
    let Some(first) = links.first().cloned() else {
        return;
    };
    let others = if links.len() > 1 {
        format!("\n\nAlso found:\n{}", links[1..].join("\n"))
    } else {
        String::new()
    };
    let dialog = gtk4::AlertDialog::builder()
        .modal(false)
        .message("Open the link in the text?")
        .detail(format!("{first}{others}"))
        .buttons(["Not Now", "Open Link"])
        .cancel_button(0)
        .default_button(0)
        .build();
    dialog.choose(
        gtk4::Window::NONE,
        gtk4::gio::Cancellable::NONE,
        move |choice| {
            if matches!(choice, Ok(1)) {
                crate::state::AppContext::open_url(&first);
            }
        },
    );
}

/// Splits an OCR result into the recognized text and an error to show. An image without text is not
/// an error; every other failure (engine missing, endpoint unauthorized, timeout) is.
fn ocr_text_or_error(
    result: snapshotty_media::MediaResult<snapshotty_media::OcrResult>,
) -> (Option<String>, Option<String>) {
    match result {
        Ok(r) if r.text.trim().is_empty() => (None, None),
        Ok(r) => (Some(r.text), None),
        Err(snapshotty_media::MediaError::NoTextFound) => (None, None),
        Err(e) => (None, Some(e.to_string())),
    }
}

pub fn run_ocr(coord: &Rc<OverlayCoordinator>, img: RgbaImage, translate: bool) {
    let ctx = coord.ctx.clone();
    let coord_c = coord.clone();
    run_blocking(
        move || {
            let dyn_img = DynamicImage::ImageRgba8(img);
            let prefs = ctx.prefs();
            let provider = OcrProviderConfig::from_selection(
                &prefs.ocr_translate.ocr_selected_model,
                &prefs.ocr_translate.ocr_custom_models,
                |id| {
                    ctx.secrets
                        .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                        .ok()
                        .flatten()
                },
                Some(ctx.paths.models_dir()),
            );
            let (res, ocr_error) = ocr_text_or_error(OcrService::recognize_with_content_type(
                &dyn_img,
                prefs.ocr_translate.ocr_language.as_deref(),
                OcrContentType::InterfaceText,
                &provider,
                false,
            ));
            let qrs = QrCodeService::detect(&dyn_img);
            let composed =
                OcrQrPayloadComposer::compose(res.as_deref(), &qrs, "QR Codes").unwrap_or_default();
            if !translate || composed.is_empty() {
                return (composed, None, None, ocr_error);
            }
            let target = prefs
                .ocr_translate
                .translate_target_language
                .as_deref()
                .unwrap_or("en");
            let engine = TranslationEngineSelection::from_persisted(
                &prefs.ocr_translate.translate_selected_engine,
            );
            let api_key = match &engine {
                TranslationEngineSelection::Custom(id) => ctx
                    .secrets
                    .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                    .ok()
                    .flatten(),
                TranslationEngineSelection::Builtin => None,
            };
            let translated = crate::translation::translate_text(
                &ctx,
                &composed,
                target,
                &engine,
                &prefs.ocr_translate.ocr_custom_models,
                api_key.as_deref(),
                true,
            )
            .map(|t| t.translated_text);
            let (translated, failure) = match translated {
                Ok(text) => (Some(text), None),
                Err(msg) => (None, Some(msg)),
            };
            (composed, translated, failure, ocr_error)
        },
        move |(recognized, translated, failure, ocr_error)| {
            // Say why there is no translation instead of silently showing the original.
            if let Some(msg) = &failure {
                coord_c.show_toast("Translation failed", Some(msg), true);
            }
            let display_text = translated.clone().unwrap_or_else(|| recognized.clone());
            if display_text.trim().is_empty() {
                // A broken engine (tesseract missing, remote endpoint refusing) is not the same as
                // an image without text.
                if let Some(msg) = &ocr_error {
                    coord_c.show_toast("Text recognition failed", Some(msg), true);
                    return;
                }
                coord_c.show_toast(
                    "No text found",
                    Some("Try another region with clearer text or QR code."),
                    true,
                );
                return;
            }
            let _ = SystemClipboard::copy_text(&display_text);
            if coord_c.ctx.prefs().ocr_translate.ocr_link_detection {
                offer_links(&snapshotty_media::OcrLinkDetector::detect_web_links(
                    &recognized,
                    3,
                ));
            }
            if coord_c.ctx.prefs().ocr_translate.ocr_success_notification {
                coord_c.show_toast(
                    if translated.is_some() {
                        "Translated text copied"
                    } else {
                        "Recognized text copied"
                    },
                    Some(&display_text.chars().take(120).collect::<String>()),
                    false,
                );
            }
        },
    );
}

pub fn run_cutout(coord: &Rc<OverlayCoordinator>, img: RgbaImage, mut meta: CaptureMeta) {
    let ctx = coord.ctx.clone();
    let coord_c = coord.clone();
    meta.needs_alpha = true;
    run_blocking(
        move || {
            let dyn_img = DynamicImage::ImageRgba8(img);
            let res = ForegroundCutoutService::extract_foreground(
                &dyn_img,
                Some(&ctx.paths.models_dir()),
            )?;
            let auto_crop = ctx.prefs().capture.background_cutout_auto_crop;
            let final_img = match res.auto_crop {
                ForegroundAutoCropDecision::Suggested(crop) if auto_crop => {
                    DynamicImage::ImageRgba8(res.image)
                        .crop_imm(
                            crop.min_x().max(0.0) as u32,
                            crop.min_y().max(0.0) as u32,
                            crop.width.max(1.0) as u32,
                            crop.height.max(1.0) as u32,
                        )
                        .to_rgba8()
                }
                _ => res.image,
            };
            Ok::<RgbaImage, anyhow::Error>(final_img)
        },
        move |res| match res {
            Ok(cut) => coord_c.complete_screenshot(cut, meta, CompletionIntent::AfterCapture),
            Err(err) => coord_c.show_toast("Cutout failed", Some(&err.to_string()), true),
        },
    );
}

#[cfg(test)]
mod ocr_outcome_tests {
    use super::ocr_text_or_error;
    use snapshotty_media::{MediaError, OcrEngine, OcrResult};

    fn result(text: &str) -> OcrResult {
        OcrResult {
            engine: OcrEngine::Builtin,
            profile_id: "t".into(),
            text: text.into(),
            blocks: Vec::new(),
            words: Vec::new(),
            lines: Vec::new(),
            links: Vec::new(),
            qr_payloads: Vec::new(),
            confidence: 1.0,
        }
    }

    #[test]
    fn text_passes_through_and_blank_text_is_just_empty() {
        assert_eq!(
            ocr_text_or_error(Ok(result("hello"))),
            (Some("hello".to_string()), None)
        );
        assert_eq!(ocr_text_or_error(Ok(result("  \n"))), (None, None));
    }

    #[test]
    fn no_text_is_not_an_error_but_engine_failures_are() {
        assert_eq!(
            ocr_text_or_error(Err(MediaError::NoTextFound)),
            (None, None)
        );
        let (text, err) = ocr_text_or_error(Err(MediaError::Unauthorized));
        assert!(text.is_none());
        assert!(err.unwrap().contains("unauthorized"));
        let (_, err) = ocr_text_or_error(Err(MediaError::OcrRecognitionFailed(
            "tesseract not found".into(),
        )));
        assert!(err.unwrap().contains("tesseract not found"));
    }
}
