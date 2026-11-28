use crate::backend::SystemClipboard;
use crate::design_system::{
    apply_surface_input_region, attach_file_drag_source, rounded_rect_path,
};
use crate::state::{AppAction, AppContext};
use anyhow::{Context, Result, anyhow};
use cairo;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::QuickAccessPinZoomMode;
use snapshotty_core::{CaptureOutputNaming, Point, Rect, SnapshottyPaths};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const MIN_PIN_ZOOM: f64 = 0.4;
const MAX_PIN_ZOOM: f64 = 8.0;
const LOCK_APPROACH_OPACITY: f64 = 0.18;
const MIN_WINDOW_WIDTH: i32 = 240;
const MIN_WINDOW_HEIGHT: i32 = 140;
const MAX_INITIAL_DIM: f64 = 680.0;

fn rgba_to_cairo_surface(rgba: &image::RgbaImage) -> Result<cairo::ImageSurface> {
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
                let r = u32::from(src[si]);
                let g = u32::from(src[si + 1]);
                let b = u32::from(src[si + 2]);
                let a = u32::from(src[si + 3]);
                dst[di] = ((b * a + 127) / 255) as u8;
                dst[di + 1] = ((g * a + 127) / 255) as u8;
                dst[di + 2] = ((r * a + 127) / 255) as u8;
                dst[di + 3] = a as u8;
            }
        }
    }
    Ok(surface)
}

fn primary_monitor_work_size() -> (f64, f64) {
    if let Some(display) = gdk::Display::default() {
        let monitors = display.monitors();
        if let Some(obj) = monitors.item(0)
            && let Ok(mon) = obj.downcast::<gdk::Monitor>()
        {
            let g = mon.geometry();
            if g.width() > 0 && g.height() > 0 {
                return (f64::from(g.width()), f64::from(g.height()));
            }
        }
    }
    (1920.0, 1080.0)
}

fn stage_pin_drag_copy(source_path: &Path, paths: &SnapshottyPaths) -> Option<PathBuf> {
    if !source_path.exists() {
        return None;
    }
    let drag_dir = paths.pin_drags_dir();
    std::fs::create_dir_all(&drag_dir).ok()?;
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("png");
    let stem = source_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Pinned");
    let dest = CaptureOutputNaming::make_unique_file_path(&drag_dir, Path::new(stem), ext);
    std::fs::copy(source_path, &dest).ok()?;
    Some(dest)
}

#[derive(Debug, Clone)]
struct PinViewState {
    base_width: f64,
    base_height: f64,
    viewport_width: f64,
    viewport_height: f64,
    zoom: f64,
    pan: Point,
    user_opacity: f64,
    effective_opacity: f64,
    locked: bool,
    pointer_approaching: bool,
    unlock_hovered: bool,
    hud_hovered: bool,
    drag_start_pan: Point,
    is_panning: bool,
}

/// Manages all active floating `"Snapshotty Pin"` reference windows.
pub struct QuickAccessPinManager {
    app: gtk4::Application,
    ctx: Arc<AppContext>,
    windows: RefCell<Vec<Rc<QuickAccessPinWindow>>>,
}

impl QuickAccessPinManager {
    pub fn new(app: &gtk4::Application, ctx: Arc<AppContext>) -> Rc<Self> {
        Rc::new(Self {
            app: app.clone(),
            ctx,
            windows: RefCell::new(Vec::new()),
        })
    }

    pub fn pin_image(self: &Rc<Self>, path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(anyhow!("Cannot pin missing file: {}", path.display()));
        }
        let decoded = image::open(path)
            .with_context(|| format!("Failed to decode image for pinning: {}", path.display()))?;
        let rgba = decoded.to_rgba8();
        let surface = rgba_to_cairo_surface(&rgba)?;

