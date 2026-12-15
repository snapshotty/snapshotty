//! Capture overlays: pooled fullscreen selection windows, capture tools, HUDs and toasts.
//!
//! [`OverlayCoordinator`] is the single entry point used by `main.rs`; every `handle_*` method
//! must be called on the GTK main thread.

pub mod area_capture;
pub mod common;
pub mod pool;
pub mod recording_hud;
pub mod scrolling_hud;
pub mod tools_hud;

pub use area_capture::{AreaOptions, AreaPurpose, AreaResult, ToolbarAction};
pub use common::{DesktopSnapshot, HudLayer, OverlayMonitor};
pub use pool::{OverlayEvent, OverlayHandler, OverlayPool, OverlaySurface};
pub use recording_hud::{RecordingHud, RecordingTarget};
pub use scrolling_hud::ScrollingCaptureHud;

use crate::automation_capture::PendingAutomationCapture;
use crate::backend::{DisplayBackend, ScreenRecordingManager, SystemClipboard};
use crate::state::{AppAction, AppContext, RecordingStartMode};
use anyhow::{Context, Result, anyhow};
use common::{after_ms, list_monitors, monitor_index_at, run_blocking};
use gtk4::glib;
use gtk4::prelude::*;
use image::{DynamicImage, RgbaImage};
use snapshotty_automations::PostCaptureRouting;
use snapshotty_config::ImageFormatOption;
use snapshotty_core::{
    CaptureKind, CaptureNamingContext, CaptureOutputNaming, Rect, SnapshottyPaths,
};
use snapshotty_db::CaptureHistoryType;
use snapshotty_media::{ImageEncoder, ImageEncoderSupport};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use uuid::Uuid;

/// What should happen to a finished screenshot.
#[derive(Debug, Clone)]
pub enum CompletionIntent {
    /// Follow `prefs.capture.after_capture.screenshot` (save / quick access / copy / annotate).
    AfterCapture,
    Copy,
    Save,
    Upload,
    Pin,
    Annotate,
    Automation(Uuid),
}

/// Naming metadata for a captured image.
#[derive(Debug, Clone, Default)]
pub struct CaptureMeta {
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    /// Keep the alpha channel (forces PNG when the configured format cannot store alpha).
    pub needs_alpha: bool,
}

/// Result of persisting a screenshot.
#[derive(Debug, Clone)]
pub struct SavedCapture {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub record_id: Option<Uuid>,
}

fn extension_for(format: ImageFormatOption) -> &'static str {
    match format {
        ImageFormatOption::Png => "png",
        ImageFormatOption::Jpeg => "jpg",
        ImageFormatOption::Webp => "webp",
        ImageFormatOption::Heic => "heic",
        ImageFormatOption::Avif => "avif",
    }
}

/// Encodes `img` with the configured template/format into the export directory (`to_export`) or the
/// staging `Captures` directory, records history and generates a 208 px thumbnail.
pub fn save_screenshot_image(
    ctx: &AppContext,
    img: &RgbaImage,
    meta: &CaptureMeta,
    to_export: bool,
) -> Result<SavedCapture> {
    let prefs = ctx.prefs();
    let mut format = prefs.capture.screenshot_format;
    if !ImageEncoderSupport::can_encode(format)
        || (meta.needs_alpha && !ImageEncoderSupport::supports_alpha(format))
    {
        format = ImageFormatOption::Png;
    }
    let dir = if to_export {
        let configured = prefs.general.export_location.trim();
        if configured.is_empty() {
            ctx.paths.default_export_dir()
        } else {
            PathBuf::from(configured)
        }
    } else {
        ctx.paths.captures_dir()
    };
    SnapshottyPaths::ensure_dir(&dir)
        .with_context(|| format!("Cannot create {}", dir.display()))?;
    let naming = CaptureNamingContext {
        kind: Some(CaptureKind::Screenshot),
        app_name: meta.app_name.clone(),
        window_title: meta.window_title.clone(),
        timestamp: None,
    };
    let stem =
        CaptureOutputNaming::render_relative_stem(&prefs.capture.screenshot_template, &naming);
    let path = CaptureOutputNaming::make_unique_file_path(&dir, &stem, extension_for(format));
    let dynamic = DynamicImage::ImageRgba8(img.clone());
    ImageEncoder::encode_to_file(&dynamic, &path, format, 0.92, 1.0, false)
        .map_err(|e| anyhow!("Failed to encode screenshot: {e}"))?;

    let mut record_id = None;
    match ctx.history_store.add_capture(
        &path,
        CaptureHistoryType::Screenshot,
        Some(img.width()),
        Some(img.height()),
        None,
    ) {
        Ok(record) => {
            record_id = Some(record.id);
            let _ =
                ctx.thumbnails
                    .generate_from_image(record.id, &dynamic, Some(&ctx.history_store));
        }
        Err(err) => tracing::warn!("history record failed: {err}"),
    }
    Ok(SavedCapture {
        path,
        width: img.width(),
        height: img.height(),
        record_id,
    })
}

