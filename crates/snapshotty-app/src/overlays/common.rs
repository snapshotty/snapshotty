//! Shared helpers for every overlay module: image conversion, monitor discovery, desktop snapshots,
//! keyboard helpers, Cairo text helpers and the click-through [`HudLayer`] used by all floating HUDs.

use crate::backend::DisplayBackend;
use crate::design_system::apply_surface_input_region;
use anyhow::{Result, anyhow};
use gtk4::gdk;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::ModifierMask;
use snapshotty_core::{Color, Rect};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------------------------
// Image conversion
// ---------------------------------------------------------------------------------------------

/// Converts straight-alpha RGBA pixels into a premultiplied Cairo `ARgb32` surface.
pub fn rgba_to_surface(rgba: &image::RgbaImage) -> Result<cairo::ImageSurface> {
    let w = rgba.width() as i32;
    let h = rgba.height() as i32;
    if w <= 0 || h <= 0 {
        return Err(anyhow!("Invalid image dimensions ({w}x{h})"));
    }
    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h)
        .map_err(|e| anyhow!("Failed to allocate Cairo surface: {e}"))?;
    let stride = surface.stride() as usize;
    {
        let mut dst = surface
            .data()
            .map_err(|e| anyhow!("Failed to borrow Cairo surface buffer: {e}"))?;
        let src = rgba.as_raw();
        for y in 0..(h as usize) {
            let src_row = y * (w as usize) * 4;
            let dst_row = y * stride;
            for x in 0..(w as usize) {
                let si = src_row + x * 4;
                let di = dst_row + x * 4;
                let a = u32::from(src[si + 3]);
                if a == 255 {
                    dst[di] = src[si + 2];
                    dst[di + 1] = src[si + 1];
                    dst[di + 2] = src[si];
                    dst[di + 3] = 255;
                } else {
                    dst[di] = ((u32::from(src[si + 2]) * a + 127) / 255) as u8;
                    dst[di + 1] = ((u32::from(src[si + 1]) * a + 127) / 255) as u8;
                    dst[di + 2] = ((u32::from(src[si]) * a + 127) / 255) as u8;
                    dst[di + 3] = a as u8;
                }
            }
        }
    }
    Ok(surface)
}

/// Builds a `gdk::MemoryTexture` from straight-alpha RGBA pixels.
pub fn rgba_to_texture(rgba: &image::RgbaImage) -> gdk::MemoryTexture {
    let bytes = glib::Bytes::from(rgba.as_raw().as_slice());
    gdk::MemoryTexture::new(
        rgba.width() as i32,
        rgba.height() as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        (rgba.width() as usize) * 4,
    )
}

/// Runs `work` on a GIO worker thread and delivers its result to `done` on the GTK main thread.
pub fn run_blocking<T, F, C>(work: F, done: C)
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
    C: FnOnce(T) + 'static,
{
    glib::spawn_future_local(async move {
        if let Ok(value) = gio::spawn_blocking(work).await {
            done(value);
        }
    });
}

/// Runs `callback` once on the main loop after `millis`.
pub fn after_ms<F: FnOnce() + 'static>(millis: u64, callback: F) {
    glib::timeout_add_local_once(Duration::from_millis(millis), callback);
}

// ---------------------------------------------------------------------------------------------
// Monitors & desktop snapshot
// ---------------------------------------------------------------------------------------------

/// A physical monitor expressed in global logical coordinates.
#[derive(Clone)]
pub struct OverlayMonitor {
    pub name: String,
    pub frame: Rect,
    pub scale: f64,
    pub gdk: Option<gdk::Monitor>,
}

fn rect_close(a: Rect, b: Rect) -> bool {
    (a.x - b.x).abs() < 1.5
        && (a.y - b.y).abs() < 1.5
        && (a.width - b.width).abs() < 1.5
        && (a.height - b.height).abs() < 1.5
}

