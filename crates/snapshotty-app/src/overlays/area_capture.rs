//! Interactive area selection overlay: frozen desktop snapshot, scrim, 8 resize handles, `W × H`
//! pill, window snapping (`A`), move (`Space`), aspect lock (`Shift`), magnifier loupe, capture
//! toolbar pill and inline annotate bar.

use super::OverlayCoordinator;
use super::common::*;
use super::pool::{OverlayEvent, OverlayHandler, OverlayPool};
use crate::backend::SystemClipboard;
use crate::design_system::rounded_rect_path;
use gtk4::gdk;
use gtk4::prelude::*;
use image::RgbaImage;
use snapshotty_annotate::{
    AnnotateState, AnnotationCreationContext, AnnotationFactory, AnnotationRenderer, EditorMode,
};
use snapshotty_config::{
    AnnotationToolType, CaptureToolbarBuiltin, CaptureToolbarItem, MagnifierSizeOption,
    OverlayShortcutKind, Preferences,
};
use snapshotty_core::{Color, ColorPickerFormat, Point, Rect};
use snapshotty_proto::CliWindow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use uuid::Uuid;

/// Why the area is being selected.
#[derive(Debug, Clone, PartialEq)]
pub enum AreaPurpose {
    Screenshot,
    Ocr { translate: bool },
    Cutout,
    Scrolling,
    Recording { gif: bool },
}

#[derive(Debug, Clone)]
pub struct AreaOptions {
    pub purpose: AreaPurpose,
    pub initial_window_mode: bool,
    pub inline_annotate: bool,
    pub delayed: bool,
    pub via_toolbar: bool,
}

/// Action chosen from the capture toolbar (or implied by Enter / the purpose).
#[derive(Debug, Clone, PartialEq)]
pub enum ToolbarAction {
    Screenshot,
    Copy,
    Save,
    Upload,
    Pin,
    Annotate,
    Ocr,
    Record,
    Gif,
    Scroll,
    Automation(Uuid),
}

/// Outcome of a finished selection.
#[derive(Clone)]
pub struct AreaResult {
    pub purpose: AreaPurpose,
    pub action: ToolbarAction,
    /// Selected region in global logical coordinates.
    pub rect: Rect,
    pub window: Option<CliWindow>,
    /// `true` when the selection is exactly a snapped window (so a window capture can be used).
    pub window_untouched: bool,
    pub snapshot: Option<Rc<DesktopSnapshot>>,
    /// Rendered image when the inline annotate overlay produced one.
    pub annotated: Option<RgbaImage>,
    pub delayed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Handle {
    N,
    S,
    E,
    W,
    NE,
    NW,
    SE,
    SW,
}

#[derive(Clone)]
enum Drag {
    None,
    Creating { anchor: Point },
    Moving { grab: Point },
    Resizing { handle: Handle, orig: Rect },
    Annotating { start: Point, path: Vec<Point> },
}

const SLOP: f64 = 4.0;
const HANDLE: f64 = 9.0;
const ANNOTATE_TOOLS: [(AnnotationToolType, &str, &str); 10] = [
    (AnnotationToolType::Rectangle, "▭", "Rectangle"),
    (AnnotationToolType::FilledRectangle, "▮", "Filled rectangle"),
    (AnnotationToolType::Oval, "◯", "Oval"),
    (AnnotationToolType::Arrow, "↗", "Arrow"),
    (AnnotationToolType::Line, "╱", "Line"),
    (AnnotationToolType::Pencil, "✎", "Pencil"),
    (AnnotationToolType::Highlighter, "▬", "Highlighter"),
    (AnnotationToolType::Blur, "▦", "Blur"),
    (AnnotationToolType::Spotlight, "◐", "Spotlight"),
    (AnnotationToolType::Counter, "①", "Counter"),
];
const ANNOTATE_COLORS: [u32; 8] = [
    0xEF4444, 0xF59E0B, 0xFACC15, 0x22C55E, 0x3B82F6, 0x8B5CF6, 0xFFFFFF, 0x111827,
];

struct InlineAnnotate {
    state: AnnotateState,
    surface: Option<cairo::ImageSurface>,
    tool: AnnotationToolType,
}

struct AreaState {
    selection: Option<Rect>,
    drag: Drag,
    pointer: Point,
    last_pointer: Point,
    mods: gdk::ModifierType,
    window_snap: bool,
    hovered: Option<usize>,
    pressed_window: Option<usize>,
    selected_window: Option<usize>,
    window_untouched: bool,
    space_down: bool,
    loupe_on: bool,
    loupe_zoom: f64,
    adjusting: bool,
    press_origin: Point,
    moved: bool,
    annotate: Option<InlineAnnotate>,
    finished: bool,
    cursor: &'static str,
    toolbar_rect: Option<Rect>,
}

struct ToolbarUi {
    widget: gtk4::Box,
    surface_index: usize,
}

pub struct AreaCaptureSession {
    coord: Weak<OverlayCoordinator>,
    pool: Rc<OverlayPool>,
    opts: AreaOptions,
    prefs: Preferences,
    snapshot: Option<Rc<DesktopSnapshot>>,
    bounds: Rect,
    monitors: Vec<OverlayMonitor>,
    windows: Vec<CliWindow>,
    state: RefCell<AreaState>,
    toolbar: RefCell<Option<ToolbarUi>>,
    weak_self: Weak<AreaCaptureSession>,
    busy_toolbar: Cell<bool>,
}

fn handle_cursor(h: Handle) -> &'static str {
    match h {
        Handle::N => "n-resize",
        Handle::S => "s-resize",
        Handle::E => "e-resize",
        Handle::W => "w-resize",
        Handle::NE => "ne-resize",
        Handle::NW => "nw-resize",
        Handle::SE => "se-resize",
        Handle::SW => "sw-resize",
    }
}

fn handle_points(r: Rect) -> [(Handle, f64, f64); 8] {
    let cx = r.x + r.width * 0.5;
    let cy = r.y + r.height * 0.5;
    [
        (Handle::NW, r.x, r.y),
        (Handle::N, cx, r.y),
        (Handle::NE, r.max_x(), r.y),
        (Handle::E, r.max_x(), cy),
        (Handle::SE, r.max_x(), r.max_y()),
        (Handle::S, cx, r.max_y()),
        (Handle::SW, r.x, r.max_y()),
        (Handle::W, r.x, cy),
    ]
}

fn hit_handle(r: Rect, p: Point) -> Option<Handle> {
    let tol = 9.0;
    let mut best: Option<(Handle, f64)> = None;
    for (h, hx, hy) in handle_points(r) {
        let d = Point::new(hx, hy).distance_to(p);
        if d <= tol && best.map(|(_, bd)| d < bd).unwrap_or(true) {
            best = Some((h, d));
        }
    }
    if let Some((h, _)) = best {
        return Some(h);
    }
    // Edge bands for large selections.
    let band = 5.0;
    let inside_x = p.x >= r.x - band && p.x <= r.max_x() + band;
    let inside_y = p.y >= r.y - band && p.y <= r.max_y() + band;
    if inside_x && (p.y - r.y).abs() <= band {
        return Some(Handle::N);
    }
    if inside_x && (p.y - r.max_y()).abs() <= band {
        return Some(Handle::S);
    }
    if inside_y && (p.x - r.x).abs() <= band {
        return Some(Handle::W);
    }
    if inside_y && (p.x - r.max_x()).abs() <= band {
        return Some(Handle::E);
    }
    None
}