        let weak_mgr = Rc::downgrade(self);
        let pin_win = QuickAccessPinWindow::create(
            &self.app,
            self.ctx.clone(),
            path.to_path_buf(),
            surface,
            rgba.width(),
            rgba.height(),
            move |closed_id| {
                if let Some(mgr) = weak_mgr.upgrade() {
                    mgr.windows.borrow_mut().retain(|w| w.id != closed_id);
                }
            },
        );

        pin_win.present();
        self.windows.borrow_mut().push(pin_win);
        Ok(())
    }

    pub fn active_count(&self) -> usize {
        self.windows.borrow().len()
    }

    pub fn close_all(&self) {
        let active: Vec<Rc<QuickAccessPinWindow>> = self.windows.borrow_mut().drain(..).collect();
        for win in active {
            win.close();
        }
    }
}

/// Borderless floating GTK4 reference window titled `"Snapshotty Pin"` supporting smooth zoom
/// (`FixedViewport` & `WindowFollowsImage`), drag-to-move / pan, opacity slider, `PinDrags`
/// outbound drag chip, and click-through **Lock Mode** fading to `18%` opacity on pointer approach.
pub struct QuickAccessPinWindow {
    pub id: Uuid,
    ctx: Arc<AppContext>,
    source_path: PathBuf,
    window: gtk4::Window,
    canvas: gtk4::DrawingArea,
    hud_bar: gtk4::Box,
    unlock_btn: gtk4::Button,
    zoom_badge: gtk4::Label,
    state: Rc<RefCell<PinViewState>>,
    anim_timer: Cell<Option<glib::SourceId>>,
    on_closed: Box<dyn Fn(Uuid)>,
}

impl QuickAccessPinWindow {
    fn create<F>(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        source_path: PathBuf,
        image_surface: cairo::ImageSurface,
        img_w: u32,
        img_h: u32,
        on_closed: F,
    ) -> Rc<Self>
    where
        F: Fn(Uuid) + 'static,
    {
        let id = Uuid::new_v4();
        let (mon_w, mon_h) = primary_monitor_work_size();
        let max_w = (mon_w * 0.55)
            .min(MAX_INITIAL_DIM)
            .max(f64::from(MIN_WINDOW_WIDTH));
        let max_h = (mon_h * 0.65)
            .min(MAX_INITIAL_DIM)
            .max(f64::from(MIN_WINDOW_HEIGHT));

        let raw_w = f64::from(img_w.max(1));
        let raw_h = f64::from(img_h.max(1));
        let fit_scale = (max_w / raw_w).min(max_h / raw_h).min(1.0);
        let base_w = (raw_w * fit_scale).round().max(f64::from(MIN_WINDOW_WIDTH));
        let base_h = (raw_h * fit_scale)
            .round()
            .max(f64::from(MIN_WINDOW_HEIGHT));

        let state = Rc::new(RefCell::new(PinViewState {
            base_width: base_w,
            base_height: base_h,
            viewport_width: base_w,
            viewport_height: base_h,
            zoom: 1.0,
            pan: Point::ZERO,
            user_opacity: 1.0,
            effective_opacity: 1.0,
            locked: false,
            pointer_approaching: false,
            unlock_hovered: false,
            hud_hovered: false,
            drag_start_pan: Point::ZERO,
            is_panning: false,
        }));

        let window = gtk4::Window::new();
        window.set_application(Some(app));
        window.set_title(Some("Snapshotty Pin"));
        window.set_decorated(false);
        window.set_resizable(false);
        window.add_css_class("snapshotty-transparent");
        window.set_default_size(base_w as i32, base_h as i32);

        let overlay = gtk4::Overlay::new();

        let canvas = gtk4::DrawingArea::new();
        canvas.set_content_width(base_w as i32);
        canvas.set_content_height(base_h as i32);
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);

