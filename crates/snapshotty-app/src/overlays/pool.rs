//! Pooled fullscreen overlay windows (`Snapshotty Overlay`): one transparent window per monitor
//! that is created once, kept hidden, and re-presented in well under 50 ms for every capture mode.

use super::common::OverlayMonitor;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_core::Rect;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Input delivered to the active overlay session. Coordinates are global logical coordinates.
#[derive(Debug, Clone, Copy)]
pub enum OverlayEvent {
    Motion {
        x: f64,
        y: f64,
        state: gdk::ModifierType,
    },
    Press {
        button: u32,
        x: f64,
        y: f64,
        n_press: i32,
        state: gdk::ModifierType,
    },
    Release {
        button: u32,
        x: f64,
        y: f64,
        state: gdk::ModifierType,
    },
    Key {
        key: gdk::Key,
        state: gdk::ModifierType,
        pressed: bool,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        state: gdk::ModifierType,
    },
}

/// An overlay "mode" (area selection, color picker, ruler, ...) rendered by the pool.
pub trait OverlayHandler {
    /// Paints one surface. `cr` uses surface-local logical coordinates; `frame` is the surface's
    /// monitor frame in global logical coordinates.
    fn draw(&self, cr: &cairo::Context, frame: Rect, surface_index: usize);
    /// Handles input; return `true` when the event was consumed.
    fn on_event(&self, event: OverlayEvent) -> bool;
    /// Called once when the pool dismisses the handler.
    fn on_dismiss(&self) {}
}

pub struct OverlaySurface {
    pub index: usize,
    pub window: gtk4::Window,
    pub area: gtk4::DrawingArea,
    pub fixed: gtk4::Fixed,
    frame: Cell<Rect>,
}

impl OverlaySurface {
    pub fn frame(&self) -> Rect {
        self.frame.get()
    }

    /// Converts a global logical point into surface-local coordinates.
    pub fn to_local(&self, gx: f64, gy: f64) -> (f64, f64) {
        let f = self.frame.get();
        (gx - f.x, gy - f.y)
    }
}

pub struct OverlayPool {
    app: gtk4::Application,
    surfaces: RefCell<Vec<Rc<OverlaySurface>>>,
    handler: RefCell<Option<Rc<dyn OverlayHandler>>>,
    last_pointer: Cell<(f64, f64)>,
    active: Cell<usize>,
    cursor: RefCell<String>,
}

impl OverlayPool {
    pub fn new(app: &gtk4::Application) -> Rc<Self> {
        Rc::new(Self {
            app: app.clone(),
            surfaces: RefCell::new(Vec::new()),
            handler: RefCell::new(None),
            last_pointer: Cell::new((0.0, 0.0)),
            active: Cell::new(0),
            cursor: RefCell::new("crosshair".to_string()),
        })
    }

    /// Creates (but does not show) `count` pooled windows so the first capture opens instantly.
    pub fn prewarm(self: &Rc<Self>, count: usize) {
        while self.surfaces.borrow().len() < count {
            self.create_surface();
        }
    }

    pub fn is_active(&self) -> bool {
        self.handler.borrow().is_some()
    }

    pub fn surface(&self, index: usize) -> Option<Rc<OverlaySurface>> {
        self.surfaces.borrow().get(index).cloned()
    }

    pub fn active_count(&self) -> usize {
        self.active.get()
    }

    pub fn last_pointer(&self) -> (f64, f64) {
        self.last_pointer.get()
    }

    /// Index of the active surface whose frame contains the global point.
    pub fn surface_index_at(&self, gx: f64, gy: f64) -> usize {
        let p = snapshotty_core::Point::new(gx, gy);
        let list = self.surfaces.borrow();
        for s in list.iter().take(self.active.get()) {
            if s.frame().contains_point(p) {
                return s.index;
            }
        }
        0
    }

    pub fn queue_draw(&self) {
        for s in self.surfaces.borrow().iter().take(self.active.get()) {
            s.area.queue_draw();
        }
    }

    pub fn set_cursor(&self, name: &str) {
        *self.cursor.borrow_mut() = name.to_string();
        for s in self.surfaces.borrow().iter().take(self.active.get()) {
            s.window.set_cursor_from_name(Some(name));
        }
    }