struct CompletionOutcome {
    title: String,
    body: Option<String>,
}

/// Finishes an automation-started screenshot: saves the capture and hands it to the waiting run,
/// which executes the automation's steps. Returns the error to show, if any (steps report their own
/// progress through notifications).
fn complete_automation_screenshot(
    ctx: &Arc<AppContext>,
    img: &RgbaImage,
    meta: &CaptureMeta,
    pending: PendingAutomationCapture,
) -> Result<Option<String>> {
    let saved = match save_screenshot_image(ctx, img, meta, pending.save_to_export) {
        Ok(saved) => saved,
        Err(err) => {
            pending.abandon();
            return Err(err);
        }
    };
    ctx.play_sound("camera");
    let PostCaptureRouting::Automation { run_id } = pending.routing else {
        pending.abandon();
        return Ok(None);
    };
    Ok(pending
        .runner
        .complete(run_id, std::slice::from_ref(&saved.path))
        .map(|res| res.report())
        .filter(|report| report.is_error)
        .map(|report| report.message))
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("capture")
        .to_string()
}

fn perform_completion(
    ctx: &Arc<AppContext>,
    img: &RgbaImage,
    meta: &CaptureMeta,
    intent: &CompletionIntent,
) -> Result<CompletionOutcome> {
    let prefs = ctx.prefs();
    match intent {
        CompletionIntent::AfterCapture => {
            let a = prefs.capture.after_capture.screenshot.clone();
            let saved = save_screenshot_image(ctx, img, meta, a.save)?;
            ctx.play_sound("camera");
            if a.copy_file
                && let Err(err) = SystemClipboard::copy_captured_image(
                    ctx,
                    &saved.path,
                    prefs.capture.clipboard_content,
                )
            {
                tracing::warn!("clipboard copy failed: {err}");
            }
            if a.open_annotate {
                ctx.dispatch(AppAction::OpenAnnotate {
                    path: Some(saved.path.clone()),
                    quick_access_id: None,
                });
            }
            ctx.dispatch(AppAction::PostCaptureCompleted {
                path: saved.path.clone(),
                is_video: false,
                is_gif: false,
                pin_to_screen: false,
                skip_quick_access: !a.quick_access || a.open_annotate,
            });
            let mut parts = Vec::new();
            if a.copy_file {
                parts.push("Copied");
            }
            if a.save {
                parts.push("Saved");
            }
            Ok(CompletionOutcome {
                title: if parts.is_empty() {
                    "Screenshot captured".to_string()
                } else {
                    format!("Screenshot {}", parts.join(" & ").to_lowercase())
                },
                body: Some(file_label(&saved.path)),
            })
        }
        CompletionIntent::Copy => {
            let saved = save_screenshot_image(ctx, img, meta, false)?;
            ctx.play_sound("camera");
            SystemClipboard::copy_captured_image(
                ctx,
                &saved.path,
                prefs.capture.clipboard_content,
            )?;
            Ok(CompletionOutcome {
                title: "Copied to clipboard".to_string(),
                body: Some(format!("{} × {}", saved.width, saved.height)),
            })
        }
        CompletionIntent::Save => {
            let saved = save_screenshot_image(ctx, img, meta, true)?;
            ctx.play_sound("camera");
            ctx.dispatch(AppAction::PostCaptureCompleted {
                path: saved.path.clone(),
                is_video: false,
                is_gif: false,
                pin_to_screen: false,
                skip_quick_access: false,
            });
            if prefs.quick_access.open_in_finder_after_save {
                AppContext::reveal_in_file_manager(&saved.path);
            }
            Ok(CompletionOutcome {
                title: "Screenshot saved".to_string(),
                body: Some(file_label(&saved.path)),
            })
        }
        CompletionIntent::Upload => {
            let saved = save_screenshot_image(ctx, img, meta, false)?;
            ctx.play_sound("camera");
            let result = crate::history::upload_file_with_configured_provider(ctx, &saved.path)?;
            Ok(CompletionOutcome {
                title: "Uploaded — link copied".to_string(),
                body: Some(result.public_url),
            })
        }
        CompletionIntent::Pin => {
            let saved = save_screenshot_image(ctx, img, meta, false)?;
            ctx.play_sound("camera");
            ctx.dispatch(AppAction::PostCaptureCompleted {
                path: saved.path.clone(),
                is_video: false,
                is_gif: false,
                pin_to_screen: true,
                skip_quick_access: true,
            });
            Ok(CompletionOutcome {
                title: "Pinned to screen".to_string(),
                body: Some(file_label(&saved.path)),
            })
        }
        CompletionIntent::Annotate => {
            let saved = save_screenshot_image(ctx, img, meta, false)?;
            ctx.play_sound("camera");
            ctx.dispatch(AppAction::OpenAnnotate {
                path: Some(saved.path.clone()),
                quick_access_id: None,
            });
            Ok(CompletionOutcome {
                title: "Opening annotation editor".to_string(),
                body: Some(file_label(&saved.path)),
            })
        }
        CompletionIntent::Automation(id) => {
            let saved = save_screenshot_image(ctx, img, meta, false)?;
            ctx.play_sound("camera");
            ctx.dispatch(AppAction::RunAutomation {
                ref_str: id.to_string(),
                files: vec![saved.path.clone()],
                external: false,
            });
            Ok(CompletionOutcome {
                title: "Running automation".to_string(),
                body: Some(file_label(&saved.path)),
            })
        }
    }
}

