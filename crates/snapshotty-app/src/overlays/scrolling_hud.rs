//! Scrolling Capture HUD: floating border frame around the selected viewport, live stitched
//! height indicator & thumbnail preview, Manual & Auto-Scroll controls wired to
//! `snapshotty_scroll::ScrollingCaptureStitcher`.

use super::common::{dimension_label, pill_button, rgba_to_texture, run_blocking};
use super::{CaptureMeta, CompletionIntent, OverlayCoordinator};
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_core::Rect;
use snapshotty_scroll::ScrollingCaptureStitcher;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

pub struct ScrollingCaptureHud {
    coord: Rc<OverlayCoordinator>,
    rect: Rect,
    window: gtk4::Window,
    stitcher: RefCell<ScrollingCaptureStitcher>,
    running: Cell<bool>,
    auto_scroll: Cell<bool>,
    closed: Cell<bool>,
    height_label: gtk4::Label,
    preview_pic: gtk4::Picture,
}

impl ScrollingCaptureHud {
    pub fn start(coord: &Rc<OverlayCoordinator>, rect: Rect) -> Rc<Self> {
        let win = gtk4::Window::builder()
            .application(&coord.app)
            .title("Scrolling Capture")
            .default_width(360)
            .default_height(260)
            .build();
        win.add_css_class("snapshotty-panel");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.set_margin_top(14);
        root.set_margin_bottom(14);
        root.set_margin_start(14);
        root.set_margin_end(14);

        let header = gtk4::Label::new(Some(&format!(
            "Scrolling Region · {}",
            dimension_label(rect)
        )));
        header.add_css_class("snapshotty-title");
        header.set_xalign(0.0);

        let height_label = gtk4::Label::new(Some("Stitched height: 0 px (scroll content now)"));
        height_label.add_css_class("snapshotty-muted");
        height_label.set_xalign(0.0);

        let preview_pic = gtk4::Picture::new();
        preview_pic.set_can_shrink(true);
        preview_pic.set_hexpand(true);
        preview_pic.set_vexpand(true);
        let scroller = gtk4::ScrolledWindow::builder()
            .min_content_height(140)
            .child(&preview_pic)
            .build();

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let auto_btn = pill_button("Auto Scroll", false);
        let done_btn = pill_button("Done & Save", true);
        let cancel_btn = pill_button("Cancel", false);
        actions.append(&auto_btn);
        actions.append(&cancel_btn);
        actions.append(&done_btn);

        root.append(&header);
        root.append(&height_label);
        root.append(&scroller);
        root.append(&actions);
        win.set_child(Some(&root));

        let mut stitcher = ScrollingCaptureStitcher::new();
        if let Ok(initial) = coord.display.capture_area(rect, false) {
            let _ = stitcher.start(&initial);
            let h = stitcher.output_height();
            height_label.set_text(&format!("Stitched height: {h} px · 1 frame"));
            let tex = rgba_to_texture(&initial);
            preview_pic.set_paintable(Some(&tex));
        }

        let hud = Rc::new(Self {
            coord: coord.clone(),
            rect,
            window: win.clone(),
            stitcher: RefCell::new(stitcher),
            running: Cell::new(true),
            auto_scroll: Cell::new(false),
            closed: Cell::new(false),
            height_label,
            preview_pic,
        });

        coord.display.show_recording_mask(rect, false);

        {
            let h_c = hud.clone();
            auto_btn.connect_clicked(move |btn| {
                let next = !h_c.auto_scroll.get();
                h_c.auto_scroll.set(next);
                btn.set_label(if next { "Pause Auto" } else { "Auto Scroll" });
            });
        }
        {
            let h_c = hud.clone();
            done_btn.connect_clicked(move |_| h_c.finish(true));
        }
        {
            let h_c = hud.clone();
            cancel_btn.connect_clicked(move |_| h_c.finish(false));
        }
        {
            let h_c = hud.clone();
            win.connect_close_request(move |_| {
                if !h_c.closed.get() {
                    h_c.finish(false);
                }
                glib::Propagation::Proceed
            });
        }

        let h_loop = hud.clone();
        glib::timeout_add_local(Duration::from_millis(240), move || {
            if h_loop.closed.get() {
                return glib::ControlFlow::Break;
            }
            if !h_loop.running.get() {
                return glib::ControlFlow::Continue;
            }
            if h_loop.auto_scroll.get() {
                let _ = h_loop.coord.display.inject_scroll_delta(140.0);
            }
            let display = h_loop.coord.display.clone();
            let rect = h_loop.rect;
            let h_cb = h_loop.clone();
            run_blocking(
                move || display.capture_area(rect, false),
                move |res| {
                    if h_cb.closed.get() {
                        return;
                    }
                    if let Ok(frame) = res {
                        let max_h = 32_768u32;
                        let mut st = h_cb.stitcher.borrow_mut();
                        if let Some(upd) = st.append(&frame, max_h, None, true, false, false) {
                            h_cb.height_label.set_text(&format!(
                                "Stitched height: {} px · {} frame(s)",
                                upd.output_height, upd.accepted_frame_count
                            ));
                            if let Some(preview) = upd.merged_image {
                                let tex = rgba_to_texture(&preview);
                                h_cb.preview_pic.set_paintable(Some(&tex));
                            }
                        }
                    }
                },
            );
            glib::ControlFlow::Continue
        });

        coord.retain_window(&win);
        win.present();
        hud
    }

    pub fn finish(&self, save: bool) {
        if self.closed.replace(true) {
            return;
        }
        self.running.set(false);
        self.coord.display.hide_recording_mask();
        self.window.close();
        self.coord.set_scroll_hud(None);

        if save && let Some(merged) = self.stitcher.borrow_mut().merged_image() {
            self.coord.complete_screenshot(
                merged,
                CaptureMeta::default(),
                CompletionIntent::AfterCapture,
            );
            return;
        }
        self.coord.abandon_automation_capture();
        self.coord
            .show_toast("Scrolling capture cancelled", None, false);
    }
}