    /// Shows one fullscreen overlay window per monitor (for screenshot/frozen-backdrop modes)
    /// and routes all input to `handler`.
    pub fn present(
        self: &Rc<Self>,
        monitors: &[OverlayMonitor],
        handler: Rc<dyn OverlayHandler>,
        cursor: &str,
    ) {
        self.present_with_mode(monitors, handler, cursor, true);
    }

    /// Shows a live alpha-transparent maximized overlay window (non-fullscreen so GNOME Wayland
    /// composites the live moving desktop right through without requiring a screenshot capture).
    pub fn present_live(
        self: &Rc<Self>,
        monitors: &[OverlayMonitor],
        handler: Rc<dyn OverlayHandler>,
        cursor: &str,
    ) {
        self.present_with_mode(monitors, handler, cursor, false);
    }

    fn present_with_mode(
        self: &Rc<Self>,
        monitors: &[OverlayMonitor],
        handler: Rc<dyn OverlayHandler>,
        cursor: &str,
        fullscreen: bool,
    ) {
        self.dismiss();
        let count = if fullscreen {
            monitors.len()
        } else {
            1.min(monitors.len())
        };
        self.prewarm(count);
        *self.handler.borrow_mut() = Some(handler);
        *self.cursor.borrow_mut() = cursor.to_string();
        self.active.set(count);
        let surfaces = self.surfaces.borrow().clone();
        for (i, mon) in monitors.iter().take(count).enumerate() {
            let s = &surfaces[i];
            s.frame.set(mon.frame);
            if fullscreen {
                s.window.unmaximize();
                s.window
                    .set_default_size(mon.frame.width as i32, mon.frame.height as i32);
                match &mon.gdk {
                    Some(m) => s.window.fullscreen_on_monitor(m),
                    None => s.window.fullscreen(),
                }
            } else {
                s.window.unfullscreen();
                s.window.set_default_size(
                    mon.frame.width as i32,
                    (mon.frame.height as i32 - 32).max(400),
                );
                s.window.maximize();
            }
            s.window.set_cursor_from_name(Some(cursor));
            s.window.present();
            s.area.queue_draw();
        }
    }

    /// Hides every overlay window and drops the active handler.
    pub fn dismiss(&self) {
        let handler = self.handler.borrow_mut().take();
        if let Some(h) = handler {
            h.on_dismiss();
        }
        for s in self.surfaces.borrow().iter() {
            let mut child = s.fixed.first_child();
            while let Some(c) = child {
                let next = c.next_sibling();
                s.fixed.remove(&c);
                child = next;
            }
            if s.window.is_visible() {
                s.window.set_visible(false);
            }
        }
        self.active.set(0);
    }

    fn dispatch(&self, ev: OverlayEvent) -> bool {
        let handler = self.handler.borrow().clone();
        match handler {
            Some(h) => h.on_event(ev),
            None => false,
        }
    }