/// Central coordinator for all capture overlays and HUDs.
pub struct OverlayCoordinator {
    pub app: gtk4::Application,
    pub ctx: Arc<AppContext>,
    pub display: Arc<DisplayBackend>,
    pub recorder: Arc<ScreenRecordingManager>,
    pub pool: Rc<OverlayPool>,
    weak_self: Weak<OverlayCoordinator>,
    toast: tools_hud::ToastHost,
    recording_hud: RefCell<Option<Rc<RecordingHud>>>,
    scroll_hud: RefCell<Option<Rc<ScrollingCaptureHud>>>,
    cheat_sheet: RefCell<Option<Rc<tools_hud::ShortcutCheatSheet>>>,
    picker: RefCell<Option<Rc<tools_hud::AutomationPickerHud>>>,
    color_result: RefCell<Option<Rc<tools_hud::ColorResultWindow>>>,
    transient_windows: RefCell<Vec<gtk4::Window>>,
    icons_hidden: Cell<bool>,
}

impl OverlayCoordinator {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        display: Arc<DisplayBackend>,
        recorder: Arc<ScreenRecordingManager>,
    ) -> Rc<Self> {
        let pool = OverlayPool::new(app);
        let coord = Rc::new_cyclic(|weak| Self {
            app: app.clone(),
            ctx,
            display,
            recorder,
            pool: pool.clone(),
            weak_self: weak.clone(),
            toast: tools_hud::ToastHost::new(app),
            recording_hud: RefCell::new(None),
            scroll_hud: RefCell::new(None),
            cheat_sheet: RefCell::new(None),
            picker: RefCell::new(None),
            color_result: RefCell::new(None),
            transient_windows: RefCell::new(Vec::new()),
            icons_hidden: Cell::new(false),
        });
        *coord.recording_hud.borrow_mut() = Some(RecordingHud::new(Rc::downgrade(&coord)));
        // Pre-create the pooled overlay windows so the first capture opens instantly.
        let monitor_count = list_monitors(&coord.display).len();
        let warm_pool = pool.clone();
        glib::idle_add_local_once(move || warm_pool.prewarm(monitor_count.max(1)));
        coord
    }

    pub fn weak(&self) -> Weak<OverlayCoordinator> {
        self.weak_self.clone()
    }

    pub fn recording_hud(&self) -> Rc<RecordingHud> {
        self.recording_hud
            .borrow()
            .clone()
            .expect("recording HUD is created in OverlayCoordinator::new")
    }

    pub fn monitors(&self) -> Vec<OverlayMonitor> {
        list_monitors(&self.display)
    }

    /// Monitor under the pointer (or the first monitor when the pointer is unknown).
    pub fn pointer_monitor(&self) -> OverlayMonitor {
        let monitors = self.monitors();
        let idx = match self.display.get_pointer() {
            Some((x, y, _)) => monitor_index_at(&monitors, f64::from(x), f64::from(y)),
            None => 0,
        };
        monitors[idx.min(monitors.len() - 1)].clone()
    }

    /// Keeps a window alive until it is closed.
    pub fn retain_window(&self, window: &gtk4::Window) {
        self.transient_windows.borrow_mut().push(window.clone());
        let weak = self.weak_self.clone();
        let w = window.clone();
        window.connect_close_request(move |_| {
            if let Some(c) = weak.upgrade() {
                c.transient_windows.borrow_mut().retain(|x| x != &w);
            }
            glib::Propagation::Proceed
        });
    }

    // ------------------------------------------------------------------------------------------
    // Session bookkeeping
    // ------------------------------------------------------------------------------------------

    /// Marks a capture session as active; returns `false` when another one is already running.
    pub(crate) fn begin_session(&self) -> bool {
        if self
            .ctx
            .is_capturing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        if self.ctx.prefs().capture.hide_desktop_icons && !self.icons_hidden.get() {
            self.display.set_desktop_icons_visible(false);
            self.icons_hidden.set(true);
        }
        true
    }

    pub(crate) fn end_session(&self) {
        self.pool.dismiss();
        if self.icons_hidden.replace(false) {
            self.display.set_desktop_icons_visible(true);
        }
        self.ctx.is_capturing.store(false, Ordering::SeqCst);
    }

    // ------------------------------------------------------------------------------------------
    // Public handlers
    // ------------------------------------------------------------------------------------------

    pub fn handle_capture_area(
        self: &Rc<Self>,
        initial_window_mode: bool,
        inline_annotate: bool,
        delayed: bool,
        via_toolbar: bool,
    ) {
        area_capture::AreaCaptureSession::start(
            self,
            AreaOptions {
                purpose: AreaPurpose::Screenshot,
                initial_window_mode,
                inline_annotate,
                delayed,
                via_toolbar,
            },
        );
    }

    pub fn handle_capture_fullscreen(self: &Rc<Self>, delayed: bool) {
        if !self.begin_session() {
            return;
        }
        let monitor = self.pointer_monitor();
        let rect = monitor.frame;
        let this = self.clone();
        let proceed = move |ok: bool| {
            if !ok {
                this.end_session();
                this.abandon_automation_capture();
                return;
            }
            let include_cursor = this.ctx.prefs().capture.screenshot_show_cursor;
            let display = this.display.clone();
            let this2 = this.clone();
            run_blocking(
                move || display.capture_area(rect, include_cursor),
                move |result| {
                    this2.end_session();
                    match result {
                        Ok(img) => this2.complete_screenshot(
                            img,
                            CaptureMeta::default(),
                            CompletionIntent::AfterCapture,
                        ),
                        Err(err) => {
                            this2.abandon_automation_capture();
                            this2.show_toast("Capture failed", Some(&err.to_string()), true)
                        }
                    }
                },
            );
        };
        if delayed {
            let seconds = self
                .ctx
                .prefs()
                .capture
                .delayed_capture_seconds
                .clamp(1, 30);
            tools_hud::CountdownHud::start(self, seconds, Box::new(proceed));
        } else {
            proceed(true);
        }
    }

    pub fn handle_capture_repeat(self: &Rc<Self>) {
        let prefs = self.ctx.prefs();
        let Some(rect) = prefs.capture.screenshot_last_area_rect else {
            self.show_toast(
                "No previous area",
                Some("Select an area first — it will be remembered."),
                false,
            );
            self.handle_capture_area(false, false, false, false);
            return;
        };
        if !self.begin_session() {
            return;
        }
        let display = self.display.clone();
        let include_cursor = prefs.capture.screenshot_show_cursor;
        let this = self.clone();
        run_blocking(
            move || display.capture_area(rect, include_cursor),
            move |result| {
                this.end_session();
                match result {
                    Ok(img) => this.complete_screenshot(
                        img,
                        CaptureMeta::default(),
                        CompletionIntent::AfterCapture,
                    ),
                    Err(err) => {
                        this.abandon_automation_capture();
                        this.show_toast("Capture failed", Some(&err.to_string()), true)
                    }
                }
            },
        );
    }

    pub fn handle_capture_active_window(self: &Rc<Self>) {
        if !self.begin_session() {
            return;
        }
        let display = self.display.clone();
        let shadow = self.ctx.prefs().capture.include_window_shadow;
        let this = self.clone();
        run_blocking(
            move || {
                let win = display
                    .active_window()
                    .ok_or_else(|| anyhow!("No active window was found"))?;
                display.capture_window(win.id, shadow)
            },
            move |result| {
                this.end_session();
                match result {
                    Ok((win, img)) => this.complete_screenshot(
                        img,
                        CaptureMeta {
                            app_name: Some(win.app.name.clone()),
                            window_title: win.title.clone(),
                            needs_alpha: shadow,
                        },
                        CompletionIntent::AfterCapture,
                    ),
                    Err(err) => {
                        this.abandon_automation_capture();
                        this.show_toast("Window capture failed", Some(&err.to_string()), true)
                    }
                }
            },
        );
    }

    pub fn handle_capture_scrolling(self: &Rc<Self>) {
        area_capture::AreaCaptureSession::start(
            self,
            AreaOptions {
                purpose: AreaPurpose::Scrolling,
                initial_window_mode: false,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            },
        );
    }

    pub fn handle_capture_ocr(self: &Rc<Self>, translate: bool) {
        area_capture::AreaCaptureSession::start(
            self,
            AreaOptions {
                purpose: AreaPurpose::Ocr { translate },
                initial_window_mode: false,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            },
        );
    }

    pub fn handle_capture_smart_element(self: &Rc<Self>) {
        tools_hud::SmartElementSession::start(self);
    }

    pub fn handle_capture_cutout(self: &Rc<Self>) {
        area_capture::AreaCaptureSession::start(
            self,
            AreaOptions {
                purpose: AreaPurpose::Cutout,
                initial_window_mode: true,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            },
        );
    }

    pub fn handle_pick_color(self: &Rc<Self>) {
        tools_hud::ColorPickerSession::start(self);
    }

    pub fn handle_measure_screen(self: &Rc<Self>) {
        tools_hud::RulerSession::start(self);
    }

    pub fn handle_start_recording_ui(self: &Rc<Self>, mode: RecordingStartMode) {
        if self.ctx.is_recording.load(Ordering::SeqCst) {
            self.show_toast(
                "Recording in progress",
                Some("Stop the current recording first."),
                false,
            );
            return;
        }
        let hud = self.recording_hud();
        if hud.is_pre_toolbar_open() {
            hud.dismiss_pre_toolbar();
        }
        match mode {
            RecordingStartMode::Screen => {
                let mon = self.pointer_monitor();
                let infos = self.display.list_displays();
                let display_id = infos
                    .iter()
                    .find(|d| {
                        (d.frame.x - mon.frame.x).abs() < 1.5
                            && (d.frame.y - mon.frame.y).abs() < 1.5
                    })
                    .map(|d| d.id);
                hud.show_pre_toolbar(RecordingTarget {
                    rect: mon.frame,
                    display_id,
                    window: None,
                    gif: false,
                });
            }
            RecordingStartMode::Area | RecordingStartMode::Window => {
                area_capture::AreaCaptureSession::start(
                    self,
                    AreaOptions {
                        purpose: AreaPurpose::Recording { gif: false },
                        initial_window_mode: matches!(mode, RecordingStartMode::Window),
                        inline_annotate: false,
                        delayed: false,
                        via_toolbar: false,
                    },
                );
            }
        }
    }

    pub fn handle_toggle_recording_pen(self: &Rc<Self>) {
        self.recording_hud().toggle_pen();
    }

    pub fn handle_toggle_shortcut_overlay(self: &Rc<Self>) {
        let existing = self.cheat_sheet.borrow().clone();
        if let Some(sheet) = existing
            && sheet.is_open()
        {
            sheet.close();
            *self.cheat_sheet.borrow_mut() = None;
            return;
        }
        let sheet = tools_hud::ShortcutCheatSheet::open(self);
        *self.cheat_sheet.borrow_mut() = Some(sheet);
    }

    pub fn show_toast(self: &Rc<Self>, title: &str, body: Option<&str>, is_error: bool) {
        let monitor = self.pointer_monitor();
        self.toast.show(&monitor, title, body, is_error);
    }

    pub fn prompt_automation_picker(self: &Rc<Self>, files: Vec<PathBuf>) {
        let hud = tools_hud::AutomationPickerHud::open(self, files);
        *self.picker.borrow_mut() = Some(hud);
    }

    // ------------------------------------------------------------------------------------------
    // Internal pipeline used by the modules
    // ------------------------------------------------------------------------------------------

    pub(crate) fn set_scroll_hud(&self, hud: Option<Rc<ScrollingCaptureHud>>) {
        *self.scroll_hud.borrow_mut() = hud;
    }

    pub(crate) fn set_color_result(&self, win: Option<Rc<tools_hud::ColorResultWindow>>) {
        *self.color_result.borrow_mut() = win;
    }

    /// Persists/dispatches a captured image according to `intent` on a worker thread and shows a toast.
    pub fn complete_screenshot(
        self: &Rc<Self>,
        img: RgbaImage,
        meta: CaptureMeta,
        intent: CompletionIntent,
    ) {
        let ctx = self.ctx.clone();
        let this = self.clone();
        // A capture started by an automation belongs to that run, whatever the toolbar offered.
        if let Some(pending) = self.ctx.automation_capture.take_for(false) {
            run_blocking(
                move || {
                    complete_automation_screenshot(&ctx, &img, &meta, pending)
                        .map_err(|e| e.to_string())
                },
                move |result| match result {
                    Ok(None) => {}
                    Ok(Some(message)) => {
                        this.show_toast("Automation stopped", Some(&message), true);
                    }
                    Err(err) => {
                        this.ctx.play_sound("failed");
                        this.show_toast("Capture failed", Some(&err), true);
                    }
                },
            );
            return;
        }
        run_blocking(
            move || perform_completion(&ctx, &img, &meta, &intent).map_err(|e| e.to_string()),
            move |result| match result {
                Ok(outcome) => this.show_toast(&outcome.title, outcome.body.as_deref(), false),
                Err(err) => {
                    this.ctx.play_sound("failed");
                    this.show_toast("Capture failed", Some(&err), true)
                }
            },
        );
    }

    /// Resolves the pixels for a finished area selection (annotated image, frozen crop, or a live
    /// capture after the overlay hid) and hands them to `done` on the main thread.
    pub(crate) fn resolve_area_pixels(
        self: &Rc<Self>,
        result: &AreaResult,
        done: Box<dyn FnOnce(Option<RgbaImage>)>,
    ) {
        if let Some(img) = &result.annotated {
            done(Some(img.clone()));
            return;
        }
        let prefs = self.ctx.prefs();
        let snapshot_mode = result.purpose != AreaPurpose::Screenshot || prefs.capture.freeze_area;
        if snapshot_mode
            && !result.delayed
            && let Some(snap) = &result.snapshot
        {
            done(snap.crop(result.rect));
            return;
        }
        let display = self.display.clone();
        let rect: Rect = result.rect;
        let include_cursor = prefs.capture.screenshot_show_cursor;
        let shadow = prefs.capture.include_window_shadow;
        let window_id = if result.window_untouched {
            result.window.as_ref().map(|w| w.id)
        } else {
            None
        };
        let fallback = result.snapshot.clone();
        let this = self.clone();
        after_ms(if result.delayed { 40 } else { 170 }, move || {
            let _ = &this;
            run_blocking(
                move || -> Result<RgbaImage> {
                    if let Some(id) = window_id
                        && let Ok((_, img)) = display.capture_window(id, shadow)
                    {
                        return Ok(img);
                    }
                    display.capture_area(rect, include_cursor)
                },
                move |res| match res {
                    Ok(img) => done(Some(img)),
                    Err(_) => done(fallback.as_ref().and_then(|s| s.crop(rect))),
                },
            );
        });
    }

    /// Routes a finished area selection to the right consumer.
    pub(crate) fn on_area_finished(self: &Rc<Self>, result: AreaResult) {
        self.end_session();
        let meta = CaptureMeta {
            app_name: result.window.as_ref().map(|w| w.app.name.clone()),
            window_title: result.window.as_ref().and_then(|w| w.title.clone()),
            needs_alpha: false,
        };
        // Remember the last area for "Capture Previous Area" or area recording.
        if matches!(result.purpose, AreaPurpose::Screenshot) && result.window.is_none() {
            let r = result.rect;
            self.ctx
                .update_preferences(|p| p.capture.screenshot_last_area_rect = Some(r));
        } else if matches!(result.purpose, AreaPurpose::Recording { .. }) && result.window.is_none()
        {
            let r = result.rect;
            self.ctx
                .update_preferences(|p| p.recording.recording_last_area_rect = Some(r));
        }

        // Toolbar actions that redirect to another mode take precedence over the opening purpose.
        let action = result.action.clone();
        match (&result.purpose, &action) {
            (AreaPurpose::Scrolling, _) | (_, ToolbarAction::Scroll) => {
                let hud = ScrollingCaptureHud::start(self, result.rect);
                self.set_scroll_hud(Some(hud));
                return;
            }
            (AreaPurpose::Recording { .. }, _)
            | (_, ToolbarAction::Record)
            | (_, ToolbarAction::Gif) => {
                // A screenshot automation that the user turned into a recording has no capture to
                // wait for; a recording automation keeps its run until the recording ends.
                if !matches!(result.purpose, AreaPurpose::Recording { .. }) {
                    self.abandon_automation_capture();
                }
                let gif = matches!(action, ToolbarAction::Gif)
                    || matches!(result.purpose, AreaPurpose::Recording { gif: true });
                let display_id = {
                    let monitors = self.monitors();
                    let infos = self.display.list_displays();
                    let idx = common::monitor_index_for_rect(&monitors, result.rect);
                    monitors
                        .get(idx)
                        .and_then(|m| {
                            infos.iter().find(|d| {
                                (d.frame.x - m.frame.x).abs() < 1.5
                                    && (d.frame.y - m.frame.y).abs() < 1.5
                            })
                        })
                        .map(|d| d.id)
                };
                self.recording_hud().show_pre_toolbar(RecordingTarget {
                    rect: result.rect,
                    display_id,
                    window: if result.window_untouched {
                        result.window.clone()
                    } else {
                        None
                    },
                    gif,
                });
                return;
            }
            _ => {}
        }

        let this = self.clone();
        let delayed = result.delayed && matches!(result.purpose, AreaPurpose::Screenshot);
        let proceed = move |ok: bool| {
            if !ok {
                return;
            }
            let this_inner = this.clone();
            let result_for_pixels = result.clone();
            this.resolve_area_pixels(
                &result_for_pixels,
                Box::new(move |img| {
                    let this = this_inner;
                    let Some(img) = img else {
                        this.abandon_automation_capture();
                        this.show_toast(
                            "Capture failed",
                            Some("Could not read the selected pixels."),
                            true,
                        );
                        return;
                    };
                    match (&result.purpose, &action) {
                        (AreaPurpose::Ocr { translate }, _) => {
                            this.abandon_automation_capture();
                            tools_hud::run_ocr(&this, img, *translate)
                        }
                        (_, ToolbarAction::Ocr) => {
                            this.abandon_automation_capture();
                            tools_hud::run_ocr(&this, img, false)
                        }
                        (AreaPurpose::Cutout, _) => {
                            this.abandon_automation_capture();
                            tools_hud::run_cutout(&this, img, meta)
                        }
                        (_, ToolbarAction::Screenshot) => {
                            this.complete_screenshot(img, meta, CompletionIntent::AfterCapture)
                        }
                        (_, ToolbarAction::Copy) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Copy)
                        }
                        (_, ToolbarAction::Save) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Save)
                        }
                        (_, ToolbarAction::Upload) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Upload)
                        }
                        (_, ToolbarAction::Pin) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Pin)
                        }
                        (_, ToolbarAction::Annotate) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Annotate)
                        }
                        (_, ToolbarAction::Automation(id)) => {
                            this.complete_screenshot(img, meta, CompletionIntent::Automation(*id))
                        }
                        (_, ToolbarAction::Record | ToolbarAction::Gif | ToolbarAction::Scroll) => {
                        }
                    }
                }),
            );
        };
        if delayed {
            self.run_countdown(Box::new(proceed));
        } else {
            proceed(true);
        }
    }

    /// Called by selection sessions that were cancelled.
    pub(crate) fn on_area_cancelled(self: &Rc<Self>) {
        self.end_session();
        self.abandon_automation_capture();
    }

    /// Dismisses any active capture overlay or pre-recording toolbar cleanly.
    pub fn cancel_active_overlays(self: &Rc<Self>) {
        self.end_session();
        self.recording_hud().dismiss_pre_toolbar();
        self.abandon_automation_capture();
    }

    /// Ends the automation run that started the current capture because the capture was cancelled
    /// or failed. A recording that is already running keeps its run.
    pub(crate) fn abandon_automation_capture(&self) {
        self.ctx
            .automation_capture
            .abandon_unless_recording_active(self.ctx.is_recording.load(Ordering::SeqCst));
    }

    /// Runs `delayed` captures: shows the countdown HUD, then invokes `proceed(true)` or `(false)`.
    pub(crate) fn run_countdown(self: &Rc<Self>, proceed: Box<dyn FnOnce(bool)>) {
        let seconds = self
            .ctx
            .prefs()
            .capture
            .delayed_capture_seconds
            .clamp(1, 30);
        tools_hud::CountdownHud::start(self, seconds, proceed);
    }
}