/// Lists monitors from GDK (for window placement) enriched with backend scale/name data.
pub fn list_monitors(display: &DisplayBackend) -> Vec<OverlayMonitor> {
    let infos = display.list_displays();
    let mut out = Vec::new();
    if let Some(gd) = gdk::Display::default() {
        let model = gd.monitors();
        for i in 0..model.n_items() {
            let Some(obj) = model.item(i) else { continue };
            let Ok(mon) = obj.downcast::<gdk::Monitor>() else {
                continue;
            };
            let g = mon.geometry();
            let frame = Rect::new(
                f64::from(g.x()),
                f64::from(g.y()),
                f64::from(g.width()),
                f64::from(g.height()),
            );
            if frame.width <= 0.0 || frame.height <= 0.0 {
                continue;
            }
            let matched = infos.iter().find(|d| rect_close(d.frame, frame));
            out.push(OverlayMonitor {
                name: matched
                    .map(|d| d.name.clone())
                    .or_else(|| mon.connector().map(|c| c.to_string()))
                    .unwrap_or_else(|| format!("Display {}", i + 1)),
                frame,
                scale: matched
                    .map(|d| d.scale)
                    .filter(|s| *s > 0.0)
                    .unwrap_or_else(|| f64::from(mon.scale_factor().max(1))),
                gdk: Some(mon),
            });
        }
    }
    if out.is_empty() {
        for d in &infos {
            out.push(OverlayMonitor {
                name: d.name.clone(),
                frame: d.frame,
                scale: d.scale.max(1.0),
                gdk: None,
            });
        }
    }
    if out.is_empty() {
        out.push(OverlayMonitor {
            name: "Display 1".into(),
            frame: Rect::new(0.0, 0.0, 1920.0, 1080.0),
            scale: 1.0,
            gdk: None,
        });
    }
    out
}

/// Union of all monitor frames.
pub fn monitors_bounds(monitors: &[OverlayMonitor]) -> Rect {
    let mut it = monitors.iter();
    let Some(first) = it.next() else {
        return Rect::new(0.0, 0.0, 1920.0, 1080.0);
    };
    it.fold(first.frame, |acc, m| acc.union(m.frame))
}

/// Index of the monitor containing `(x, y)` (falls back to the nearest / first monitor).
pub fn monitor_index_at(monitors: &[OverlayMonitor], x: f64, y: f64) -> usize {
    let p = snapshotty_core::Point::new(x, y);
    if let Some(i) = monitors.iter().position(|m| m.frame.contains_point(p)) {
        return i;
    }
    let mut best = 0usize;
    let mut best_d = f64::MAX;
    for (i, m) in monitors.iter().enumerate() {
        let c = m.frame.center();
        let d = c.distance_to(p);
        if d < best_d {
            best_d = d;
            best = i;
        }
    }
    best
}

/// Index of the monitor with the most overlap with `rect`.
pub fn monitor_index_for_rect(monitors: &[OverlayMonitor], rect: Rect) -> usize {
    let mut best = 0usize;
    let mut best_area = -1.0f64;
    for (i, m) in monitors.iter().enumerate() {
        let area = m
            .frame
            .intersection(rect)
            .map(|r| r.width * r.height)
            .unwrap_or(0.0);
        if area > best_area {
            best_area = area;
            best = i;
        }
    }
    best
}

/// A frozen capture of the whole desktop with logical ↔ pixel mapping.
pub struct DesktopSnapshot {
    pub image: Arc<image::RgbaImage>,
    /// Global logical bounds covered by the image.
    pub bounds: Rect,
    pub scale_x: f64,
    pub scale_y: f64,
    surface: RefCell<Option<cairo::ImageSurface>>,
}

