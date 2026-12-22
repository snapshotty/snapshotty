//! Crop tool on the Video Studio preview: a draggable frame drawn over the uncropped picture plus
//! an Apply / Cancel bar with aspect-ratio locks. Nothing changes until Apply.

use super::player::PreviewEngine;
use super::timeline_view::{lock_state, set_pill_active};
use gtk4::prelude::*;
use snapshotty_core::{Rect, Size};
use snapshotty_video::{CropHandle, VideoCrop, VideoEditorState};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// Grab distance around the frame's edges and corners, in widget pixels.
const GRAB_PX: f64 = 14.0;

/// Room kept around the picture while cropping, so handles on its border stay visible and easy to
/// grab.
const MARGIN_PX: f64 = 16.0;

const ASPECTS: [(&str, Option<f64>); 6] = [
    ("Free", None),
    ("16:9", Some(16.0 / 9.0)),
    ("9:16", Some(9.0 / 16.0)),
    ("1:1", Some(1.0)),
    ("4:3", Some(4.0 / 3.0)),
    ("3:4", Some(3.0 / 4.0)),
];

/// Where a `frame` sized picture lands inside a `w × h` widget (centered, aspect preserved, at
/// least `margin` away from the borders).
fn fit_picture(w: f64, h: f64, frame: (i32, i32), margin: f64) -> Option<Rect> {
    let (sw, sh) = (f64::from(frame.0), f64::from(frame.1));
    let (room_w, room_h) = (w - 2.0 * margin, h - 2.0 * margin);
    if sw <= 0.0 || sh <= 0.0 || room_w <= 0.0 || room_h <= 0.0 {
        return None;
    }
    let scale = (room_w / sw).min(room_h / sh);
    let (dw, dh) = (sw * scale, sh * scale);
    Some(Rect::new((w - dw) * 0.5, (h - dh) * 0.5, dw, dh))
}

/// What a press at `(x, y)` grabs. `None` starts drawing a new frame.
fn handle_at(frame: Rect, x: f64, y: f64) -> Option<CropHandle> {
    let inside = |v: f64, lo: f64, hi: f64| v >= lo - GRAB_PX && v <= hi + GRAB_PX;
    if !inside(x, frame.min_x(), frame.max_x()) || !inside(y, frame.min_y(), frame.max_y()) {
        return None;
    }
    // On a small frame the nearer edge wins.
    let edge = |v: f64, lo: f64, hi: f64| -> i8 {
        let (dl, dh) = ((v - lo).abs(), (v - hi).abs());
        if dl.min(dh) > GRAB_PX {
            0
        } else if dl <= dh {
            -1
        } else {
            1
        }
    };
    Some(CropHandle::new(
        edge(x, frame.min_x(), frame.max_x()),
        edge(y, frame.min_y(), frame.max_y()),
    ))
}

fn cursor_name(handle: Option<CropHandle>) -> &'static str {
    match handle.map(|h| (h.x, h.y)) {
        None => "crosshair",
        Some((0, 0)) => "move",
        Some((_, 0)) => "ew-resize",
        Some((0, _)) => "ns-resize",
        Some((x, y)) if x == y => "nwse-resize",
        Some(_) => "nesw-resize",
    }
}

#[derive(Clone, Copy)]
enum Drag {
    /// Dragging part of the frame as it was when the drag began.
    Handle(Rect, CropHandle),
    /// Drawing a new frame from this normalized corner.
    New(f64, f64),
}

pub struct CropView {
    /// Aspect / Reset / Cancel / Apply bar, visible only while cropping.
    pub bar: gtk4::Box,
    state: Arc<Mutex<VideoEditorState>>,
    preview: Rc<PreviewEngine>,
    area: gtk4::DrawingArea,
    active: Cell<bool>,
    rect: Cell<Rect>,
    aspect: Cell<Option<f64>>,
    drag: Cell<Option<Drag>>,
    aspect_buttons: Vec<gtk4::Button>,
    size_label: gtk4::Label,
    on_changed: RefCell<Option<Rc<dyn Fn()>>>,
}

