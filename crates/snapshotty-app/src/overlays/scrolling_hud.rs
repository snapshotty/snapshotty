//! Scrolling Capture HUD: a panel next to the selected viewport with the stitched height, a live
//! preview and Manual / Auto-Scroll controls wired to `snapshotty_scroll::ScrollingCaptureStitcher`.
//!
//! The panel lives in a transparent, click-through stage window (like the recording controls) so
//! the app can put it where it wants on Wayland: outside the captured area, which keeps it out of
//! every frame. When there is no room outside (a full-screen capture) it stays inside and hides
//! itself for the moment a frame is taken.

use super::common::{dimension_label, pill_button, rgba_to_texture};
use super::recording_hud::find_outside_pill_origin;
use super::{CaptureMeta, CompletionIntent, OverlayCoordinator};
use crate::design_system::apply_surface_input_region;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_core::Rect;
use snapshotty_scroll::{
    AutoScrollStitchAction, ScrollingCaptureAutoScrollPolicy, ScrollingCaptureStitcher,
    StitchOutcome, StitchUpdate,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

const PANEL_WIDTH: i32 = 300;
const PREVIEW_HEIGHT: i32 = 120;
const MANUAL_INTERVAL: Duration = Duration::from_millis(300);
const MAX_OUTPUT_HEIGHT: u32 = 32_768;
/// Steps without any movement after which the end of the page is assumed, even when the stitcher
/// never flags the boundary itself.
const END_OF_PAGE_NO_MOVEMENT: u32 =
    ScrollingCaptureAutoScrollPolicy::NO_MOVEMENT_FINISH_THRESHOLD + 5;

/// Learns how many pixels one unit of scroll input moves the content, so Auto Scroll takes steps
/// of the planned size whatever the toolkit or compositor does with wheel units.
#[derive(Debug, Clone)]
pub struct ScrollGain {
    pixels_per_unit: f64,
}

impl ScrollGain {
    const MIN_UNITS: f64 = 8.0;
    const MAX_UNITS: f64 = 4_000.0;

    pub fn new() -> Self {
        Self {
            pixels_per_unit: 1.0,
        }
    }

    /// Scroll input to send for a step of `target_pixels`.
    pub fn units_for(&self, target_pixels: f64) -> f64 {
        (target_pixels / self.pixels_per_unit).clamp(Self::MIN_UNITS, Self::MAX_UNITS)
    }

    /// Records that `units` of input moved the content by `moved_pixels`.
    pub fn observe(&mut self, units: f64, moved_pixels: u32) {
        if units > 0.0 && moved_pixels > 0 {
            let measured = f64::from(moved_pixels) / units;
            self.pixels_per_unit = (0.5 * self.pixels_per_unit + 0.5 * measured).clamp(0.05, 50.0);
        }
    }
}

impl Default for ScrollGain {
    fn default() -> Self {
        Self::new()
    }
}

/// What Auto Scroll does after a frame was captured and stitched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoStep {
    Continue {
        retry: bool,
    },
    /// The end of the page was reached.
    Finish,
    Stop(&'static str),
}

/// Counters carried between Auto Scroll steps.
#[derive(Debug, Default, Clone)]
pub struct AutoProgress {
    pub no_movement: u32,
    pub capture_failures: u32,
}

/// Decides the next Auto Scroll action from the outcome of the last step. `update` is `None` when
/// the frame could not be captured or stitched at all.
pub fn decide_next_step(update: Option<&StitchUpdate>, progress: &mut AutoProgress) -> AutoStep {
    let Some(update) = update else {
        progress.capture_failures += 1;
        return match ScrollingCaptureAutoScrollPolicy::action_for_missing_stitch_update(
            progress.capture_failures,
        ) {
            AutoScrollStitchAction::StopScrolling => {
                AutoStep::Stop("Auto Scroll stopped: the screen could not be captured.")
            }
            _ => AutoStep::Continue { retry: true },
        };
    };
    progress.capture_failures = 0;
    match update.outcome {
        StitchOutcome::Appended(_) | StitchOutcome::Initialized => progress.no_movement = 0,
        StitchOutcome::IgnoredNoMovement { .. } => progress.no_movement += 1,
        _ => {}
    }
    if progress.no_movement >= END_OF_PAGE_NO_MOVEMENT {
        return AutoStep::Finish;
    }
    match ScrollingCaptureAutoScrollPolicy::stitch_action(update, progress.no_movement) {
        AutoScrollStitchAction::KeepScrolling => AutoStep::Continue { retry: false },
        AutoScrollStitchAction::RetryStep | AutoScrollStitchAction::RetryCommit => {
            AutoStep::Continue { retry: true }
        }
        AutoScrollStitchAction::StopScrolling => AutoStep::Stop(
            "Auto Scroll stopped: the page did not line up between steps. Scroll by hand, or select a calmer area.",
        ),
        AutoScrollStitchAction::FinishCapture => AutoStep::Finish,
    }
}

pub struct ScrollingCaptureHud {
    coord: Rc<OverlayCoordinator>,
    rect: Rect,
    stage: gtk4::Window,
    panel: gtk4::Box,
    /// The panel sits inside the captured area and must hide while a frame is taken.
    overlaps: bool,
    stitcher: RefCell<ScrollingCaptureStitcher>,
    gain: RefCell<ScrollGain>,
    /// Physical pixels per logical point, learnt from the first frame.
    pixels_per_point: Cell<f64>,
    frames: Cell<u32>,
    last_error: RefCell<Option<String>>,
    capturing: Cell<bool>,
    auto_scroll: Cell<bool>,
    auto_running: Cell<bool>,
    closed: Cell<bool>,
    height_label: gtk4::Label,
    preview_pic: gtk4::Picture,
    auto_btn: gtk4::Button,
}

impl ScrollingCaptureHud {
    pub fn start(coord: &Rc<OverlayCoordinator>, rect: Rect) -> Rc<Self> {
        let rect = rect.standardized();
        let panel = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        panel.add_css_class("snapshotty-panel");
        panel.set_size_request(PANEL_WIDTH, -1);
        for set in [
            gtk4::Widget::set_margin_top,
            gtk4::Widget::set_margin_bottom,
            gtk4::Widget::set_margin_start,
            gtk4::Widget::set_margin_end,
        ] {
            set(panel.upcast_ref(), 0);
        }
        let inner = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
        inner.set_margin_top(12);
        inner.set_margin_bottom(12);
        inner.set_margin_start(12);
        inner.set_margin_end(12);
        panel.append(&inner);

        let header = gtk4::Label::new(Some(&format!(
            "Scrolling Region · {}",
            dimension_label(rect)
        )));
        header.add_css_class("snapshotty-title");
        header.set_xalign(0.0);

        let height_label = gtk4::Label::new(Some("Scroll the content to capture it"));
        height_label.add_css_class("snapshotty-muted");
        height_label.set_xalign(0.0);
        height_label.set_wrap(true);

        let preview_pic = gtk4::Picture::new();
        preview_pic.set_can_shrink(true);
        preview_pic.set_content_fit(gtk4::ContentFit::Contain);
        preview_pic.set_size_request(PANEL_WIDTH - 24, PREVIEW_HEIGHT);

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let auto_btn = pill_button("Auto Scroll", false);
        let done_btn = pill_button("Done & Save", true);
        let cancel_btn = pill_button("Cancel", false);
        actions.append(&auto_btn);
        actions.append(&cancel_btn);
        actions.append(&done_btn);

        inner.append(&header);
        if coord.ctx.prefs().capture.scrolling_show_hints {
            let hint = gtk4::Label::new(Some(
                "Scroll the content with the mouse wheel over the area, or press Auto Scroll. \
                 Press Done & Save when you reach the end.",
            ));
            hint.add_css_class("snapshotty-muted");
            hint.set_xalign(0.0);
            hint.set_wrap(true);
            inner.append(&hint);
        }
        inner.append(&height_label);
        inner.append(&preview_pic);
        inner.append(&actions);

        let mon = coord.pointer_monitor();
        let work_h = (mon.frame.height - 48.0).max(480.0);
        let viewport = Rect::new(mon.frame.x, mon.frame.y, mon.frame.width, work_h);
        let (_, panel_w, _, _) = panel.measure(gtk4::Orientation::Horizontal, -1);
        let (_, panel_h, _, _) = panel.measure(gtk4::Orientation::Vertical, PANEL_WIDTH);
        let (pw, ph) = (
            f64::from(panel_w.max(PANEL_WIDTH)),
            f64::from(panel_h.max(200)),
        );
        let (origin, overlaps) = match find_outside_pill_origin(rect, viewport, pw, ph) {
            Some(o) => (o, false),
            // No room outside (a full-screen selection): sit in the top-left corner of the area.
            None => (
                (
                    (rect.x - viewport.x + 12.0).max(0.0),
                    (rect.y - viewport.y + 12.0).max(0.0),
                ),
                true,
            ),
        };

        let stage = gtk4::Window::builder()
            .application(&coord.app)
            .title("Snapshotty Scrolling Capture")
            .decorated(false)
            .default_width(mon.frame.width.max(640.0) as i32)
            .default_height(work_h as i32)
            .build();
        stage.add_css_class("snapshotty-transparent");
        stage.maximize();
        let overlay = gtk4::Overlay::new();
        let backdrop = gtk4::DrawingArea::new();
        backdrop.set_hexpand(true);
        backdrop.set_vexpand(true);
        backdrop.set_can_target(false);
        overlay.set_child(Some(&backdrop));
        let fixed = gtk4::Fixed::new();
        fixed.put(&panel, origin.0, origin.1);
        overlay.add_overlay(&fixed);
        stage.set_child(Some(&overlay));

        let hud = Rc::new(Self {
            coord: coord.clone(),
            rect,
            stage: stage.clone(),
            panel: panel.clone(),
            overlaps,
            stitcher: RefCell::new(ScrollingCaptureStitcher::new()),
            gain: RefCell::new(ScrollGain::new()),
            pixels_per_point: Cell::new(1.0),
            frames: Cell::new(0),
            last_error: RefCell::new(None),
            capturing: Cell::new(false),
            auto_scroll: Cell::new(false),
            auto_running: Cell::new(false),
            closed: Cell::new(false),
            height_label,
            preview_pic,
            auto_btn: auto_btn.clone(),
        });

        coord.display.show_recording_mask(rect, false);

        {
            let h = hud.clone();
            auto_btn.connect_clicked(move |_| h.toggle_auto());
        }
        {
            let h = hud.clone();
            done_btn.connect_clicked(move |_| h.finish(true));
        }
        {
            let h = hud.clone();
            cancel_btn.connect_clicked(move |_| h.finish(false));
        }
        {
            let h = hud.clone();
            stage.connect_close_request(move |_| {
                if !h.closed.get() {
                    h.finish(false);
                }
                glib::Propagation::Proceed
            });
        }
        {
            let h = hud.clone();
            stage.connect_map(move |_| h.sync_input_region());
        }

        // Manual mode: take a frame every so often, but never while one is still being taken.
        {
            let h = hud.clone();
            glib::timeout_add_local(MANUAL_INTERVAL, move || {
                if h.closed.get() {
                    return glib::ControlFlow::Break;
                }
                h.sync_input_region();
                if !h.auto_scroll.get() && !h.auto_running.get() && !h.capturing.get() {
                    let h2 = h.clone();
                    glib::spawn_future_local(async move {
                        h2.capture_and_stitch().await;
                    });
                }
                glib::ControlFlow::Continue
            });
        }

        coord.retain_window(&stage);
        stage.present();
        hud
    }

    /// Only the panel takes input; the rest of the stage lets clicks and wheel events through.
    fn sync_input_region(&self) {
        if let Some(b) = self
            .panel
            .compute_bounds(self.stage.upcast_ref::<gtk4::Widget>())
        {
            let r = Rect::new(
                f64::from(b.x()),
                f64::from(b.y()),
                f64::from(b.width()),
                f64::from(b.height()),
            );
            apply_surface_input_region(&self.stage, &[r]);
        }
    }

    fn toggle_auto(self: &Rc<Self>) {
        let next = !self.auto_scroll.get();
        self.auto_scroll.set(next);
        self.auto_btn
            .set_label(if next { "Pause Auto" } else { "Auto Scroll" });
        if next && !self.auto_running.get() {
            let h = self.clone();
            glib::spawn_future_local(async move { h.auto_scroll_loop().await });
        }
    }

    fn stop_auto(&self, message: Option<&str>) {
        self.auto_scroll.set(false);
        self.auto_btn.set_label("Auto Scroll");
        if let Some(msg) = message {
            self.height_label.set_text(msg);
        }
    }

    /// Takes one frame of the area and stitches it. Returns `None` when the frame could not be
    /// captured or stitched. Never runs twice at once.
    async fn capture_and_stitch(self: &Rc<Self>) -> Option<StitchUpdate> {
        if self.capturing.replace(true) || self.closed.get() {
            return None;
        }
        if self.overlaps {
            self.panel.set_opacity(0.0);
            // Let the compositor draw a frame without the panel before capturing.
            glib::timeout_future(Duration::from_millis(90)).await;
        }
        let display = self.coord.display.clone();
        let rect = self.rect;
        let captured = gtk4::gio::spawn_blocking(move || display.capture_area(rect, false)).await;
        if self.overlaps {
            self.panel.set_opacity(1.0);
        }
        self.capturing.set(false);
        if self.closed.get() {
            return None;
        }
        let frame = match captured {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => {
                self.report_capture_error(err.to_string());
                return None;
            }
            Err(_) => {
                self.report_capture_error("the capture thread stopped".into());
                return None;
            }
        };
        *self.last_error.borrow_mut() = None;
        if self.frames.get() == 0 && self.rect.width > 0.0 {
            self.pixels_per_point
                .set((f64::from(frame.width()) / self.rect.width).max(1.0));
        }
        let (update, preview) = {
            let mut st = self.stitcher.borrow_mut();
            let update = st.append(&frame, MAX_OUTPUT_HEIGHT, None, false, false, false)?;
            (update.clone(), st.preview_image(640, 400))
        };
        if update.accepted_frame_count > self.frames.get() {
            self.frames.set(update.accepted_frame_count);
        }
        self.height_label.set_text(&format!(
            "Stitched height: {} px · {} frame(s)",
            update.output_height,
            update.accepted_frame_count.max(1)
        ));
        if let Some(preview) = preview {
            self.preview_pic
                .set_paintable(Some(&rgba_to_texture(&preview)));
        }
        Some(update)
    }

    fn report_capture_error(&self, message: String) {
        self.height_label
            .set_text(&format!("Could not capture the screen: {message}"));
        *self.last_error.borrow_mut() = Some(message);
    }

    /// Closed loop: scroll one planned step, let the content settle, capture, stitch, and decide
    /// from the result. One step at a time, so captures never overlap and frames arrive in order.
    async fn auto_scroll_loop(self: Rc<Self>) {
        if self.auto_running.replace(true) {
            return;
        }
        let mut progress = AutoProgress::default();
        let mut retry = false;
        // A frame at the starting position anchors the first step.
        if self.frames.get() == 0 {
            self.capture_and_stitch().await;
        }
        while self.auto_scroll.get() && !self.closed.get() {
            let plan = ScrollingCaptureAutoScrollPolicy::step_plan(self.rect.height, retry);
            let target_pixels = plan.posted_distance_points * self.pixels_per_point.get();
            let units = self.gain.borrow().units_for(target_pixels);

            let display = self.coord.display.clone();
            let rect = self.rect;
            let scrolled = gtk4::gio::spawn_blocking(move || display.scroll_at(rect, units)).await;
            match scrolled {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    self.stop_auto(Some(&format!(
                        "Auto Scroll cannot send scroll input: {err}. Scroll by hand instead."
                    )));
                    break;
                }
                Err(_) => break,
            }
            glib::timeout_future(Duration::from_millis(plan.settle_ms)).await;
            if !self.auto_scroll.get() || self.closed.get() {
                break;
            }

            let update = self.capture_and_stitch().await;
            if let Some(StitchUpdate {
                outcome: StitchOutcome::Appended(moved),
                ..
            }) = &update
            {
                self.gain.borrow_mut().observe(units, *moved);
            }
            match decide_next_step(update.as_ref(), &mut progress) {
                AutoStep::Continue { retry: r } => retry = r,
                AutoStep::Finish => {
                    self.auto_running.set(false);
                    self.finish(true);
                    return;
                }
                AutoStep::Stop(message) => {
                    self.stop_auto(Some(message));
                    break;
                }
            }
        }
        self.auto_running.set(false);
    }

    pub fn finish(&self, save: bool) {
        if self.closed.replace(true) {
            return;
        }
        self.auto_scroll.set(false);
        self.coord.display.hide_recording_mask();
        self.stage.close();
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
        if save {
            // Say what actually went wrong instead of calling it a cancellation.
            let reason = self.last_error.borrow().clone();
            self.coord.show_toast(
                "Nothing was captured",
                Some(&reason.unwrap_or_else(|| {
                    "No frame could be read from the selected area.".to_string()
                })),
                true,
            );
        } else {
            self.coord
                .show_toast("Scrolling capture cancelled", None, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    /// A tall page of pseudo-random texture, so every window of it is unique.
    fn page(width: u32, height: u32) -> RgbaImage {
        let mut seed = 0x2545_f491_u32;
        let mut img = RgbaImage::new(width, height);
        for px in img.pixels_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let v = (seed & 0xff) as u8;
            *px = Rgba([v, v.wrapping_mul(3), v.wrapping_add(80), 255]);
        }
        img
    }

    fn window(page: &RgbaImage, top: u32, height: u32) -> RgbaImage {
        image::imageops::crop_imm(page, 0, top, page.width(), height).to_image()
    }

    #[test]
    fn scroll_gain_converges_on_the_real_pixels_per_unit() {
        let mut gain = ScrollGain::new();
        // The content moves 2.5 px per unit of input.
        for _ in 0..8 {
            let units = gain.units_for(100.0);
            gain.observe(units, (units * 2.5).round() as u32);
        }
        let units = gain.units_for(100.0);
        assert!((units - 40.0).abs() < 4.0, "asked for {units} units");
        // A step that did not move anything teaches nothing.
        let before = gain.units_for(100.0);
        gain.observe(before, 0);
        assert_eq!(gain.units_for(100.0), before);
    }

    #[test]
    fn auto_scroll_follows_a_page_and_stops_at_its_end() {
        let page = page(220, 900);
        let view = 300;
        let mut stitcher = ScrollingCaptureStitcher::new();
        let mut progress = AutoProgress::default();
        let mut top = 0;
        stitcher.start(&window(&page, 0, view)).unwrap();

        let mut steps = 0;
        let outcome = loop {
            steps += 1;
            assert!(steps < 60, "never finished");
            top = (top + 100).min(page.height() - view);
            let update = stitcher
                .append(&window(&page, top, view), 32_768, None, false, false, false)
                .unwrap();
            match decide_next_step(Some(&update), &mut progress) {
                AutoStep::Continue { .. } => {}
                other => break other,
            }
        };
        assert_eq!(
            outcome,
            AutoStep::Finish,
            "the end of the page ends the capture"
        );
        let merged = stitcher.merged_image().unwrap();
        assert_eq!(merged.height(), 900, "every row of the page was captured");
    }

    #[test]
    fn a_screen_that_cannot_be_captured_stops_auto_scroll_after_a_few_tries() {
        let mut progress = AutoProgress::default();
        assert_eq!(
            decide_next_step(None, &mut progress),
            AutoStep::Continue { retry: true }
        );
        assert_eq!(
            decide_next_step(None, &mut progress),
            AutoStep::Continue { retry: true }
        );
        assert!(matches!(
            decide_next_step(None, &mut progress),
            AutoStep::Stop(_)
        ));
    }
}