impl DesktopSnapshot {
    pub fn new(image: image::RgbaImage, monitors: &[OverlayMonitor]) -> Self {
        let mut bounds = monitors_bounds(monitors);
        let w = f64::from(image.width().max(1));
        let h = f64::from(image.height().max(1));
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            bounds = Rect::new(0.0, 0.0, w, h);
        }
        Self {
            scale_x: w / bounds.width,
            scale_y: h / bounds.height,
            image: Arc::new(image),
            bounds,
            surface: RefCell::new(None),
        }
    }

    /// Average pixels-per-logical-point of the snapshot.
    pub fn scale(&self) -> f64 {
        (self.scale_x + self.scale_y) * 0.5
    }

    /// Converts a global logical rectangle into clamped pixel coordinates `(x, y, w, h)`.
    pub fn pixel_rect(&self, r: Rect) -> Option<(u32, u32, u32, u32)> {
        let r = r.standardized();
        let x0 = ((r.x - self.bounds.x) * self.scale_x).floor().max(0.0);
        let y0 = ((r.y - self.bounds.y) * self.scale_y).floor().max(0.0);
        let x1 = ((r.max_x() - self.bounds.x) * self.scale_x)
            .ceil()
            .min(f64::from(self.image.width()));
        let y1 = ((r.max_y() - self.bounds.y) * self.scale_y)
            .ceil()
            .min(f64::from(self.image.height()));
        if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
            return None;
        }
        Some((x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
    }

    /// Crops the snapshot to a global logical rectangle.
    pub fn crop(&self, r: Rect) -> Option<image::RgbaImage> {
        let (x, y, w, h) = self.pixel_rect(r)?;
        Some(image::imageops::crop_imm(&*self.image, x, y, w, h).to_image())
    }

    /// Pixel under a global logical coordinate.
    pub fn pixel_at(&self, gx: f64, gy: f64) -> Option<[u8; 4]> {
        let (px, py) = self.to_pixel(gx, gy);
        if px < 0 || py < 0 || px >= self.image.width() as i32 || py >= self.image.height() as i32 {
            return None;
        }
        Some(self.image.get_pixel(px as u32, py as u32).0)
    }

    /// Converts a global logical point into image pixel coordinates.
    pub fn to_pixel(&self, gx: f64, gy: f64) -> (i32, i32) {
        (
            ((gx - self.bounds.x) * self.scale_x).floor() as i32,
            ((gy - self.bounds.y) * self.scale_y).floor() as i32,
        )
    }

    /// Cached Cairo surface (built lazily, premultiplied).
    pub fn surface(&self) -> Option<cairo::ImageSurface> {
        if self.surface.borrow().is_none() {
            let built = rgba_to_surface(&self.image).ok();
            *self.surface.borrow_mut() = built;
        }
        self.surface.borrow().clone()
    }

    /// Paints the part of the snapshot covered by a surface whose top-left is `frame` (global logical).
    pub fn paint_for_frame(&self, cr: &cairo::Context, frame: Rect) {
        let Some(surface) = self.surface() else {
            return;
        };
        let _ = cr.save();
        cr.translate(self.bounds.x - frame.x, self.bounds.y - frame.y);
        cr.scale(1.0 / self.scale_x, 1.0 / self.scale_y);
        let _ = cr.set_source_surface(&surface, 0.0, 0.0);
        cr.source().set_filter(cairo::Filter::Fast);
        let _ = cr.paint();
        let _ = cr.restore();
    }
}

// ---------------------------------------------------------------------------------------------
// Keyboard helpers
// ---------------------------------------------------------------------------------------------