        {
            let draw_state = state.clone();
            let draw_ctx = ctx.clone();
            canvas.set_draw_func(move |_area, cr, width, height| {
                let st = draw_state.borrow();
                let w = f64::from(width.max(1));
                let h = f64::from(height.max(1));
                let radius = 12.0;

                cr.save().ok();
                cr.set_operator(cairo::Operator::Source);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();
                cr.restore().ok();

                let opacity = st.effective_opacity.clamp(0.10, 1.0);
                let inset = 2.0;
                let inner_w = (w - inset * 2.0).max(1.0);
                let inner_h = (h - inset * 2.0).max(1.0);

                // Clip rounded viewport
                cr.save().ok();
                rounded_rect_path(cr, inset, inset, inner_w, inner_h, radius);
                cr.clip();

                // Subtle dark backing under transparent PNG cutouts
                let dark = draw_ctx.is_dark_mode();
                if dark {
                    cr.set_source_rgba(0.08, 0.09, 0.12, 0.86 * opacity);
                } else {
                    cr.set_source_rgba(0.96, 0.97, 0.99, 0.90 * opacity);
                }
                let _ = cr.paint();

                // Draw zoomed & panned image centered in viewport
                let img_px_w = f64::from(image_surface.width().max(1));
                let img_px_h = f64::from(image_surface.height().max(1));
                let FitDims { draw_w, draw_h } =
                    compute_fitted_dims(img_px_w, img_px_h, inner_w, inner_h, st.zoom);

                let origin_x = inset + (inner_w - draw_w) * 0.5 + st.pan.x;
                let origin_y = inset + (inner_h - draw_h) * 0.5 + st.pan.y;

                cr.save().ok();
                cr.translate(origin_x, origin_y);
                cr.scale(draw_w / img_px_w, draw_h / img_px_h);
                let _ = cr.set_source_surface(&image_surface, 0.0, 0.0);
                if st.zoom >= 3.0 {
                    cr.source().set_filter(cairo::Filter::Nearest);
                } else {
                    cr.source().set_filter(cairo::Filter::Bilinear);
                }
                let _ = cr.paint_with_alpha(opacity);
                cr.restore().ok();

                cr.restore().ok();

                // Specular Liquid Glass hairline border
                rounded_rect_path(
                    cr,
                    inset + 0.5,
                    inset + 0.5,
                    inner_w - 1.0,
                    inner_h - 1.0,
                    radius,
                );
                if st.locked {
                    cr.set_source_rgba(0.39, 0.40, 0.95, 0.48 * opacity);
                } else {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.28 * opacity);
                }
                cr.set_line_width(1.2);
                let _ = cr.stroke();
            });
        }

        overlay.set_child(Some(&canvas));

        // Top floating HUD bar (visible when unlocked & hovered)
        let hud_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        hud_bar.add_css_class("snapshotty-glass-card");
        hud_bar.set_halign(gtk4::Align::Fill);
        hud_bar.set_valign(gtk4::Align::Start);
        hud_bar.set_margin_top(8);
        hud_bar.set_margin_start(8);
        hud_bar.set_margin_end(8);
        hud_bar.set_opacity(0.0);

        let drag_chip = gtk4::Button::with_label("Drag");
        drag_chip.add_css_class("snapshotty-pill");
        drag_chip.set_tooltip_text(Some("Drag pinned screenshot into another app"));
        {
            let src = source_path.clone();
            let paths = ctx.paths.clone();
            attach_file_drag_source(&drag_chip, move || stage_pin_drag_copy(&src, &paths), || {});
        }
        hud_bar.append(&drag_chip);

        let zoom_badge = gtk4::Label::new(Some("100%"));
        zoom_badge.add_css_class("snapshotty-keycap");
        hud_bar.append(&zoom_badge);

        let opacity_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.20, 1.0, 0.02);
        opacity_scale.set_value(1.0);
        opacity_scale.set_draw_value(false);
        opacity_scale.set_size_request(76, 24);
        opacity_scale.set_tooltip_text(Some("Pin Opacity (20%–100%)"));
        hud_bar.append(&opacity_scale);

        let hud_spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        hud_spacer.set_hexpand(true);
        hud_bar.append(&hud_spacer);

        let lock_btn = gtk4::Button::with_label("Lock");
        lock_btn.add_css_class("snapshotty-pill");
        lock_btn.set_tooltip_text(Some("Enable click-through reference overlay mode"));
        hud_bar.append(&lock_btn);

        let copy_btn = gtk4::Button::with_label("Copy");
        copy_btn.add_css_class("snapshotty-pill");
        hud_bar.append(&copy_btn);

        let annotate_btn = gtk4::Button::with_label("Annotate");
        annotate_btn.add_css_class("snapshotty-pill");
        hud_bar.append(&annotate_btn);

        let close_btn = gtk4::Button::with_label("✕");
        close_btn.add_css_class("snapshotty-circle-overlay");
        close_btn.set_tooltip_text(Some("Close pinned screenshot"));
        hud_bar.append(&close_btn);

        overlay.add_overlay(&hud_bar);
        overlay.set_measure_overlay(&hud_bar, false);

        // Top-right Unlock pill (strictly restricted input region in Lock Mode!)
        let unlock_btn = gtk4::Button::with_label("Unlock");
        unlock_btn.add_css_class("snapshotty-pill-primary");
        unlock_btn.set_halign(gtk4::Align::End);
        unlock_btn.set_valign(gtk4::Align::Start);
        unlock_btn.set_margin_top(10);
        unlock_btn.set_margin_end(10);
        unlock_btn.set_visible(false);
        unlock_btn.set_tooltip_text(Some("Exit click-through Lock Mode"));
        overlay.add_overlay(&unlock_btn);
        overlay.set_measure_overlay(&unlock_btn, false);

        window.set_child(Some(&overlay));

        let this = Rc::new(Self {
            id,
            ctx,
            source_path,
            window,
            canvas,
            hud_bar,
            unlock_btn,
            zoom_badge,
            state,
            anim_timer: Cell::new(None),
            on_closed: Box::new(on_closed),
        });

        this.wire_interactions(opacity_scale, lock_btn, copy_btn, annotate_btn, close_btn);
        this
    }

    pub fn present(&self) {
        self.window.present();
        self.sync_input_region();
    }

    pub fn close(&self) {
        if let Some(timer) = self.anim_timer.take() {
            timer.remove();
        }
        self.window.close();
    }

    fn wire_interactions(
        self: &Rc<Self>,
        opacity_scale: gtk4::Scale,
        lock_btn: gtk4::Button,
        copy_btn: gtk4::Button,
        annotate_btn: gtk4::Button,
        close_btn: gtk4::Button,
    ) {
        // Window hover shows/hides HUD smoothly when unlocked
        let win_motion = gtk4::EventControllerMotion::new();
        {
            let weak = Rc::downgrade(self);
            win_motion.connect_enter(move |_ctrl, _x, _y| {
                if let Some(this) = weak.upgrade() {
                    let mut st = this.state.borrow_mut();
                    st.hud_hovered = true;
                    if !st.locked {
                        this.hud_bar.set_opacity(1.0);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            win_motion.connect_leave(move |_ctrl| {
                if let Some(this) = weak.upgrade() {
                    let mut st = this.state.borrow_mut();
                    st.hud_hovered = false;
                    if !st.locked {
                        this.hud_bar.set_opacity(0.0);
                    }
                }
            });
        }
        self.window.add_controller(win_motion);

        // Unlock pill hover triggers 18% opacity fade even on Wayland
        let unlock_motion = gtk4::EventControllerMotion::new();
        {
            let weak = Rc::downgrade(self);
            unlock_motion.connect_enter(move |_ctrl, _x, _y| {
                if let Some(this) = weak.upgrade() {
                    this.state.borrow_mut().unlock_hovered = true;
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            unlock_motion.connect_leave(move |_ctrl| {
                if let Some(this) = weak.upgrade() {
                    this.state.borrow_mut().unlock_hovered = false;
                }
            });
        }
        self.unlock_btn.add_controller(unlock_motion);

        // Opacity slider (20%..100%)
        {
            let weak = Rc::downgrade(self);
            opacity_scale.connect_value_changed(move |scale| {
                if let Some(this) = weak.upgrade() {
                    let val = scale.value().clamp(0.20, 1.0);
                    let mut st = this.state.borrow_mut();
                    st.user_opacity = val;
                    if !st.locked {
                        st.effective_opacity = val;
                    }
                    drop(st);
                    this.canvas.queue_draw();
                }
            });
        }

        // Lock & Unlock buttons
        {
            let weak = Rc::downgrade(self);
            lock_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_locked(true);
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.unlock_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_locked(false);
                }
            });
        }

        // Copy button
        {
            let weak = Rc::downgrade(self);
            copy_btn.connect_clicked(move |btn| {
                if let Some(this) = weak.upgrade() {
                    let mode = this.ctx.prefs().capture.clipboard_content;
                    if SystemClipboard::copy_captured_image(&this.ctx, &this.source_path, mode)
                        .is_ok()
                    {
                        this.ctx.play_sound("copy");
                        btn.set_label("Copied");
                        let b = btn.clone();
                        glib::timeout_add_local_once(Duration::from_millis(900), move || {
                            b.set_label("Copy");
                        });
                    }
                }
            });
        }

        // Annotate button
        {
            let weak = Rc::downgrade(self);
            annotate_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.ctx.dispatch(AppAction::OpenAnnotate {
                        path: Some(this.source_path.clone()),
                        quick_access_id: None,
                    });
                }
            });
        }

        // Close button + window close request
        {
            let weak = Rc::downgrade(self);
            close_btn.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    let closed_id = this.id;
                    (this.on_closed)(closed_id);
                    this.close();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            self.window.connect_close_request(move |_| {
                if let Some(this) = weak.upgrade() {
                    if let Some(timer) = this.anim_timer.take() {
                        timer.remove();
                    }
                    (this.on_closed)(this.id);
                }
                glib::Propagation::Proceed
            });
        }

        // Smooth scroll-wheel zoom (0.4x..8.0x)
        let scroll_ctrl =
            gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::VERTICAL);
        {
            let weak = Rc::downgrade(self);
            scroll_ctrl.connect_scroll(move |_ctrl, _dx, dy| {
                let Some(this) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if this.state.borrow().locked {
                    return glib::Propagation::Proceed;
                }
                let factor = if dy < 0.0 { 1.12 } else { 1.0 / 1.12 };
                this.apply_zoom_factor(factor);
                glib::Propagation::Stop
            });
        }
        self.canvas.add_controller(scroll_ctrl);

        // Drag-to-move window or pan zoomed image
        let drag = gtk4::GestureDrag::new();
        drag.set_button(1);
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_begin(move |gesture, start_x, start_y| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let mode = this.ctx.prefs().quick_access.pin_zoom_mode;
                let mods = gesture.current_event_state();
                let force_window_move =
                    mods.contains(gdk::ModifierType::ALT_MASK) || start_y <= 44.0;

                let mut st = this.state.borrow_mut();
                if st.locked {
                    return;
                }
                if !force_window_move
                    && mode == QuickAccessPinZoomMode::FixedViewport
                    && st.zoom > 1.01
                {
                    st.is_panning = true;
                    st.drag_start_pan = st.pan;
                } else {
                    st.is_panning = false;
                    drop(st);
                    if let Some(ev) = gesture.current_event()
                        && let Some(device) = ev.device()
                        && let Some(surface) = this.window.surface()
                        && let Ok(toplevel) = surface.downcast::<gdk::Toplevel>()
                    {
                        let btn = gesture.current_button() as i32;
                        toplevel.begin_move(&device, btn, start_x, start_y, ev.time());
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_update(move |_gesture, offset_x, offset_y| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let mut st = this.state.borrow_mut();
                if !st.is_panning || st.locked {
                    return;
                }
                let raw_pan = Point::new(
                    st.drag_start_pan.x + offset_x,
                    st.drag_start_pan.y + offset_y,
                );
                st.pan =
                    clamp_pan_for_viewport(raw_pan, st.viewport_width, st.viewport_height, st.zoom);
                drop(st);
                this.canvas.queue_draw();
            });
        }
        {
            let weak = Rc::downgrade(self);
            drag.connect_drag_end(move |_gesture, _ox, _oy| {
                if let Some(this) = weak.upgrade() {
                    this.state.borrow_mut().is_panning = false;
                }
            });
        }
        self.canvas.add_controller(drag);

        // Escape closes unlocked pin window; '0' resets zoom to 100%
        let key_ctrl = gtk4::EventControllerKey::new();
        {
            let weak = Rc::downgrade(self);
            key_ctrl.connect_key_pressed(move |_ctrl, keyval, _code, _mods| {
                let Some(this) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if keyval == gdk::Key::Escape && !this.state.borrow().locked {
                    let closed_id = this.id;
                    (this.on_closed)(closed_id);
                    this.close();
                    return glib::Propagation::Stop;
                }
                if keyval == gdk::Key::_0 {
                    this.reset_zoom();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        self.window.add_controller(key_ctrl);
    }

    fn apply_zoom_factor(&self, factor: f64) {
        let mode = self.ctx.prefs().quick_access.pin_zoom_mode;
        let (mon_w, mon_h) = primary_monitor_work_size();
        let mut st = self.state.borrow_mut();
        let new_zoom = (st.zoom * factor).clamp(MIN_PIN_ZOOM, MAX_PIN_ZOOM);
        st.zoom = new_zoom;

        match mode {
            QuickAccessPinZoomMode::FixedViewport => {
                st.pan =
                    clamp_pan_for_viewport(st.pan, st.viewport_width, st.viewport_height, new_zoom);
            }
            QuickAccessPinZoomMode::WindowFollowsImage => {
                let target_w = (st.base_width * new_zoom)
                    .round()
                    .clamp(f64::from(MIN_WINDOW_WIDTH), mon_w * 0.92);
                let target_h = (st.base_height * new_zoom)
                    .round()
                    .clamp(f64::from(MIN_WINDOW_HEIGHT), mon_h * 0.92);
                st.viewport_width = target_w;
                st.viewport_height = target_h;
                st.pan = Point::ZERO;
                self.canvas.set_content_width(target_w as i32);
                self.canvas.set_content_height(target_h as i32);
                self.window
                    .set_default_size(target_w as i32, target_h as i32);
            }
        }

        let pct = (new_zoom * 100.0).round() as i32;
        drop(st);
        self.zoom_badge.set_text(&format!("{pct}%"));
        self.canvas.queue_draw();
        self.sync_input_region();
    }

    fn reset_zoom(&self) {
        let current = self.state.borrow().zoom;
        if (current - 1.0).abs() > f64::EPSILON {
            self.apply_zoom_factor(1.0 / current);
        }
    }

    fn set_locked(self: &Rc<Self>, locked: bool) {
        {
            let mut st = self.state.borrow_mut();
            st.locked = locked;
            st.is_panning = false;
            if !locked {
                st.pointer_approaching = false;
                st.unlock_hovered = false;
                st.effective_opacity = st.user_opacity;
            }
        }

        if locked {
            self.hud_bar.set_visible(false);
            self.unlock_btn.set_visible(true);
            self.start_lock_proximity_watcher();
        } else {
            if let Some(timer) = self.anim_timer.take() {
                timer.remove();
            }
            self.unlock_btn.set_visible(false);
            self.hud_bar.set_visible(true);
            self.hud_bar.set_opacity(1.0);
        }

        self.sync_input_region();
        self.canvas.queue_draw();

        // Re-sync input region on next idle tick once Unlock pill geometry is allocated
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.sync_input_region();
            }
        });
    }

    fn start_lock_proximity_watcher(self: &Rc<Self>) {
        if let Some(prev) = self.anim_timer.take() {
            prev.remove();
        }

        let weak = Rc::downgrade(self);
        let timer_id = glib::timeout_add_local(Duration::from_millis(45), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let is_near = this.probe_pointer_approaching();
            let mut needs_redraw = false;
            {
                let mut st = this.state.borrow_mut();
                if !st.locked {
                    return glib::ControlFlow::Break;
                }
                st.pointer_approaching = is_near;
                let target = if st.pointer_approaching || st.unlock_hovered {
                    LOCK_APPROACH_OPACITY
                } else {
                    st.user_opacity.min(0.78)
                };
                let delta = target - st.effective_opacity;
                if delta.abs() > 0.006 {
                    st.effective_opacity += delta * 0.32;
                    needs_redraw = true;
                } else if (st.effective_opacity - target).abs() > f64::EPSILON {
                    st.effective_opacity = target;
                    needs_redraw = true;
                }
            }
            if needs_redraw {
                this.canvas.queue_draw();
            }
            glib::ControlFlow::Continue
        });
        self.anim_timer.set(Some(timer_id));
    }

    fn probe_pointer_approaching(&self) -> bool {
        let Some(surface) = self.window.surface() else {
            return false;
        };
        let Some(display) = gdk::Display::default() else {
            return false;
        };
        let Some(seat) = display.default_seat() else {
            return false;
        };
        let Some(pointer) = seat.pointer() else {
            return false;
        };
        let Some((px, py, _mods)) = surface.device_position(&pointer) else {
            return false;
        };
        let st = self.state.borrow();
        let margin = 56.0;
        px >= -margin
            && px <= st.viewport_width + margin
            && py >= -margin
            && py <= st.viewport_height + margin
    }

    fn sync_input_region(&self) {
        let st = self.state.borrow();
        let vw = st.viewport_width.max(1.0);
        let vh = st.viewport_height.max(1.0);
        let locked = st.locked;
        drop(st);

        if locked {
            let unlock_rect = if let Some(b) = self.unlock_btn.compute_bounds(&self.window)
                && b.width() > 2.0
                && b.height() > 2.0
            {
                Rect::new(
                    f64::from(b.x()) - 4.0,
                    f64::from(b.y()) - 4.0,
                    f64::from(b.width()) + 8.0,
                    f64::from(b.height()) + 8.0,
                )
            } else {
                // Fallback top-right Unlock pill bounds before layout allocation
                Rect::new((vw - 96.0).max(0.0), 6.0, 90.0, 36.0)
            };
            apply_surface_input_region(&self.window, &[unlock_rect]);
        } else {
            apply_surface_input_region(&self.window, &[Rect::new(0.0, 0.0, vw, vh)]);
        }
    }
}

struct FitDims {
    draw_w: f64,
    draw_h: f64,
}

fn compute_fitted_dims(
    img_w: f64,
    img_h: f64,
    viewport_w: f64,
    viewport_h: f64,
    zoom: f64,
) -> FitDims {
    let fit = (viewport_w / img_w).min(viewport_h / img_h);
    FitDims {
        draw_w: (img_w * fit * zoom).max(1.0),
        draw_h: (img_h * fit * zoom).max(1.0),
    }
}

fn clamp_pan_for_viewport(pan: Point, viewport_w: f64, viewport_h: f64, zoom: f64) -> Point {
    if zoom <= 1.0 {
        return Point::ZERO;
    }
    let max_x = ((viewport_w * zoom - viewport_w) * 0.5).max(0.0);
    let max_y = ((viewport_h * zoom - viewport_h) * 0.5).max(0.0);
    Point::new(pan.x.clamp(-max_x, max_x), pan.y.clamp(-max_y, max_y))
}