fn resize_rect(orig: Rect, h: Handle, p: Point, keep_aspect: bool) -> Rect {
    let mut l = orig.x;
    let mut r = orig.max_x();
    let mut t = orig.y;
    let mut b = orig.max_y();
    match h {
        Handle::W | Handle::NW | Handle::SW => l = p.x,
        Handle::E | Handle::NE | Handle::SE => r = p.x,
        _ => {}
    }
    match h {
        Handle::N | Handle::NE | Handle::NW => t = p.y,
        Handle::S | Handle::SE | Handle::SW => b = p.y,
        _ => {}
    }
    if keep_aspect && orig.width > 1.0 && orig.height > 1.0 {
        let ratio = orig.width / orig.height;
        let corner = matches!(h, Handle::NE | Handle::NW | Handle::SE | Handle::SW);
        if corner {
            let w = (r - l).abs();
            let hh = w / ratio;
            match h {
                Handle::SE | Handle::SW => b = t + hh * (b - t).signum(),
                _ => {
                    t = b - hh * (b - t).signum().clamp(-1.0, 1.0).abs().max(1.0) * (b - t).signum()
                }
            }
        } else if matches!(h, Handle::E | Handle::W) {
            let w = (r - l).abs();
            let hh = w / ratio;
            let cy = orig.y + orig.height * 0.5;
            t = cy - hh * 0.5;
            b = cy + hh * 0.5;
        } else {
            let hh = (b - t).abs();
            let w = hh * ratio;
            let cx = orig.x + orig.width * 0.5;
            l = cx - w * 0.5;
            r = cx + w * 0.5;
        }
    }
    Rect::from_points(Point::new(l, t), Point::new(r, b))
}

fn lock_square(anchor: Point, p: Point) -> Point {
    let dx = p.x - anchor.x;
    let dy = p.y - anchor.y;
    let s = dx.abs().max(dy.abs());
    Point::new(
        anchor.x + s * if dx < 0.0 { -1.0 } else { 1.0 },
        anchor.y + s * if dy < 0.0 { -1.0 } else { 1.0 },
    )
}

fn clamp_point(p: Point, bounds: Rect) -> Point {
    Point::new(
        p.x.clamp(bounds.x, bounds.max_x()),
        p.y.clamp(bounds.y, bounds.max_y()),
    )
}

fn toolbar_item_action(item: &CaptureToolbarItem) -> ToolbarAction {
    match item {
        CaptureToolbarItem::Builtin(b) => match b {
            CaptureToolbarBuiltin::Screenshot => ToolbarAction::Screenshot,
            CaptureToolbarBuiltin::Copy => ToolbarAction::Copy,
            CaptureToolbarBuiltin::Save => ToolbarAction::Save,
            CaptureToolbarBuiltin::Upload => ToolbarAction::Upload,
            CaptureToolbarBuiltin::Pin => ToolbarAction::Pin,
            CaptureToolbarBuiltin::Annotate => ToolbarAction::Annotate,
            CaptureToolbarBuiltin::Ocr => ToolbarAction::Ocr,
            CaptureToolbarBuiltin::Record => ToolbarAction::Record,
            CaptureToolbarBuiltin::Gif => ToolbarAction::Gif,
            CaptureToolbarBuiltin::Scroll => ToolbarAction::Scroll,
        },
        CaptureToolbarItem::Automation(id) => ToolbarAction::Automation(*id),
    }
}

fn builtin_icon(b: CaptureToolbarBuiltin) -> (&'static str, &'static str) {
    match b {
        CaptureToolbarBuiltin::Screenshot => ("camera-photo-symbolic", "Capture"),
        CaptureToolbarBuiltin::Copy => ("edit-copy-symbolic", "Copy"),
        CaptureToolbarBuiltin::Save => ("document-save-symbolic", "Save"),
        CaptureToolbarBuiltin::Upload => ("send-to-symbolic", "Upload to cloud"),
        CaptureToolbarBuiltin::Pin => ("view-pin-symbolic", "Pin to screen"),
        CaptureToolbarBuiltin::Annotate => ("document-edit-symbolic", "Annotate"),
        CaptureToolbarBuiltin::Ocr => ("insert-text-symbolic", "Recognize text"),
        CaptureToolbarBuiltin::Record => ("media-record-symbolic", "Record video"),
        CaptureToolbarBuiltin::Gif => ("image-x-generic-symbolic", "Record GIF"),
        CaptureToolbarBuiltin::Scroll => ("go-down-symbolic", "Scrolling capture"),
    }
}

impl AreaCaptureSession {
    /// Captures the desktop snapshot off-thread (skipped for live recording selectors so no
    /// screenshot flash occurs), then presents the pooled overlay windows.
    pub fn start(coord: &Rc<OverlayCoordinator>, opts: AreaOptions) {
        if !coord.begin_session() {
            return;
        }
        let prefs = coord.ctx.prefs();
        let freeze = prefs.capture.freeze_area;
        let cursor = freeze && prefs.capture.screenshot_show_cursor;
        let is_live_recording = matches!(opts.purpose, AreaPurpose::Recording { .. });
        let display = coord.display.clone();
        let monitors = coord.monitors();
        let include_own = prefs.capture.screenshot_include_own_app;
        let coord2 = coord.clone();
        run_blocking(
            move || {
                let img = if is_live_recording {
                    Ok(None)
                } else {
                    display.capture_full_desktop(cursor).map(Some)
                };
                let windows = display.list_windows(false);
                (img, windows)
            },
            move |(img, windows)| {
                let snapshot = match img {
                    Ok(Some(i)) => Some(Rc::new(DesktopSnapshot::new(i, &monitors))),
                    Ok(None) => None,
                    Err(err) => {
                        coord2.on_area_cancelled();
                        coord2.ctx.play_sound("failed");
                        coord2.show_toast(
                            "Screen capture unavailable",
                            Some(&err.to_string()),
                            true,
                        );
                        return;
                    }
                };
                let windows: Vec<CliWindow> = windows
                    .into_iter()
                    .filter(|w| {
                        let title = w.title.as_deref().unwrap_or("");
                        let app_l = w.app.name.to_ascii_lowercase();
                        let is_shell_backdrop = app_l == "gnome-shell"
                            || title.starts_with("Desktop Icons")
                            || title == "Main stage";
                        w.is_on_screen
                            && !is_shell_backdrop
                            && w.frame.width > 8.0
                            && w.frame.height > 8.0
                            && (include_own || !title.starts_with("Snapshotty"))
                    })
                    .collect();
                let session = Self::new(&coord2, opts, prefs, snapshot, monitors.clone(), windows);
                let handler: Rc<dyn OverlayHandler> = session.clone();
                if is_live_recording {
                    coord2.pool.present_live(&monitors, handler, "crosshair");
                } else {
                    coord2.pool.present(&monitors, handler, "crosshair");
                }
            },
        );
    }