/// Canonical (`normalize_shortcut_key`-compatible) key string for a GDK key value.
pub fn key_to_string(key: gdk::Key) -> String {
    if let Some(c) = key.to_unicode() {
        if c == ' ' {
            return "Space".to_string();
        }
        if !c.is_control() {
            return c.to_uppercase().collect();
        }
    }
    match key.name().as_deref() {
        Some("Return") | Some("KP_Enter") | Some("ISO_Enter") => "Return".to_string(),
        Some("Escape") => "Escape".to_string(),
        Some("BackSpace") => "Backspace".to_string(),
        Some("Delete") | Some("KP_Delete") => "Delete".to_string(),
        Some("Tab") | Some("ISO_Left_Tab") => "Tab".to_string(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Converts GDK modifier flags into the platform-neutral [`ModifierMask`].
pub fn modifier_mask(state: gdk::ModifierType) -> ModifierMask {
    let mut mask = ModifierMask::NONE;
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        mask = mask.union(ModifierMask::SHIFT);
    }
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        mask = mask.union(ModifierMask::CONTROL);
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        mask = mask.union(ModifierMask::ALT);
    }
    if state.contains(gdk::ModifierType::SUPER_MASK) {
        mask = mask.union(ModifierMask::SUPER);
    }
    mask
}

/// Whether a key event matches a configured shortcut.
pub fn shortcut_matches(
    cfg: &snapshotty_config::ShortcutConfig,
    key: gdk::Key,
    state: gdk::ModifierType,
) -> bool {
    cfg.matches(&key_to_string(key), modifier_mask(state))
}

/// Digit (`0..=9`) typed by `key`, if any (supports the keypad).
pub fn key_digit(key: gdk::Key) -> Option<u32> {
    key.to_unicode().and_then(|c| c.to_digit(10))
}

// ---------------------------------------------------------------------------------------------
// Cairo helpers
// ---------------------------------------------------------------------------------------------

pub fn set_color(cr: &cairo::Context, c: Color) {
    cr.set_source_rgba(c.r, c.g, c.b, c.a);
}

pub fn set_font(cr: &cairo::Context, size: f64, bold: bool, mono: bool) {
    cr.select_font_face(
        if mono { "Monospace" } else { "Sans" },
        cairo::FontSlant::Normal,
        if bold {
            cairo::FontWeight::Bold
        } else {
            cairo::FontWeight::Normal
        },
    );
    cr.set_font_size(size);
}

/// Width/height of `text` for the currently selected font.
pub fn text_size(cr: &cairo::Context, text: &str) -> (f64, f64) {
    cr.text_extents(text)
        .map(|e| (e.x_advance(), e.height()))
        .unwrap_or((0.0, 0.0))
}

/// Draws a rounded dark pill with `text`; returns its rectangle. `(x, y)` is the top-left corner.
pub fn draw_label_pill(
    cr: &cairo::Context,
    text: &str,
    x: f64,
    y: f64,
    font_size: f64,
    mono: bool,
) -> Rect {
    set_font(cr, font_size, true, mono);
    let (tw, _) = text_size(cr, text);
    let pad_x = 9.0;
    let h = font_size + 10.0;
    let w = tw + pad_x * 2.0;
    crate::design_system::rounded_rect_path(cr, x, y, w, h, h * 0.5);
    cr.set_source_rgba(0.07, 0.08, 0.11, 0.86);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
    cr.set_line_width(1.0);
    let _ = cr.stroke();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.96);
    cr.move_to(x + pad_x, y + h * 0.5 + font_size * 0.35);
    let _ = cr.show_text(text);
    Rect::new(x, y, w, h)
}

/// `W × H` label for a rectangle in logical points.
pub fn dimension_label(r: Rect) -> String {
    format!("{} × {}", r.width.round() as i64, r.height.round() as i64)
}

/// `MM:SS` timer text.
pub fn format_timer(total_seconds: u64) -> String {
    format!("{:02}:{:02}", total_seconds / 60, total_seconds % 60)
}

// ---------------------------------------------------------------------------------------------
// HudLayer: transparent click-through fullscreen window hosting absolutely positioned widgets
// ---------------------------------------------------------------------------------------------

/// A transparent fullscreen window on one monitor whose pointer input region is limited to the
/// bounds of the widgets placed inside it, so every other click passes through to the desktop.
pub struct HudLayer {
    pub window: gtk4::Window,
    pub fixed: gtk4::Fixed,
    pub frame: Cell<Rect>,
    children: RefCell<Vec<gtk4::Widget>>,
    extra_regions: RefCell<Vec<Rect>>,
    full_input: Cell<bool>,
}

impl HudLayer {
    pub fn new(app: &gtk4::Application, title: &str, monitor: &OverlayMonitor) -> Rc<Self> {
        let window = gtk4::Window::new();
        window.set_application(Some(app));
        window.set_title(Some(title));
        window.set_decorated(false);
        window.set_resizable(false);
        window.add_css_class("snapshotty-transparent");
        let fixed = gtk4::Fixed::new();
        window.set_child(Some(&fixed));
        window.set_default_size(monitor.frame.width as i32, monitor.frame.height as i32);
        let layer = Rc::new(Self {
            window,
            fixed,
            frame: Cell::new(monitor.frame),
            children: RefCell::new(Vec::new()),
            extra_regions: RefCell::new(Vec::new()),
            full_input: Cell::new(false),
        });
        layer.place_on(monitor);
        let weak = Rc::downgrade(&layer);
        glib::timeout_add_local(Duration::from_millis(250), move || {
            let Some(layer) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if layer.window.is_visible() {
                layer.refresh_input_region();
            }
            glib::ControlFlow::Continue
        });
        layer
    }

    fn place_on(&self, monitor: &OverlayMonitor) {
        self.frame.set(monitor.frame);
        match &monitor.gdk {
            Some(m) => self.window.fullscreen_on_monitor(m),
            None => self.window.fullscreen(),
        }
    }

    /// Re-targets the layer to another monitor.
    pub fn move_to_monitor(&self, monitor: &OverlayMonitor) {
        self.place_on(monitor);
    }