impl CropView {
    pub fn new(
        state: Arc<Mutex<VideoEditorState>>,
        preview: Rc<PreviewEngine>,
        area: &gtk4::DrawingArea,
    ) -> Rc<Self> {
        let button = |label: &str, tip: &str, class: &str| {
            let b = gtk4::Button::with_label(label);
            b.add_css_class(class);
            b.set_tooltip_text(Some(tip));
            b.set_focus_on_click(false);
            b
        };

        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.add_css_class("snapshotty-bottombar");
        bar.set_visible(false);
        let aspect_buttons: Vec<gtk4::Button> = ASPECTS
            .iter()
            .map(|(label, ratio)| {
                let tip = if ratio.is_some() {
                    "Lock the crop to this shape"
                } else {
                    "Crop to any shape"
                };
                let b = button(label, tip, "snapshotty-pill");
                bar.append(&b);
                b
            })
            .collect();
        let size_label = gtk4::Label::new(None);
        size_label.add_css_class("snapshotty-muted");
        size_label.set_hexpand(true);
        bar.append(&size_label);
        let reset = button("Reset", "Select the whole picture again", "snapshotty-pill");
        let cancel = button(
            "Cancel",
            "Close without changing the crop (Esc)",
            "snapshotty-pill",
        );
        let apply = button("Apply", "Crop the video (Enter)", "snapshotty-pill-primary");
        for b in [&reset, &cancel, &apply] {
            bar.append(b);
        }

        let this = Rc::new(Self {
            bar,
            state,
            preview,
            area: area.clone(),
            active: Cell::new(false),
            rect: Cell::new(VideoCrop::FULL),
            aspect: Cell::new(None),
            drag: Cell::new(None),
            aspect_buttons,
            size_label,
            on_changed: RefCell::new(None),
        });

        for (i, b) in this.aspect_buttons.iter().enumerate() {
            let weak = Rc::downgrade(&this);
            b.connect_clicked(move |_| {
                if let Some(v) = weak.upgrade() {
                    v.choose_aspect(ASPECTS[i].1);
                }
            });
        }
        let on_click = |b: &gtk4::Button, f: fn(&Self)| {
            let weak = Rc::downgrade(&this);
            b.connect_clicked(move |_| {
                if let Some(v) = weak.upgrade() {
                    f(&v);
                }
            });
        };
        on_click(&reset, |v| {
            v.rect.set(VideoCrop::FULL);
            v.choose_aspect(None);
        });
        on_click(&cancel, |v| {
            v.cancel();
        });
        on_click(&apply, |v| {
            v.apply();
        });

        let gesture = gtk4::GestureDrag::new();
        gesture.set_button(1);
        {
            let weak = Rc::downgrade(&this);
            gesture.connect_drag_begin(move |_, x, y| {
                if let Some(v) = weak.upgrade() {
                    v.on_press(x, y);
                }
            });
        }
        {
            let weak = Rc::downgrade(&this);
            gesture.connect_drag_update(move |_, ox, oy| {
                if let Some(v) = weak.upgrade() {
                    v.on_drag(ox, oy);
                }
            });
        }
        {
            let weak = Rc::downgrade(&this);
            gesture.connect_drag_end(move |_, _, _| {
                if let Some(v) = weak.upgrade() {
                    v.drag.set(None);
                }
            });
        }
        area.add_controller(gesture);

        let motion = gtk4::EventControllerMotion::new();
        {
            let weak = Rc::downgrade(&this);
            motion.connect_motion(move |_, x, y| {
                if let Some(v) = weak.upgrade()
                    && v.active.get()
                    && v.drag.get().is_none()
                {
                    v.area
                        .set_cursor_from_name(Some(cursor_name(v.grab_at(x, y))));
                }
            });
        }
        area.add_controller(motion);
        this
    }