    fn new(
        coord: &Rc<OverlayCoordinator>,
        opts: AreaOptions,
        prefs: Preferences,
        snapshot: Option<Rc<DesktopSnapshot>>,
        monitors: Vec<OverlayMonitor>,
        windows: Vec<CliWindow>,
    ) -> Rc<Self> {
        let bounds = snapshot
            .as_ref()
            .map(|s| s.bounds)
            .unwrap_or_else(|| monitors_bounds(&monitors));
        let pointer = coord
            .display
            .get_pointer()
            .map(|(x, y, _)| Point::new(f64::from(x), f64::from(y)))
            .unwrap_or_else(|| monitors[0].frame.center());
        let state = AreaState {
            selection: None,
            drag: Drag::None,
            pointer,
            last_pointer: pointer,
            mods: gdk::ModifierType::empty(),
            window_snap: opts.initial_window_mode,
            hovered: None,
            pressed_window: None,
            selected_window: None,
            window_untouched: false,
            space_down: false,
            loupe_on: snapshot.is_some() && prefs.capture.show_magnifier_by_default,
            loupe_zoom: 8.0,
            adjusting: false,
            press_origin: pointer,
            moved: false,
            annotate: None,
            finished: false,
            cursor: "crosshair",
            toolbar_rect: None,
        };
        let session = Rc::new_cyclic(|weak| Self {
            coord: Rc::downgrade(coord),
            pool: coord.pool.clone(),
            opts,
            prefs,
            snapshot,
            bounds,
            monitors,
            windows,
            state: RefCell::new(state),
            toolbar: RefCell::new(None),
            weak_self: weak.clone(),
            busy_toolbar: Cell::new(false),
        });
        {
            let hovered = session.window_at(pointer);
            session.state.borrow_mut().hovered = hovered;
        }
        session
    }

    // ------------------------------------------------------------------------------------------
    // Geometry helpers
    // ------------------------------------------------------------------------------------------

    fn bounds(&self) -> Rect {
        self.bounds
    }