    fn create_surface(self: &Rc<Self>) -> Rc<OverlaySurface> {
        let index = self.surfaces.borrow().len();
        let window = gtk4::Window::new();
        window.set_application(Some(&self.app));
        window.set_title(Some("Snapshotty Overlay"));
        window.set_decorated(false);
        window.add_css_class("snapshotty-transparent");

        let overlay = gtk4::Overlay::new();
        let area = gtk4::DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        let fixed = gtk4::Fixed::new();
        overlay.set_child(Some(&area));
        overlay.add_overlay(&fixed);
        window.set_child(Some(&overlay));

        let surface = Rc::new(OverlaySurface {
            index,
            window: window.clone(),
            area: area.clone(),
            fixed,
            frame: Cell::new(Rect::new(0.0, 0.0, 1920.0, 1080.0)),
        });

        // Drawing
        {
            let weak_pool = Rc::downgrade(self);
            let weak_surface = Rc::downgrade(&surface);
            area.set_draw_func(move |_a, cr, _w, _h| {
                let _ = cr.save();
                cr.set_operator(cairo::Operator::Source);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
                let _ = cr.paint();
                let _ = cr.restore();
                let (Some(pool), Some(surface)) = (weak_pool.upgrade(), weak_surface.upgrade())
                else {
                    return;
                };
                let handler = pool.handler.borrow().clone();
                if let Some(h) = handler {
                    h.draw(cr, surface.frame(), surface.index);
                }
            });
        }

        // Motion
        {
            let ctl = gtk4::EventControllerMotion::new();
            ctl.set_propagation_phase(gtk4::PropagationPhase::Capture);
            let weak_pool = Rc::downgrade(self);
            let weak_surface = Rc::downgrade(&surface);
            ctl.connect_motion(move |c, x, y| {
                let (Some(pool), Some(surface)) = (weak_pool.upgrade(), weak_surface.upgrade())
                else {
                    return;
                };
                let f = surface.frame();
                let (gx, gy) = (x + f.x, y + f.y);
                pool.last_pointer.set((gx, gy));
                pool.dispatch(OverlayEvent::Motion {
                    x: gx,
                    y: gy,
                    state: c.current_event_state(),
                });
            });
            window.add_controller(ctl);
        }

        // Buttons
        {
            let click = gtk4::GestureClick::new();
            click.set_button(0);
            click.set_propagation_phase(gtk4::PropagationPhase::Capture);
            let weak_pool = Rc::downgrade(self);
            let weak_surface = Rc::downgrade(&surface);
            click.connect_pressed(move |g, n_press, x, y| {
                let (Some(pool), Some(surface)) = (weak_pool.upgrade(), weak_surface.upgrade())
                else {
                    return;
                };
                let f = surface.frame();
                pool.last_pointer.set((x + f.x, y + f.y));
                pool.dispatch(OverlayEvent::Press {
                    button: g.current_button(),
                    x: x + f.x,
                    y: y + f.y,
                    n_press,
                    state: g.current_event_state(),
                });
            });
            let weak_pool = Rc::downgrade(self);
            let weak_surface = Rc::downgrade(&surface);
            click.connect_released(move |g, _n, x, y| {
                let (Some(pool), Some(surface)) = (weak_pool.upgrade(), weak_surface.upgrade())
                else {
                    return;
                };
                let f = surface.frame();
                pool.dispatch(OverlayEvent::Release {
                    button: g.current_button(),
                    x: x + f.x,
                    y: y + f.y,
                    state: g.current_event_state(),
                });
            });
            window.add_controller(click);
        }

        // Keyboard
        {
            let key = gtk4::EventControllerKey::new();
            key.set_propagation_phase(gtk4::PropagationPhase::Capture);
            let weak_pool = Rc::downgrade(self);
            key.connect_key_pressed(move |_c, keyval, _code, state| {
                let Some(pool) = weak_pool.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if pool.dispatch(OverlayEvent::Key {
                    key: keyval,
                    state,
                    pressed: true,
                }) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            let weak_pool = Rc::downgrade(self);
            key.connect_key_released(move |_c, keyval, _code, state| {
                if let Some(pool) = weak_pool.upgrade() {
                    pool.dispatch(OverlayEvent::Key {
                        key: keyval,
                        state,
                        pressed: false,
                    });
                }
            });
            window.add_controller(key);
        }

        // Scroll (loupe zoom, tolerance, ...)
        {
            let scroll = gtk4::EventControllerScroll::new(
                gtk4::EventControllerScrollFlags::BOTH_AXES
                    | gtk4::EventControllerScrollFlags::DISCRETE,
            );
            scroll.set_propagation_phase(gtk4::PropagationPhase::Capture);
            let weak_pool = Rc::downgrade(self);
            scroll.connect_scroll(move |c, dx, dy| {
                let Some(pool) = weak_pool.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let (px, py) = pool.last_pointer.get();
                if pool.dispatch(OverlayEvent::Scroll {
                    x: px,
                    y: py,
                    dx,
                    dy,
                    state: c.current_event_state(),
                }) {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            window.add_controller(scroll);
        }

        // Closing a pooled window (e.g. Alt+F4) cancels the session instead of destroying it.
        {
            let weak_pool = Rc::downgrade(self);
            window.connect_close_request(move |w| {
                w.set_visible(false);
                if let Some(pool) = weak_pool.upgrade() {
                    pool.dispatch(OverlayEvent::Key {
                        key: gdk::Key::Escape,
                        state: gdk::ModifierType::empty(),
                        pressed: true,
                    });
                }
                glib::Propagation::Stop
            });
        }

        self.surfaces.borrow_mut().push(surface.clone());
        surface
    }
}