    /// Called whenever the tool opens or closes, so the preview can be rendered again.
    pub fn set_on_changed(&self, f: Rc<dyn Fn()>) {
        *self.on_changed.borrow_mut() = Some(f);
    }

    pub fn is_active(&self) -> bool {
        self.active.get()
    }

    /// Opens the tool on the current crop, or applies it when it is already open.
    pub fn toggle(&self) {
        if self.active.get() {
            self.apply();
            return;
        }
        let current = lock_state(&self.state).crop();
        self.rect.set(current.unwrap_or(VideoCrop::FULL));
        self.active.set(true);
        self.bar.set_visible(true);
        self.choose_aspect(None);
        self.notify();
    }

    /// Applies the pending frame. Returns `true` when the tool was open.
    pub fn apply(&self) -> bool {
        if !self.active.get() {
            return false;
        }
        lock_state(&self.state).set_crop(Some(self.rect.get()));
        self.close();
        true
    }

    /// Closes the tool without touching the crop. Returns `true` when it was open.
    pub fn cancel(&self) -> bool {
        if !self.active.get() {
            return false;
        }
        self.close();
        true
    }

    fn close(&self) {
        self.active.set(false);
        self.drag.set(None);
        self.bar.set_visible(false);
        self.area.set_cursor_from_name(None);
        self.notify();
    }

    fn notify(&self) {
        let cb = self.on_changed.borrow().clone();
        if let Some(cb) = cb {
            cb();
        }
        self.area.queue_draw();
    }

    fn natural(&self) -> Size {
        lock_state(&self.state).natural_size
    }

    fn choose_aspect(&self, aspect: Option<f64>) {
        self.aspect.set(aspect);
        for (b, (_, ratio)) in self.aspect_buttons.iter().zip(ASPECTS) {
            set_pill_active(b, ratio == aspect);
        }
        if let Some(ratio) = aspect {
            self.rect.set(VideoCrop::with_aspect(
                self.rect.get(),
                ratio,
                self.natural(),
            ));
        }
        self.refresh();
    }

    fn refresh(&self) {
        let n = self.natural();
        let px = VideoCrop::pixels(self.rect.get(), n.width as u32, n.height as u32);
        self.size_label
            .set_text(&format!("{} × {} px", px.width, px.height));
        self.area.queue_draw();
    }

    /// Where the preview picture is drawn inside a `w × h` preview area.
    pub fn picture_rect(&self, w: f64, h: f64) -> Option<Rect> {
        let margin = if self.active.get() { MARGIN_PX } else { 0.0 };
        fit_picture(w, h, self.preview.frame_size(), margin)
    }

    fn picture(&self) -> Option<Rect> {
        self.picture_rect(f64::from(self.area.width()), f64::from(self.area.height()))
    }

    /// The pending crop in widget coordinates.
    fn frame_on(&self, picture: Rect) -> Rect {
        let r = self.rect.get();
        Rect::new(
            picture.x + r.x * picture.width,
            picture.y + r.y * picture.height,
            r.width * picture.width,
            r.height * picture.height,
        )
    }

    fn grab_at(&self, x: f64, y: f64) -> Option<CropHandle> {
        let handle = handle_at(self.frame_on(self.picture()?), x, y)?;
        // Moving a full-size frame does nothing, so a drag inside it draws a new one.
        (handle != CropHandle::MOVE || self.rect.get() != VideoCrop::FULL).then_some(handle)
    }

    fn on_press(&self, x: f64, y: f64) {
        if !self.active.get() {
            return;
        }
        let Some(p) = self.picture() else { return };
        self.drag.set(Some(match self.grab_at(x, y) {
            Some(handle) => Drag::Handle(self.rect.get(), handle),
            None => Drag::New(
                ((x - p.x) / p.width).clamp(0.0, 1.0),
                ((y - p.y) / p.height).clamp(0.0, 1.0),
            ),
        }));
    }