    fn window_at(&self, p: Point) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for (i, w) in self.windows.iter().enumerate() {
            let r = Rect::new(w.frame.x, w.frame.y, w.frame.width, w.frame.height);
            if r.contains_point(p) {
                let area = r.width * r.height;
                if best.map(|(_, a)| area < a).unwrap_or(true) {
                    best = Some((i, area));
                }
            }
        }
        best.map(|(i, _)| i)
    }

    fn window_rect(&self, i: usize) -> Rect {
        let w = &self.windows[i];
        Rect::new(w.frame.x, w.frame.y, w.frame.width, w.frame.height).clamped_inside(self.bounds())
    }

    fn monitor_rect_at(&self, p: Point) -> Rect {
        let idx = monitor_index_at(&self.monitors, p.x, p.y);
        self.monitors[idx].frame
    }

    fn toolbar_enabled(&self) -> bool {
        match self.opts.purpose {
            AreaPurpose::Screenshot => {
                self.prefs.capture.toolbar.show_for_area
                    || self.opts.via_toolbar
                    || self.opts.inline_annotate
            }
            AreaPurpose::Scrolling | AreaPurpose::Recording { .. } => true,
            AreaPurpose::Ocr { .. } | AreaPurpose::Cutout => false,
        }
    }

    fn default_action(&self) -> ToolbarAction {
        match &self.opts.purpose {
            AreaPurpose::Scrolling => ToolbarAction::Scroll,
            AreaPurpose::Recording { gif } => {
                if *gif {
                    ToolbarAction::Gif
                } else {
                    ToolbarAction::Record
                }
            }
            _ => ToolbarAction::Screenshot,
        }
    }

    // ------------------------------------------------------------------------------------------
    // Lifecycle
    // ------------------------------------------------------------------------------------------

    fn cancel(&self) {
        {
            let mut st = self.state.borrow_mut();
            if st.finished {
                return;
            }
            st.finished = true;
        }
        if let Some(coord) = self.coord.upgrade() {
            coord.on_area_cancelled();
        }
    }

    fn finish(&self, action: ToolbarAction) {
        let (rect, window, untouched, annotated) = {
            let mut st = self.state.borrow_mut();
            if st.finished {
                return;
            }
            let Some(rect) = st.selection else { return };
            let annotated = st.annotate.as_ref().and_then(|a| {
                if a.state.annotations.is_empty() {
                    None
                } else {
                    a.state.export_final_image(EditorMode::Annotate).ok()
                }
            });
            st.finished = true;
            let window = st.selected_window.map(|i| self.windows[i].clone());
            (rect, window, st.window_untouched, annotated)
        };
        let result = AreaResult {
            purpose: self.opts.purpose.clone(),
            action,
            rect,
            window,
            window_untouched: untouched,
            snapshot: self.snapshot.clone(),
            annotated,
            delayed: self.opts.delayed,
        };
        if let Some(coord) = self.coord.upgrade() {
            coord.on_area_finished(result);
        }
    }

    fn redraw(&self) {
        self.pool.queue_draw();
    }

    fn on_selection_made(&self) {
        let purpose = self.opts.purpose.clone();
        match purpose {
            AreaPurpose::Ocr { .. } | AreaPurpose::Cutout => {
                self.finish(ToolbarAction::Screenshot);
            }
            _ => {
                if self.toolbar_enabled() {
                    self.state.borrow_mut().adjusting = true;
                    if self.opts.inline_annotate && self.state.borrow().annotate.is_none() {
                        self.enter_annotate();
                    }
                    self.rebuild_toolbar();
                } else {
                    self.finish(self.default_action());
                }
            }
        }
        self.redraw();
    }

    fn enter_annotate(&self) {
        let Some(rect) = self.state.borrow().selection else {
            return;
        };
        let Some(snap) = self.snapshot.as_ref() else {
            return;
        };
        let Some(img) = snap.crop(rect) else { return };
        let surface = rgba_to_surface(&img).ok();
        let mut state = AnnotateState::new(img);
        state.creation_context.properties.stroke_color = Color::from_hex_u32(ANNOTATE_COLORS[0]);
        self.state.borrow_mut().annotate = Some(InlineAnnotate {
            state,
            surface,
            tool: AnnotationToolType::Rectangle,
        });
    }

    // ------------------------------------------------------------------------------------------
    // Toolbar
    // ------------------------------------------------------------------------------------------

    fn remove_toolbar(&self) {
        if let Some(ui) = self.toolbar.borrow_mut().take()
            && let Some(surface) = self.pool.surface(ui.surface_index)
            && ui.widget.parent().is_some()
        {
            surface.fixed.remove(&ui.widget);
        }
        self.state.borrow_mut().toolbar_rect = None;
    }

    fn hide_toolbar(&self) {
        if let Some(ui) = self.toolbar.borrow().as_ref() {
            ui.widget.set_visible(false);
        }
        self.state.borrow_mut().toolbar_rect = None;
    }

    fn rebuild_toolbar(&self) {
        self.remove_toolbar();
        let Some(sel) = self.state.borrow().selection else {
            return;
        };
        let has_annotate = self.state.borrow().annotate.is_some();
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        bar.add_css_class("snapshotty-glass-panel");
        bar.set_margin_start(2);
        bar.set_margin_end(2);

        if has_annotate {
            self.populate_annotate_bar(&bar);
        } else {
            self.populate_capture_bar(&bar);
        }

        let idx = self.pool.surface_index_at(sel.center().x, sel.center().y);
        let Some(surface) = self.pool.surface(idx) else {
            return;
        };
        surface.fixed.put(&bar, -2000.0, -2000.0);
        *self.toolbar.borrow_mut() = Some(ToolbarUi {
            widget: bar,
            surface_index: idx,
        });
        self.position_toolbar();
        // The natural size is only known after the first layout pass: reposition afterwards.
        let weak = self.weak_self.clone();
        after_ms(30, move || {
            if let Some(s) = weak.upgrade() {
                s.position_toolbar();
            }
        });
    }

    fn position_toolbar(&self) {
        let Some(sel) = self.state.borrow().selection else {
            return;
        };
        let toolbar = self.toolbar.borrow();
        let Some(ui) = toolbar.as_ref() else { return };
        let idx = self.pool.surface_index_at(sel.center().x, sel.center().y);
        let Some(surface) = self.pool.surface(idx) else {
            return;
        };
        let frame = surface.frame();
        let (_, nat_w, _, _) = ui.widget.measure(gtk4::Orientation::Horizontal, -1);
        let (_, nat_h, _, _) = ui.widget.measure(gtk4::Orientation::Vertical, -1);
        let w = f64::from(nat_w.max(120));
        let h = f64::from(nat_h.max(36));
        let mut x = sel.center().x - w * 0.5;
        x = x.clamp(frame.x + 8.0, (frame.max_x() - w - 8.0).max(frame.x + 8.0));
        let below = sel.max_y() + 12.0;
        let y = if below + h <= frame.max_y() - 8.0 {
            below
        } else if sel.y - h - 12.0 >= frame.y + 8.0 {
            sel.y - h - 12.0
        } else {
            (sel.max_y() - h - 14.0).max(frame.y + 8.0)
        };
        if idx != ui.surface_index {
            if let Some(old) = self.pool.surface(ui.surface_index)
                && ui.widget.parent().is_some()
            {
                old.fixed.remove(&ui.widget);
            }
            surface.fixed.put(&ui.widget, x - frame.x, y - frame.y);
        } else {
            surface.fixed.move_(&ui.widget, x - frame.x, y - frame.y);
        }
        ui.widget.set_visible(true);
        drop(toolbar);
        if let Some(ui) = self.toolbar.borrow_mut().as_mut() {
            ui.surface_index = idx;
        }
        self.state.borrow_mut().toolbar_rect = Some(Rect::new(x, y, w, h));
    }

    fn populate_capture_bar(&self, bar: &gtk4::Box) {
        let weak = self.weak_self.clone();
        match &self.opts.purpose {
            AreaPurpose::Scrolling | AreaPurpose::Recording { .. } => {
                let (label, action) = match &self.opts.purpose {
                    AreaPurpose::Scrolling => ("Start Scrolling Capture", ToolbarAction::Scroll),
                    AreaPurpose::Recording { gif: true } => ("Record GIF", ToolbarAction::Gif),
                    _ => ("Continue", ToolbarAction::Record),
                };
                let primary = pill_button(label, true);
                let w = weak.clone();
                primary.connect_clicked(move |_| {
                    if let Some(s) = w.upgrade() {
                        s.finish(action.clone());
                    }
                });
                bar.append(&primary);
            }
            _ => {
                let cfg = &self.prefs.capture.toolbar;
                let mut entries: Vec<(ToolbarAction, &str, String, Option<String>)> = Vec::new();
                for e in &cfg.buttons {
                    if !e.is_visible {
                        continue;
                    }
                    if let CaptureToolbarItem::Builtin(b) = &e.item {
                        let (icon, tip) = builtin_icon(*b);
                        entries.push((
                            toolbar_item_action(&e.item),
                            icon,
                            tip.to_string(),
                            e.accelerator.clone(),
                        ));
                    }
                }
                let automations = self
                    .coord
                    .upgrade()
                    .and_then(|c| {
                        c.ctx
                            .automations
                            .read()
                            .ok()
                            .map(|a| a.automations().to_vec())
                    })
                    .unwrap_or_default();
                for e in &cfg.automation_buttons {
                    if !e.is_visible {
                        continue;
                    }
                    if let CaptureToolbarItem::Automation(id) = &e.item
                        && let Some(a) = automations.iter().find(|a| a.id == *id)
                    {
                        entries.push((
                            ToolbarAction::Automation(*id),
                            "system-run-symbolic",
                            a.name.clone(),
                            e.accelerator.clone(),
                        ));
                    }
                }
                for (action, icon, tip, accel) in entries {
                    let tooltip = match &accel {
                        Some(a) => format!("{tip} ({a})"),
                        None => tip,
                    };
                    let btn = icon_button(icon, &tooltip);
                    let w = weak.clone();
                    btn.connect_clicked(move |_| {
                        if let Some(s) = w.upgrade() {
                            s.finish(action.clone());
                        }
                    });
                    bar.append(&btn);
                }
            }
        }
        let sep = gtk4::Separator::new(gtk4::Orientation::Vertical);
        bar.append(&sep);
        let cancel = icon_button("window-close-symbolic", "Cancel (Esc)");
        let w = weak;
        cancel.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.cancel();
            }
        });
        bar.append(&cancel);
    }

    fn populate_annotate_bar(&self, bar: &gtk4::Box) {
        let weak = self.weak_self.clone();
        let mut first: Option<gtk4::ToggleButton> = None;
        for (tool, glyph, tip) in ANNOTATE_TOOLS {
            let btn = gtk4::ToggleButton::with_label(glyph);
            btn.add_css_class("snapshotty-squircle");
            btn.set_tooltip_text(Some(tip));
            btn.set_focusable(false);
            if let Some(f) = &first {
                btn.set_group(Some(f));
            } else {
                first = Some(btn.clone());
            }
            if tool == AnnotationToolType::Rectangle {
                btn.set_active(true);
            }
            let w = weak.clone();
            btn.connect_toggled(move |b| {
                if b.is_active()
                    && let Some(s) = w.upgrade()
                    && let Some(a) = s.state.borrow_mut().annotate.as_mut()
                {
                    a.tool = tool;
                    a.state.selected_tool = tool;
                }
            });
            bar.append(&btn);
        }
        bar.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        for hex in ANNOTATE_COLORS {
            let swatch = gtk4::DrawingArea::new();
            swatch.set_content_width(16);
            swatch.set_content_height(16);
            swatch.set_valign(gtk4::Align::Center);
            swatch.set_draw_func(move |_a, cr, w, h| {
                let c = Color::from_hex_u32(hex);
                cr.arc(
                    f64::from(w) / 2.0,
                    f64::from(h) / 2.0,
                    7.0,
                    0.0,
                    std::f64::consts::TAU,
                );
                set_color(cr, c);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.55);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
            });
            let click = gtk4::GestureClick::new();
            let w = weak.clone();
            click.connect_pressed(move |g, _, _, _| {
                g.set_state(gtk4::EventSequenceState::Claimed);
                if let Some(s) = w.upgrade()
                    && let Some(a) = s.state.borrow_mut().annotate.as_mut()
                {
                    a.state.creation_context.properties.stroke_color = Color::from_hex_u32(hex);
                }
            });
            swatch.add_controller(click);
            bar.append(&swatch);
        }
        bar.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        let undo = icon_button("edit-undo-symbolic", "Undo (Ctrl+Z)");
        let w = weak.clone();
        undo.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.annotate_undo(false);
            }
        });
        bar.append(&undo);
        let redo = icon_button("edit-redo-symbolic", "Redo (Ctrl+Shift+Z)");
        let w = weak.clone();
        redo.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.annotate_undo(true);
            }
        });
        bar.append(&redo);
        bar.append(&gtk4::Separator::new(gtk4::Orientation::Vertical));
        for (icon, tip, action) in [
            ("edit-copy-symbolic", "Copy", ToolbarAction::Copy),
            ("document-save-symbolic", "Save", ToolbarAction::Save),
        ] {
            let btn = icon_button(icon, tip);
            let w = weak.clone();
            btn.connect_clicked(move |_| {
                if let Some(s) = w.upgrade() {
                    s.finish(action.clone());
                }
            });
            bar.append(&btn);
        }
        let done = pill_button("Done", true);
        let w = weak.clone();
        done.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.finish(ToolbarAction::Screenshot);
            }
        });
        bar.append(&done);
        let cancel = icon_button("window-close-symbolic", "Cancel (Esc)");
        let w = weak;
        cancel.connect_clicked(move |_| {
            if let Some(s) = w.upgrade() {
                s.cancel();
            }
        });
        bar.append(&cancel);
    }

    fn annotate_undo(&self, redo: bool) {
        {
            let mut st = self.state.borrow_mut();
            if let Some(a) = st.annotate.as_mut() {
                if redo {
                    a.state.redo();
                } else {
                    a.state.undo();
                }
            }
        }
        self.redraw();
    }

    // ------------------------------------------------------------------------------------------
    // Annotation coordinates
    // ------------------------------------------------------------------------------------------

    fn to_image_space(&self, sel: Rect, img_w: f64, img_h: f64, p: Point) -> Point {
        Point::new(
            (p.x - sel.x) * img_w / sel.width.max(1.0),
            (p.y - sel.y) * img_h / sel.height.max(1.0),
        )
    }

    fn commit_annotation(&self, start: Point, end: Point, path: Vec<Point>) {
        let mut st = self.state.borrow_mut();
        let Some(sel) = st.selection else { return };
        let Some(a) = st.annotate.as_mut() else {
            return;
        };
        let (iw, ih) = (
            f64::from(a.state.source_image.width()),
            f64::from(a.state.source_image.height()),
        );
        let s = self.to_image_space(sel, iw, ih, start);
        let e = self.to_image_space(sel, iw, ih, end);
        let pts: Vec<Point> = path
            .iter()
            .map(|p| self.to_image_space(sel, iw, ih, *p))
            .collect();
        let tool = a.tool;
        a.state.create_annotation_with_tool(tool, s, e, &pts);
    }

    // ------------------------------------------------------------------------------------------
    // Event handling
    // ------------------------------------------------------------------------------------------

    fn set_cursor(&self, name: &'static str) {
        let changed = {
            let mut st = self.state.borrow_mut();
            if st.cursor == name {
                false
            } else {
                st.cursor = name;
                true
            }
        };
        if changed {
            self.pool.set_cursor(name);
        }
    }

    fn on_motion(&self, p: Point, mods: gdk::ModifierType) {
        let bounds = self.bounds();
        let p = clamp_point(p, bounds);
        let mut cursor: &'static str = "crosshair";
        let mut hide_toolbar = false;
        {
            let mut st = self.state.borrow_mut();
            let delta = Point::new(p.x - st.pointer.x, p.y - st.pointer.y);
            st.last_pointer = st.pointer;
            st.pointer = p;
            st.mods = mods;
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            match st.drag.clone() {
                Drag::Creating { anchor } => {
                    if p.distance_to(st.press_origin) > SLOP {
                        st.moved = true;
                    }
                    if st.moved {
                        if st.space_down {
                            // Space: slide the whole rectangle while keeping its size.
                            let new_anchor = Point::new(anchor.x + delta.x, anchor.y + delta.y);
                            st.drag = Drag::Creating { anchor: new_anchor };
                            if let Some(sel) = st.selection {
                                st.selection = Some(
                                    Rect::new(
                                        sel.x + delta.x,
                                        sel.y + delta.y,
                                        sel.width,
                                        sel.height,
                                    )
                                    .clamped_inside(bounds),
                                );
                            }
                        } else {
                            let target = if shift {
                                clamp_point(lock_square(anchor, p), bounds)
                            } else {
                                p
                            };
                            st.selection = Some(Rect::from_points(anchor, target));
                            st.pressed_window = None;
                            st.window_untouched = false;
                            st.selected_window = None;
                        }
                    }
                    hide_toolbar = true;
                    cursor = "crosshair";
                }
                Drag::Moving { grab } => {
                    if let Some(sel) = st.selection {
                        let moved = Rect::new(p.x - grab.x, p.y - grab.y, sel.width, sel.height)
                            .clamped_inside(bounds);
                        st.selection = Some(moved);
                        st.window_untouched = false;
                    }
                    hide_toolbar = true;
                    cursor = "move";
                }
                Drag::Resizing { handle, orig } => {
                    st.selection = Some(resize_rect(orig, handle, p, shift).clamped_inside(bounds));
                    st.window_untouched = false;
                    hide_toolbar = true;
                    cursor = handle_cursor(handle);
                }
                Drag::Annotating { start, mut path } => {
                    path.push(p);
                    st.drag = Drag::Annotating { start, path };
                    cursor = "crosshair";
                }
                Drag::None => {
                    if st.adjusting {
                        if let Some(sel) = st.selection {
                            let annotating = st.annotate.is_some();
                            if annotating {
                                cursor = if sel.contains_point(p) {
                                    "crosshair"
                                } else {
                                    "default"
                                };
                            } else if let Some(h) = hit_handle(sel, p) {
                                cursor = handle_cursor(h);
                            } else if sel.contains_point(p) {
                                cursor = "move";
                            }
                        }
                    } else if st.window_snap && st.selection.is_none() {
                        drop(st);
                        let hovered = self.window_at(p);
                        st = self.state.borrow_mut();
                        st.hovered = hovered;
                        cursor = "pointer";
                    }
                }
            }
        }
        if hide_toolbar {
            self.hide_toolbar();
        }
        self.set_cursor(cursor);
        self.redraw();
    }

    fn on_press(&self, button: u32, p: Point, n_press: i32, mods: gdk::ModifierType) -> bool {
        let p = clamp_point(p, self.bounds());
        if let Some(r) = self.state.borrow().toolbar_rect
            && r.contains_point(p)
        {
            return false;
        }
        if button == 3 {
            let has_selection = self.state.borrow().selection.is_some();
            if has_selection {
                self.remove_toolbar();
                let mut st = self.state.borrow_mut();
                st.selection = None;
                st.adjusting = false;
                st.annotate = None;
                st.selected_window = None;
                st.drag = Drag::None;
                drop(st);
                self.redraw();
            } else {
                self.cancel();
            }
            return true;
        }
        if button != 1 {
            return false;
        }
        enum Next {
            None,
            DoubleClick,
        }
        let mut next = Next::None;
        {
            let mut st = self.state.borrow_mut();
            st.pointer = p;
            st.mods = mods;
            st.press_origin = p;
            st.moved = false;
            let sel = st.selection;
            let annotating = st.annotate.is_some();
            if st.adjusting && sel.is_some() {
                let sel = sel.unwrap_or_default();
                if annotating && sel.contains_point(p) {
                    st.drag = Drag::Annotating {
                        start: p,
                        path: vec![p],
                    };
                } else if !annotating {
                    if let Some(h) = hit_handle(sel, p) {
                        st.drag = Drag::Resizing {
                            handle: h,
                            orig: sel,
                        };
                    } else if sel.contains_point(p) {
                        if n_press >= 2 {
                            next = Next::DoubleClick;
                        } else {
                            st.drag = Drag::Moving {
                                grab: Point::new(p.x - sel.x, p.y - sel.y),
                            };
                        }
                    } else {
                        st.selection = None;
                        st.adjusting = false;
                        st.selected_window = None;
                        st.drag = Drag::Creating { anchor: p };
                    }
                }
            } else {
                st.pressed_window = if st.window_snap { st.hovered } else { None };
                st.selection = None;
                st.drag = Drag::Creating { anchor: p };
            }
        }
        if matches!(next, Next::DoubleClick) {
            let action = self
                .prefs
                .capture
                .toolbar
                .double_click
                .as_ref()
                .map(toolbar_item_action)
                .unwrap_or_else(|| self.default_action());
            self.finish(action);
            return true;
        }
        let need_rebuild = {
            let st = self.state.borrow();
            st.selection.is_none() && !st.adjusting
        };
        if need_rebuild {
            self.remove_toolbar();
        }
        self.redraw();
        true
    }

    fn on_release(&self, button: u32, p: Point) -> bool {
        if button != 1 {
            return false;
        }
        let p = clamp_point(p, self.bounds());
        let drag = {
            let mut st = self.state.borrow_mut();
            std::mem::replace(&mut st.drag, Drag::None)
        };
        match drag {
            Drag::None => false,
            Drag::Creating { anchor } => {
                let (moved, pressed_window, space) = {
                    let st = self.state.borrow();
                    (st.moved, st.pressed_window, st.space_down)
                };
                let _ = (anchor, space);
                if moved {
                    let sel = self.state.borrow().selection;
                    match sel {
                        Some(r) if r.width >= 3.0 && r.height >= 3.0 => {
                            {
                                let mut st = self.state.borrow_mut();
                                st.selected_window = None;
                                st.window_untouched = false;
                            }
                            self.on_selection_made();
                        }
                        _ => {
                            self.state.borrow_mut().selection = None;
                            self.redraw();
                        }
                    }
                } else if let Some(i) = pressed_window {
                    let r = self.window_rect(i);
                    {
                        let mut st = self.state.borrow_mut();
                        st.selection = Some(r);
                        st.selected_window = Some(i);
                        st.window_untouched = true;
                    }
                    self.on_selection_made();
                } else {
                    self.state.borrow_mut().selection = None;
                    self.redraw();
                }
                true
            }
            Drag::Moving { .. } | Drag::Resizing { .. } => {
                {
                    let mut st = self.state.borrow_mut();
                    st.selected_window = if st.window_untouched {
                        st.selected_window
                    } else {
                        None
                    };
                    if let Some(s) = st.selection.as_mut() {
                        *s = s.standardized();
                    }
                }
                self.position_toolbar();
                self.redraw();
                true
            }
            Drag::Annotating { start, path } => {
                let dist = start.distance_to(p);
                let tool_is_counter = self
                    .state
                    .borrow()
                    .annotate
                    .as_ref()
                    .map(|a| a.tool == AnnotationToolType::Counter)
                    .unwrap_or(false);
                if dist > 2.0 || tool_is_counter {
                    let end = if dist <= 2.0 {
                        Point::new(p.x + 40.0, p.y + 0.0)
                    } else {
                        p
                    };
                    self.commit_annotation(start, end, path);
                }
                self.redraw();
                true
            }
        }
    }

    fn capture_pixel_hex(&self) -> Option<String> {
        let p = self.state.borrow().pointer;
        let px = self.snapshot.as_ref()?.pixel_at(p.x, p.y)?;
        Some(Color::from_u8(px[0], px[1], px[2], 255).to_hex())
    }

    fn nudge_selection(&self, dx: f64, dy: f64) {
        let bounds = self.bounds();
        {
            let mut st = self.state.borrow_mut();
            if !st.adjusting || st.annotate.is_some() {
                return;
            }
            if let Some(sel) = st.selection {
                st.selection = Some(
                    Rect::new(sel.x + dx, sel.y + dy, sel.width, sel.height).clamped_inside(bounds),
                );
                st.window_untouched = false;
            }
        }
        self.position_toolbar();
        self.redraw();
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType, pressed: bool) -> bool {
        if !pressed {
            if key == gdk::Key::space {
                self.state.borrow_mut().space_down = false;
                return true;
            }
            return false;
        }
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        if key == gdk::Key::Escape {
            self.cancel();
            return true;
        }
        let annotating = self.state.borrow().annotate.is_some();
        if annotating && ctrl && (key == gdk::Key::z || key == gdk::Key::Z) {
            self.annotate_undo(shift);
            return true;
        }
        if annotating && (key == gdk::Key::Delete || key == gdk::Key::BackSpace) {
            self.annotate_undo(false);
            return true;
        }
        if key == gdk::Key::space {
            self.state.borrow_mut().space_down = true;
            return true;
        }
        if key == gdk::Key::Return || key == gdk::Key::KP_Enter {
            self.on_enter();
            return true;
        }
        if !ctrl {
            let step = if shift { 10.0 } else { 1.0 };
            if key == gdk::Key::Left {
                self.nudge_selection(-step, 0.0);
                return true;
            }
            if key == gdk::Key::Right {
                self.nudge_selection(step, 0.0);
                return true;
            }
            if key == gdk::Key::Up {
                self.nudge_selection(0.0, -step);
                return true;
            }
            if key == gdk::Key::Down {
                self.nudge_selection(0.0, step);
                return true;
            }
        }
        // Toolbar accelerators (only once a selection exists and the toolbar is shown).
        let (adjusting, has_sel) = {
            let st = self.state.borrow();
            (st.adjusting, st.selection.is_some())
        };
        if adjusting
            && has_sel
            && !ctrl
            && !annotating
            && let Some(action) = self.accelerator_action(key)
        {
            self.finish(action);
            return true;
        }
        // Window snap toggle (configurable, default `A`).
        let snap_cfg = self
            .prefs
            .shortcuts
            .overlay_shortcut(OverlayShortcutKind::ApplicationCapture)
            .cloned()
            .unwrap_or_else(|| OverlayShortcutKind::ApplicationCapture.default_shortcut());
        if !adjusting && shortcut_matches(&snap_cfg, key, state) {
            {
                let mut st = self.state.borrow_mut();
                st.window_snap = !st.window_snap;
                st.hovered = None;
            }
            let p = self.state.borrow().pointer;
            self.on_motion(p, state);
            return true;
        }
        if key == gdk::Key::m || key == gdk::Key::M {
            if self.snapshot.is_some() {
                let mut st = self.state.borrow_mut();
                st.loupe_on = !st.loupe_on;
            }
            self.redraw();
            return true;
        }
        if (key == gdk::Key::c || key == gdk::Key::C) && !ctrl && self.state.borrow().loupe_on {
            if let Some(hex) = self.capture_pixel_hex() {
                let _ = SystemClipboard::copy_text(&hex);
                if let Some(coord) = self.coord.upgrade() {
                    coord.show_toast("Color copied", Some(&hex), false);
                }
            }
            return true;
        }
        false
    }

    fn accelerator_action(&self, key: gdk::Key) -> Option<ToolbarAction> {
        let ch = key.to_unicode()?.to_ascii_uppercase().to_string();
        if matches!(
            self.opts.purpose,
            AreaPurpose::Scrolling | AreaPurpose::Recording { .. }
        ) {
            return None;
        }
        let cfg = &self.prefs.capture.toolbar;
        for e in cfg.buttons.iter().chain(cfg.automation_buttons.iter()) {
            if e.is_visible && e.accelerator.as_deref() == Some(ch.as_str()) {
                return Some(toolbar_item_action(&e.item));
            }
        }
        None
    }

    fn on_enter(&self) {
        let has_sel = self.state.borrow().selection.is_some();
        if has_sel {
            let action = self.default_action();
            self.finish(action);
            return;
        }
        // No selection: repeat the last area, otherwise capture the full display under the pointer.
        let bounds = self.bounds();
        let last_area = match self.opts.purpose {
            AreaPurpose::Screenshot => self.prefs.capture.screenshot_last_area_rect,
            AreaPurpose::Recording { .. } => self.prefs.recording.recording_last_area_rect,
            _ => None,
        };
        let rect = match last_area {
            Some(r) if bounds.intersection(r).is_some() => r.clamped_inside(bounds),
            _ => {
                let p = self.state.borrow().pointer;
                self.monitor_rect_at(p)
            }
        };
        {
            let mut st = self.state.borrow_mut();
            st.selection = Some(rect);
            st.selected_window = None;
            st.window_untouched = false;
        }
        let action = self.default_action();
        self.finish(action);
    }

    fn on_scroll(&self, dy: f64) -> bool {
        if !self.state.borrow().loupe_on {
            return false;
        }
        let dir = if self.prefs.capture.reverse_magnifier_zoom_direction {
            1.0
        } else {
            -1.0
        };
        {
            let mut st = self.state.borrow_mut();
            let step = if dy * dir > 0.0 { 1.0 } else { -1.0 };
            st.loupe_zoom = (st.loupe_zoom + step).clamp(1.0, 20.0);
        }
        self.redraw();
        true
    }

    // ------------------------------------------------------------------------------------------
    // Drawing
    // ------------------------------------------------------------------------------------------

    fn draw_selection_chrome(&self, cr: &cairo::Context, sel: Rect, st: &AreaState) {
        // Border
        cr.set_line_width(1.5);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.rectangle(sel.x, sel.y, sel.width, sel.height);
        let _ = cr.stroke();
        cr.set_line_width(1.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.45);
        cr.rectangle(sel.x - 1.0, sel.y - 1.0, sel.width + 2.0, sel.height + 2.0);
        let _ = cr.stroke();

        // Handles
        let show_handles = (st.adjusting
            || matches!(st.drag, Drag::Creating { .. } | Drag::Resizing { .. }))
            && st.annotate.is_none();
        if show_handles {
            for (_, hx, hy) in handle_points(sel) {
                rounded_rect_path(
                    cr,
                    hx - HANDLE / 2.0,
                    hy - HANDLE / 2.0,
                    HANDLE,
                    HANDLE,
                    2.5,
                );
                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(0.1, 0.12, 0.2, 0.8);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
            }
        }

        // W × H pill ("Show dimensions & helper HUD" in Settings).
        if !self.prefs.capture.show_selection_area_overlay {
            return;
        }
        let label = dimension_label(sel);
        set_font(cr, 12.0, true, true);
        let (tw, _) = text_size(cr, &label);
        let pill_w = tw + 18.0;
        let bounds = self.bounds();
        let mut px = sel.x;
        let mut py = sel.y - 30.0;
        if py < bounds.y + 4.0 {
            py = sel.y + 8.0;
            px = sel.x + 8.0;
        }
        px = px.clamp(
            bounds.x + 4.0,
            (bounds.max_x() - pill_w - 4.0).max(bounds.x + 4.0),
        );
        draw_label_pill(cr, &label, px, py, 12.0, true);
    }

    fn draw_annotations(&self, cr: &cairo::Context, sel: Rect, st: &AreaState) {
        let Some(a) = st.annotate.as_ref() else {
            return;
        };
        let iw = f64::from(a.state.source_image.width()).max(1.0);
        let ih = f64::from(a.state.source_image.height()).max(1.0);
        let _ = cr.save();
        rounded_rect_path(cr, sel.x, sel.y, sel.width, sel.height, 0.0);
        cr.clip();
        cr.translate(sel.x, sel.y);
        cr.scale(sel.width / iw, sel.height / ih);
        if let Some(surface) = &a.surface {
            let _ = cr.set_source_surface(surface, 0.0, 0.0);
            let _ = cr.paint();
        }
        let renderer = AnnotationRenderer::new(
            Some(&a.state.source_image),
            a.state.source_logical_size,
            &a.state.embedded_images,
        );
        for item in &a.state.annotations {
            let _ = renderer.draw(cr, item);
        }
        if let Drag::Annotating { start, path } = &st.drag {
            let s = self.to_image_space(sel, iw, ih, *start);
            let e = self.to_image_space(sel, iw, ih, st.pointer);
            let pts: Vec<Point> = path
                .iter()
                .map(|p| self.to_image_space(sel, iw, ih, *p))
                .collect();
            let mut ctx: AnnotationCreationContext = a.state.creation_context.clone();
            ctx.active_annotation_bounds = a.state.effective_content_bounds();
            ctx.counter_value = a.state.next_counter_value;
            if let Some(item) = AnnotationFactory::create(a.tool, s, e, &pts, &ctx) {
                let _ = renderer.draw(cr, &item);
            }
        }
        let _ = cr.restore();
    }

    fn draw_loupe(&self, cr: &cairo::Context, frame: Rect, st: &AreaState) {
        let Some(snap) = self.snapshot.as_ref() else {
            return;
        };
        let p = st.pointer;
        if !frame.contains_point(p) {
            return;
        }
        let Some(surface) = snap.surface() else {
            return;
        };
        let d = match self.prefs.capture.magnifier_size {
            MagnifierSizeOption::Small => 96.0,
            MagnifierSizeOption::Medium => 132.0,
            MagnifierSizeOption::Large => 180.0,
        };
        let zoom = st.loupe_zoom;
        let panel_h = if self.prefs.capture.show_magnifier_color_panel {
            46.0
        } else {
            0.0
        };
        let offset = 26.0;
        let mut cx = p.x + offset + d / 2.0;
        let mut cy = p.y + offset + d / 2.0;
        if cx + d / 2.0 > frame.max_x() - 6.0 {
            cx = p.x - offset - d / 2.0;
        }
        if cy + d / 2.0 + panel_h > frame.max_y() - 6.0 {
            cy = p.y - offset - d / 2.0 - panel_h;
        }

        let (pxi, pyi) = snap.to_pixel(p.x, p.y);
        let (pxf, pyf) = (f64::from(pxi) + 0.5, f64::from(pyi) + 0.5);

        // Shadow + body
        let _ = cr.save();
        cr.arc(cx, cy, d / 2.0 + 3.0, 0.0, std::f64::consts::TAU);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
        let _ = cr.fill();
        let _ = cr.restore();

        let _ = cr.save();
        cr.arc(cx, cy, d / 2.0, 0.0, std::f64::consts::TAU);
        cr.clip();
        cr.set_source_rgba(0.05, 0.05, 0.07, 1.0);
        let _ = cr.paint();
        let _ = cr.save();
        cr.translate(cx, cy);
        cr.scale(zoom, zoom);
        cr.translate(-pxf, -pyf);
        let _ = cr.set_source_surface(&surface, 0.0, 0.0);
        cr.source().set_filter(cairo::Filter::Nearest);
        let _ = cr.paint();
        let _ = cr.restore();

        if zoom >= 6.0 {
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.22);
            cr.set_line_width(1.0);
            let n = (d / zoom / 2.0).ceil() as i32 + 1;
            for k in -n..=n {
                let off = (f64::from(pxi + k) - pxf) * zoom;
                cr.move_to(cx + off, cy - d / 2.0);
                cr.line_to(cx + off, cy + d / 2.0);
                let offy = (f64::from(pyi + k) - pyf) * zoom;
                cr.move_to(cx - d / 2.0, cy + offy);
                cr.line_to(cx + d / 2.0, cy + offy);
            }
            let _ = cr.stroke();
        }
        // Center pixel box
        let bx = cx + (f64::from(pxi) - pxf) * zoom;
        let by = cy + (f64::from(pyi) - pyf) * zoom;
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.set_line_width(2.0);
        cr.rectangle(bx, by, zoom.max(3.0), zoom.max(3.0));
        let _ = cr.stroke();
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.85);
        cr.set_line_width(1.0);
        cr.rectangle(bx - 1.0, by - 1.0, zoom.max(3.0) + 2.0, zoom.max(3.0) + 2.0);
        let _ = cr.stroke();
        let _ = cr.restore();

        // Ring
        cr.arc(cx, cy, d / 2.0, 0.0, std::f64::consts::TAU);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
        cr.set_line_width(2.5);
        let _ = cr.stroke();

        // Color / coordinate panel
        if self.prefs.capture.show_magnifier_color_panel {
            let px = snap.pixel_at(p.x, p.y).unwrap_or([0, 0, 0, 255]);
            let color = Color::from_u8(px[0], px[1], px[2], 255);
            let panel_w = d.max(132.0);
            let x = cx - panel_w / 2.0;
            let y = cy + d / 2.0 + 8.0;
            rounded_rect_path(cr, x, y, panel_w, panel_h - 4.0, 10.0);
            cr.set_source_rgba(0.07, 0.08, 0.11, 0.9);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.2);
            cr.set_line_width(1.0);
            let _ = cr.stroke();
            rounded_rect_path(cr, x + 8.0, y + 8.0, 22.0, 22.0, 6.0);
            set_color(cr, color);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.5);
            let _ = cr.stroke();
            set_font(cr, 12.0, true, true);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.96);
            cr.move_to(x + 38.0, y + 17.0);
            let _ = cr.show_text(&color.format_as(ColorPickerFormat::Hex));
            set_font(cr, 10.0, false, true);
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.65);
            cr.move_to(x + 38.0, y + 30.0);
            let _ = cr.show_text(&format!(
                "{}, {}  ·  C copy  ·  {}×",
                p.x.round() as i64,
                p.y.round() as i64,
                zoom as i64
            ));
        }
    }
}