    /// Places `widget` at window-local logical coordinates.
    pub fn put(&self, widget: &impl IsA<gtk4::Widget>, x: f64, y: f64) {
        self.fixed.put(widget, x, y);
        self.children.borrow_mut().push(widget.clone().upcast());
        self.schedule_region_update();
    }

    pub fn move_widget(&self, widget: &impl IsA<gtk4::Widget>, x: f64, y: f64) {
        self.fixed.move_(widget, x, y);
        self.schedule_region_update();
    }

    pub fn remove(&self, widget: &impl IsA<gtk4::Widget>) {
        let w: gtk4::Widget = widget.clone().upcast();
        self.children.borrow_mut().retain(|c| c != &w);
        if w.parent().as_ref() == Some(self.fixed.upcast_ref::<gtk4::Widget>()) {
            self.fixed.remove(&w);
        }
        self.schedule_region_update();
    }

    pub fn clear(&self) {
        let kids: Vec<gtk4::Widget> = self.children.borrow_mut().drain(..).collect();
        for k in kids {
            if k.parent().as_ref() == Some(self.fixed.upcast_ref::<gtk4::Widget>()) {
                self.fixed.remove(&k);
            }
        }
        self.schedule_region_update();
    }

    /// Converts a global logical point to window-local coordinates.
    pub fn to_local(&self, gx: f64, gy: f64) -> (f64, f64) {
        let f = self.frame.get();
        (gx - f.x, gy - f.y)
    }

    /// Extra window-local interactive regions that are not widgets (e.g. a pen canvas).
    pub fn set_extra_regions(&self, rects: Vec<Rect>) {
        *self.extra_regions.borrow_mut() = rects;
        self.schedule_region_update();
    }

    /// When `true` the whole window receives pointer input (e.g. pen drawing mode).
    pub fn set_full_input(&self, full: bool) {
        self.full_input.set(full);
        self.schedule_region_update();
    }

    fn schedule_region_update(&self) {
        let window = self.window.clone();
        let fixed = self.fixed.clone();
        let _ = (&window, &fixed);
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = win)]
            self.window,
            move || {
                if win.is_visible() {
                    win.queue_resize();
                }
            }
        ));
    }

    pub fn refresh_input_region(&self) {
        if self.window.surface().is_none() {
            return;
        }
        let mut rects: Vec<Rect> = Vec::new();
        if self.full_input.get() {
            let f = self.frame.get();
            rects.push(Rect::new(0.0, 0.0, f.width, f.height));
        } else {
            let win_widget: &gtk4::Widget = self.window.upcast_ref();
            for child in self.children.borrow().iter() {
                if !child.is_visible() || !child.is_mapped() {
                    continue;
                }
                if let Some(b) = child.compute_bounds(win_widget) {
                    rects.push(Rect::new(
                        f64::from(b.x()),
                        f64::from(b.y()),
                        f64::from(b.width()),
                        f64::from(b.height()),
                    ));
                }
            }
            rects.extend(self.extra_regions.borrow().iter().copied());
        }
        apply_surface_input_region(&self.window, &rects);
    }

    pub fn present(&self) {
        self.window.present();
        let weak_win = self.window.downgrade();
        after_ms(60, move || {
            let _ = weak_win.upgrade();
        });
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }

    pub fn close(&self) {
        self.clear();
        self.window.close();
    }
}

/// Applies the standard glass HUD styling to a widget container.
pub fn style_glass(widget: &impl IsA<gtk4::Widget>) {
    widget.add_css_class("snapshotty-glass-panel");
}

/// Builds a flat icon button (`snapshotty-squircle`) with a tooltip.
pub fn icon_button(icon_name: &str, tooltip: &str) -> gtk4::Button {
    let btn = gtk4::Button::from_icon_name(icon_name);
    btn.add_css_class("snapshotty-squircle");
    btn.set_tooltip_text(Some(tooltip));
    btn.set_focusable(false);
    btn
}

/// Builds a pill button with a label.
pub fn pill_button(label: &str, primary: bool) -> gtk4::Button {
    let btn = gtk4::Button::with_label(label);
    btn.add_css_class(if primary {
        "snapshotty-pill-primary"
    } else {
        "snapshotty-pill"
    });
    btn.set_focusable(false);
    btn
}