    fn on_drag(&self, ox: f64, oy: f64) {
        let (Some(drag), Some(p)) = (self.drag.get(), self.picture()) else {
            return;
        };
        let (start, handle) = match drag {
            Drag::Handle(start, handle) => (start, handle),
            // Ignore the jitter of a plain click so it does not replace the frame.
            Drag::New(..) if ox.hypot(oy) < 6.0 => return,
            Drag::New(x, y) => (
                Rect::new(x, y, 0.0, 0.0),
                CropHandle::new(if ox < 0.0 { -1 } else { 1 }, if oy < 0.0 { -1 } else { 1 }),
            ),
        };
        self.rect.set(VideoCrop::drag(
            start,
            handle,
            ox / p.width,
            oy / p.height,
            self.aspect.get(),
            self.natural(),
        ));
        self.refresh();
    }

    /// Draws the dimmed surroundings, thirds grid and handles over the preview.
    pub fn draw(&self, cr: &cairo::Context, w: f64, h: f64) {
        if !self.active.get() {
            return;
        }
        let Some(p) = self.picture_rect(w, h) else {
            return;
        };
        let f = self.frame_on(p);
        cr.save().ok();
        cr.set_fill_rule(cairo::FillRule::EvenOdd);
        cr.rectangle(p.x, p.y, p.width, p.height);
        cr.rectangle(f.x, f.y, f.width, f.height);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.6);
        cr.fill().ok();

        cr.set_line_width(1.0);
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.35);
        for i in 1..3 {
            let t = f64::from(i) / 3.0;
            cr.move_to(f.x + f.width * t, f.y);
            cr.line_to(f.x + f.width * t, f.max_y());
            cr.move_to(f.x, f.y + f.height * t);
            cr.line_to(f.max_x(), f.y + f.height * t);
        }
        cr.stroke().ok();

        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.set_line_width(2.0);
        cr.rectangle(f.x, f.y, f.width, f.height);
        cr.stroke().ok();
        let c = f.center();
        for (hx, hy) in [
            (f.x, f.y),
            (c.x, f.y),
            (f.max_x(), f.y),
            (f.x, c.y),
            (f.max_x(), c.y),
            (f.x, f.max_y()),
            (c.x, f.max_y()),
            (f.max_x(), f.max_y()),
        ] {
            cr.rectangle(hx - 5.0, hy - 5.0, 10.0, 10.0);
        }
        cr.fill().ok();
        cr.restore().ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presses_grab_corners_edges_the_frame_or_nothing() {
        let frame = Rect::new(100.0, 100.0, 200.0, 100.0);
        let at = |x, y| handle_at(frame, x, y).map(|h| (h.x, h.y));
        assert_eq!(at(98.0, 103.0), Some((-1, -1)));
        assert_eq!(at(305.0, 195.0), Some((1, 1)));
        assert_eq!(at(200.0, 92.0), Some((0, -1)));
        assert_eq!(at(300.0, 150.0), Some((1, 0)));
        assert_eq!(at(200.0, 150.0), Some((0, 0)));
        assert_eq!(at(60.0, 150.0), None);
        assert_eq!(at(200.0, 240.0), None);
    }

    #[test]
    fn the_picture_is_centered_and_leaves_room_for_the_handles() {
        assert_eq!(
            fit_picture(1000.0, 500.0, (200, 100), 0.0),
            Some(Rect::new(0.0, 0.0, 1000.0, 500.0))
        );
        assert_eq!(
            fit_picture(1000.0, 500.0, (100, 100), 50.0),
            Some(Rect::new(300.0, 50.0, 400.0, 400.0))
        );
        assert_eq!(fit_picture(1000.0, 500.0, (0, 0), 0.0), None);
        assert_eq!(fit_picture(20.0, 20.0, (100, 100), 16.0), None);
    }
}