impl OverlayHandler for AreaCaptureSession {
    fn draw(&self, cr: &cairo::Context, frame: Rect, _surface_index: usize) {
        let st = self.state.borrow();
        // For screenshot modes (fullscreen window), paint the captured desktop snapshot beneath
        // the scrim so Wayland fullscreen never goes black. For live recording selectors
        // (`snapshot == None`, maximized transparent window), the live desktop shines right through!
        if let Some(snap) = &self.snapshot {
            snap.paint_for_frame(cr, frame);
        }
        let _ = cr.save();
        cr.translate(-frame.x, -frame.y);
        cr.rectangle(frame.x, frame.y, frame.width, frame.height);
        cr.clip();

        // Scrim with a hole for the selection (bright un-dimmed desktop shows inside the rect).
        let sel = st.selection.map(|r| r.standardized());
        let scrim_alpha = if self.snapshot.is_some() {
            if sel.is_some() { 0.44 } else { 0.24 }
        } else if sel.is_some() {
            0.36
        } else {
            0.18
        };
        cr.set_source_rgba(0.0, 0.0, 0.0, scrim_alpha);
        cr.rectangle(frame.x, frame.y, frame.width, frame.height);
        if let Some(r) = sel {
            cr.rectangle(r.x, r.y, r.width, r.height);
            cr.set_fill_rule(cairo::FillRule::EvenOdd);
        }
        let _ = cr.fill();
        cr.set_fill_rule(cairo::FillRule::Winding);

        // Subtle alignment crosshair guides before dragging begins.
        if sel.is_none() && !st.window_snap && frame.contains_point(st.pointer) {
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.28);
            cr.set_line_width(1.0);
            cr.move_to(frame.x, st.pointer.y + 0.5);
            cr.line_to(frame.max_x(), st.pointer.y + 0.5);
            cr.move_to(st.pointer.x + 0.5, frame.y);
            cr.line_to(st.pointer.x + 0.5, frame.max_y());
            let _ = cr.stroke();
        }

        // Hovered window highlight (window snap mode).
        if sel.is_none()
            && st.window_snap
            && let Some(i) = st.hovered
        {
            let r = self.window_rect(i);
            cr.set_source_rgba(0.39, 0.40, 0.95, 0.24);
            cr.rectangle(r.x, r.y, r.width, r.height);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(0.51, 0.55, 1.0, 0.95);
            cr.set_line_width(2.5);
            let _ = cr.stroke();
            let w = &self.windows[i];
            let mut label = w.app.name.clone();
            if let Some(t) = w.title.as_deref().filter(|t| !t.is_empty()) {
                label = format!("{label} — {t}");
            }
            if label.chars().count() > 60 {
                label = label.chars().take(57).collect::<String>() + "…";
            }
            draw_label_pill(cr, &label, r.x + 8.0, r.y + 8.0, 12.0, false);
            draw_label_pill(cr, &dimension_label(r), r.x + 8.0, r.y + 38.0, 11.0, true);
        }

        if let Some(r) = sel {
            if st.annotate.is_some() {
                self.draw_annotations(cr, r, &st);
            }
            self.draw_selection_chrome(cr, r, &st);
        } else {
            let banner = if st.window_snap {
                match self.opts.purpose {
                    AreaPurpose::Recording { .. } => {
                        "Click a window to record  ·  A: Area mode  ·  Esc: Cancel"
                    }
                    _ => "Click a window to capture  ·  A: Area mode  ·  Esc: Cancel",
                }
            } else {
                match self.opts.purpose {
                    AreaPurpose::Recording { gif: true } => {
                        "Drag to select GIF area  ·  Enter: Fullscreen  ·  Esc: Cancel"
                    }
                    AreaPurpose::Recording { gif: false } => {
                        "Drag to select recording area  ·  A: Window  ·  Enter: Fullscreen  ·  Esc: Cancel"
                    }
                    AreaPurpose::Scrolling => "Drag to select scrolling viewport  ·  Esc: Cancel",
                    AreaPurpose::Ocr { translate: true } => {
                        "Drag over text to translate  ·  Esc: Cancel"
                    }
                    AreaPurpose::Ocr { translate: false } => {
                        "Drag over text or QR code (OCR)  ·  Esc: Cancel"
                    }
                    AreaPurpose::Cutout => {
                        "Drag around object to remove background  ·  Esc: Cancel"
                    }
                    AreaPurpose::Screenshot => {
                        "Drag to select area  ·  A: Window  ·  M: Loupe  ·  Enter: Fullscreen  ·  Esc: Cancel"
                    }
                }
            };
            set_font(cr, 12.0, true, false);
            let (tw, _) = text_size(cr, banner);
            let bx = frame.x + ((frame.width - (tw + 18.0)) * 0.5).max(12.0);
            draw_label_pill(cr, banner, bx, frame.y + 20.0, 12.0, false);
        }

        if st.loupe_on {
            self.draw_loupe(cr, frame, &st);
        }
        let _ = cr.restore();
    }

    fn on_event(&self, event: OverlayEvent) -> bool {
        if self.state.borrow().finished {
            return false;
        }
        match event {
            OverlayEvent::Motion { x, y, state } => {
                self.on_motion(Point::new(x, y), state);
                false
            }
            OverlayEvent::Press {
                button,
                x,
                y,
                n_press,
                state,
            } => self.on_press(button, Point::new(x, y), n_press, state),
            OverlayEvent::Release { button, x, y, .. } => self.on_release(button, Point::new(x, y)),
            OverlayEvent::Key {
                key,
                state,
                pressed,
            } => self.on_key(key, state, pressed),
            OverlayEvent::Scroll { dy, .. } => self.on_scroll(dy),
        }
    }

    fn on_dismiss(&self) {
        self.remove_toolbar();
        self.state.borrow_mut().finished = true;
        let _ = self.busy_toolbar.get();
    }
}
