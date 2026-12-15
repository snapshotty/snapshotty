//! Quick Access panel: the stack of post-capture cards (`"Snapshotty Quick Access"`),
//! the collapsed edge handle (`QuickAccessEdgePeekWindow`) and `restore_to_quick_access`.
//!
//! The panel is a single transparent, work-area sized toplevel whose input region is
//! restricted to the visible cards so every click outside a card reaches the desktop.

use super::pin_window::QuickAccessPinManager;
use crate::backend::SystemClipboard;
use crate::design_system::{apply_surface_input_region, attach_file_drag_source};
use crate::history::upload_file_with_configured_provider;
use crate::state::{AppAction, AppContext};
use anyhow::{Context, Result, anyhow};
use cairo;
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use snapshotty_automations::{AutomationFileKind, AutomationTriggerSlot};
use snapshotty_config::{
    ImageFormatOption, ModifierMask, QuickAccessActionKind, QuickAccessActionSlot,
    QuickAccessAnimationStyle, QuickAccessPosition, QuickAccessPreferences,
    QuickAccessTrackpadSwipeMode, ShortcutConfig, normalize_shortcut_key,
};
use snapshotty_core::{CaptureOutputNaming, Rect, SnapshottyPaths};
use snapshotty_db::TempCaptureManager;
use snapshotty_media::{
    GifResizer, ImageEncoderSupport, QuickAccessImageOptimizer, QuickAccessOptimizeFormat,
    QuickAccessOptimizeSettings, QuickAccessOptimizeSourceInfo,
};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

const CARD_WIDTH: f64 = 224.0;
const CARD_HEIGHT: f64 = 150.0;
const MAX_CARDS: usize = 5;
const REVEAL_MS: u32 = 220;
const TICK_MS: u64 = 33;
const SHORTCUT_COALESCE_MS: u128 = 250;
const SWIPE_THRESHOLD: f64 = 70.0;
const PREVIEW_MAX_DIM: u32 = 560;
const PREF_CACHE_MS: u128 = 400;
const OPTIMIZE_ORIGINALS_DIR: &str = ".optimize-originals";

thread_local! {
    static ACTIVE_CONTROLLER: RefCell<Weak<QuickAccessController>> = const { RefCell::new(Weak::new()) };
    static QA_CSS_INSTALLED: Cell<bool> = const { Cell::new(false) };
}

// ---------------------------------------------------------------------------------------------
// Shared helpers (also used by the History panel)
// ---------------------------------------------------------------------------------------------

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1000.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else if b < KB * KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else {
        format!("{:.2} GB", b / (KB * KB * KB))
    }
}

/// Returns `(is_video, is_gif)` for a media path based on its extension.
pub(crate) fn classify_media(path: &Path) -> (bool, bool) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "gif" => (false, true),
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => (true, false),
        _ => (false, false),
    }
}

/// Decodes the first video frame through `ffmpeg` (used for video card thumbnails).
pub(crate) fn video_first_frame(path: &Path) -> Option<image::DynamicImage> {
    let bin = if Path::new("/usr/bin/ffmpeg").is_file() {
        "/usr/bin/ffmpeg"
    } else {
        "ffmpeg"
    };
    for seek in ["0.4", "0"] {
        let output = Command::new(bin)
            .args(["-v", "error", "-ss", seek, "-i"])
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale='min(640,iw)':-2",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "-",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if output.status.success()
            && !output.stdout.is_empty()
            && let Ok(img) = image::load_from_memory(&output.stdout)
        {
            return Some(img);
        }
    }
    None
}

/// Decoded preview payload produced on a worker thread.
pub(crate) struct PreviewPayload {
    pub rgba: image::RgbaImage,
    pub orig_width: u32,
    pub orig_height: u32,
}

/// Decodes a bounded-size preview of an image/GIF/video (blocking; call off the main thread).
pub(crate) fn decode_preview(path: &Path, is_video: bool) -> Option<PreviewPayload> {
    let decoded = if is_video {
        video_first_frame(path)?
    } else {
        image::open(path).ok()?
    };
    let (ow, oh) = (decoded.width(), decoded.height());
    let scaled = if ow.max(oh) > PREVIEW_MAX_DIM {
        decoded.thumbnail(PREVIEW_MAX_DIM, PREVIEW_MAX_DIM)
    } else {
        decoded
    };
    Some(PreviewPayload {
        rgba: scaled.to_rgba8(),
        orig_width: ow,
        orig_height: oh,
    })
}

pub(crate) fn rgba_to_texture(img: &image::RgbaImage) -> gdk::Texture {
    let w = img.width().max(1) as i32;
    let h = img.height().max(1) as i32;
    let bytes = glib::Bytes::from(img.as_raw().as_slice());
    gdk::MemoryTexture::new(w, h, gdk::MemoryFormat::R8g8b8a8, &bytes, (w as usize) * 4).upcast()
}

/// Moves a file to the desktop trash, falling back to permanent removal.
pub(crate) fn trash_or_remove(path: &Path) {
    if !path.exists() {
        return;
    }
    let file = gio::File::for_path(path);
    if file.trash(gio::Cancellable::NONE).is_err() {
        let _ = std::fs::remove_file(path);
    }
}

/// Removes a capture file plus its recording metadata sidecar and history rows.
pub(crate) fn delete_capture_everywhere(ctx: &AppContext, path: &Path) {
    if TempCaptureManager::is_temp_file(path, &ctx.paths) {
        if TempCaptureManager::delete_temp_file(path, &ctx.paths).is_err() {
            trash_or_remove(path);
        }
    } else {
        trash_or_remove(path);
        let _ = snapshotty_db::RecordingMetadataStore::delete(path, &ctx.paths);
    }
    let _ = ctx.history_store.remove_by_file_path(path);
}

/// Keeps history rows and thumbnails coherent after a capture file changed or moved.
pub(crate) fn sync_history_after_change(ctx: &AppContext, old: &Path, new: &Path) {
    if old != new {
        let _ = ctx.history_store.update_file_path_by_old_path(old, new);
    }
    let _ = ctx
        .history_store
        .mark_file_changed(new, Some(&ctx.thumbnails));
}

pub(crate) fn toast(ctx: &AppContext, title: &str, body: Option<String>, is_error: bool) {
    ctx.dispatch(AppAction::ShowToast {
        title: title.to_string(),
        body,
        is_error,
    });
}

fn monitor_size() -> (f64, f64) {
    if let Some(display) = gdk::Display::default()
        && let Some(obj) = display.monitors().item(0)
        && let Ok(mon) = obj.downcast::<gdk::Monitor>()
    {
        let g = mon.geometry();
        if g.width() > 0 && g.height() > 0 {
            return (f64::from(g.width()), f64::from(g.height()));
        }
    }
    (1920.0, 1080.0)
}

/// Creates a borderless transparent work-area sized toplevel used by floating panels.
pub(crate) fn make_overlay_window(app: &gtk4::Application, title: &str) -> gtk4::Window {
    let (mw, mh) = monitor_size();
    let window = gtk4::Window::new();
    window.set_application(Some(app));
    window.set_title(Some(title));
    window.set_decorated(false);
    window.add_css_class("snapshotty-transparent");
    window.set_default_size(mw as i32, (mh as i32 - 32).max(400));
    window.maximize();
    window
}

pub(crate) fn key_name_for(keyval: gdk::Key) -> Option<String> {
    if let Some(c) = keyval.to_unicode()
        && !c.is_control()
        && c != ' '
    {
        return Some(c.to_uppercase().collect::<String>());
    }
    keyval.name().map(|n| n.to_string())
}

fn modifiers_from_state(state: gdk::ModifierType) -> ModifierMask {
    let mut mask = ModifierMask::NONE;
    if state.contains(gdk::ModifierType::CONTROL_MASK) {
        mask |= ModifierMask::CONTROL;
    }
    if state.contains(gdk::ModifierType::ALT_MASK) {
        mask |= ModifierMask::ALT;
    }
    if state.contains(gdk::ModifierType::SHIFT_MASK) {
        mask |= ModifierMask::SHIFT;
    }
    if state.contains(gdk::ModifierType::SUPER_MASK) {
        mask |= ModifierMask::SUPER;
    }
    mask
}

fn shortcut_matches(cfg: &ShortcutConfig, keyval: gdk::Key, state: gdk::ModifierType) -> bool {
    let Some(name) = key_name_for(keyval) else {
        return false;
    };
    if normalize_shortcut_key(&name).is_none() {
        return false;
    }
    cfg.matches(&name, modifiers_from_state(state))
}

const QA_CSS: &str = r#"
.snapshotty-qa-badge {
    background-color: rgba(10, 12, 18, 0.64);
    color: #FFFFFF;
    border-radius: 8px;
    padding: 2px 7px;
    font-size: 11px;
    font-weight: 600;
}
.snapshotty-qa-badge-accent { background-color: rgba(79, 70, 229, 0.90); }
.snapshotty-qa-thumb { background-color: rgba(20, 22, 30, 0.55); }
.snapshotty-qa-card { border-radius: 14px; border: 1px solid rgba(255, 255, 255, 0.18); }
.snapshotty-qa-card.snapshotty-qa-editing { border: 2px solid #6366F1; }
button.snapshotty-qa-pill {
    border-radius: 999px;
    padding: 4px 14px;
    min-height: 24px;
    background-image: none;
    background-color: rgba(12, 14, 20, 0.66);
    border: 1px solid rgba(255, 255, 255, 0.28);
    color: #FFFFFF;
    font-weight: 600;
}
button.snapshotty-qa-pill:hover { background-color: rgba(79, 70, 229, 0.88); }
button.snapshotty-qa-link {
    border-radius: 8px;
    padding: 1px 8px;
    min-height: 18px;
    background-image: none;
    background-color: rgba(79, 70, 229, 0.90);
    border: none;
    color: #FFFFFF;
    font-size: 11px;
    font-weight: 600;
}
"#;

fn install_qa_css() {
    if QA_CSS_INSTALLED.with(Cell::get) {
        return;
    }
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(QA_CSS);
    gtk4::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    QA_CSS_INSTALLED.with(|c| c.set(true));
}

fn action_icon(kind: QuickAccessActionKind) -> &'static str {
    match kind {
        QuickAccessActionKind::Copy => "edit-copy-symbolic",
        QuickAccessActionKind::SaveOrOpen => "folder-symbolic",
        QuickAccessActionKind::Dismiss => "window-close-symbolic",
        QuickAccessActionKind::Delete => "user-trash-symbolic",
        QuickAccessActionKind::Edit => "document-edit-symbolic",
        QuickAccessActionKind::UploadToCloud => "send-to-symbolic",
        QuickAccessActionKind::PinToScreen => "view-pin-symbolic",
        QuickAccessActionKind::Optimize => "emblem-photos-symbolic",
        QuickAccessActionKind::CollapseToEdge => "go-down-symbolic",
    }
}

fn action_short_label(kind: QuickAccessActionKind, saved: bool) -> &'static str {
    match kind {
        QuickAccessActionKind::Copy => "Copy",
        QuickAccessActionKind::SaveOrOpen => {
            if saved {
                "Show"
            } else {
                "Save"
            }
        }
        QuickAccessActionKind::Dismiss => "Close",
        QuickAccessActionKind::Delete => "Delete",
        QuickAccessActionKind::Edit => "Edit",
        QuickAccessActionKind::UploadToCloud => "Upload",
        QuickAccessActionKind::PinToScreen => "Pin",
        QuickAccessActionKind::Optimize => "Optimize",
        QuickAccessActionKind::CollapseToEdge => "Collapse",
    }
}

// ---------------------------------------------------------------------------------------------
// Optimize (resize / re-encode with originals preserved under Captures/.optimize-originals/)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OptimizeBackup {
    backup_path: PathBuf,
    original_path: PathBuf,
}

#[derive(Debug, Clone)]
struct OptimizeRequest {
    scale_percent: f32,
    /// `None` keeps the source format.
    format: Option<ImageFormatOption>,
    quality: f32,
    max_kb: Option<u64>,
}

struct OptimizeOutcome {
    new_path: PathBuf,
    old_bytes: u64,
    new_bytes: u64,
    backup: OptimizeBackup,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

fn run_optimize(
    paths: &SnapshottyPaths,
    id: Uuid,
    path: &Path,
    existing_backup: Option<OptimizeBackup>,
    is_gif: bool,
    req: &OptimizeRequest,
) -> Result<OptimizeOutcome> {
    if !path.exists() {
        return Err(anyhow!("File no longer exists: {}", path.display()));
    }
    let old_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);

    let backup = match existing_backup {
        Some(b) if b.backup_path.exists() => b,
        _ => {
            let dir = paths
                .captures_dir()
                .join(OPTIMIZE_ORIGINALS_DIR)
                .join(id.to_string());
            std::fs::create_dir_all(&dir)?;
            let file_name = path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_else(|| "original".into());
            let dest = dir.join(file_name);
            std::fs::copy(path, &dest)
                .with_context(|| format!("Could not back up original to {}", dest.display()))?;
            OptimizeBackup {
                backup_path: dest,
                original_path: path.to_path_buf(),
            }
        }
    };

    if is_gif {
        let img = image::open(path).context("Could not decode GIF")?;
        let factor = f64::from(req.scale_percent.clamp(5.0, 100.0)) / 100.0;
        let nw = ((f64::from(img.width()) * factor).round() as u32).max(1);
        let nh = ((f64::from(img.height()) * factor).round() as u32).max(1);
        if nw == img.width() && nh == img.height() {
            return Err(anyhow!("GIF is already at the requested size"));
        }
        let tmp = path.with_extension(format!("tmp-{}.gif", Uuid::new_v4().simple()));
        GifResizer::resize_gif(path, &tmp, nw, nh, None)
            .map_err(|e| anyhow!("GIF resize failed: {e}"))?;
        std::fs::rename(&tmp, path)?;
        let new_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        return Ok(OptimizeOutcome {
            new_path: path.to_path_buf(),
            old_bytes,
            new_bytes,
            backup,
        });
    }

    let img = image::open(path).with_context(|| format!("Could not decode {}", path.display()))?;
    let src_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let src_format = ImageEncoderSupport::format_from_extension(&src_ext);
    let format = req.format.or(src_format).unwrap_or(ImageFormatOption::Png);
    if !ImageEncoderSupport::can_encode(format) {
        return Err(anyhow!(
            "{} encoding is not available on this system",
            format.raw_value().to_uppercase()
        ));
    }
    let opt_format = match req.format {
        None => QuickAccessOptimizeFormat::Original,
        Some(ImageFormatOption::Png) => QuickAccessOptimizeFormat::Png,
        Some(ImageFormatOption::Jpeg) => QuickAccessOptimizeFormat::Jpeg,
        Some(ImageFormatOption::Webp) => QuickAccessOptimizeFormat::Webp,
        Some(ImageFormatOption::Heic) => QuickAccessOptimizeFormat::Heic,
        Some(ImageFormatOption::Avif) => QuickAccessOptimizeFormat::Avif,
    };
    let scale_pct = req.scale_percent.round().clamp(10.0, 100.0) as u32;
    let scale = (req.scale_percent < 99.5).then_some(req.scale_percent);
    let native_scale = if img.width().max(img.height()) >= 2200 {
        2.0
    } else {
        1.0
    };
    let rendering = QuickAccessImageOptimizer::render_settings(
        &QuickAccessOptimizeSettings {
            scale_percent: scale_pct,
            format: opt_format,
            quality_percent: (req.quality * 100.0).round().clamp(10.0, 100.0) as u32,
            max_file_size: req.max_kb.map(|kb| (kb as usize).saturating_mul(1024)),
        },
        &img,
        QuickAccessOptimizeSourceInfo {
            pixel_width: img.width().max(1),
            pixel_height: img.height().max(1),
            native_scale,
        },
        &src_ext,
    )
    .map_err(|e| anyhow!("Optimization failed: {e}"))?;
    let bytes = rendering.data;
    let new_ext = rendering.file_extension.as_str();
    let same_ext = src_ext == new_ext || (src_ext == "jpeg" && new_ext == "jpg");
    if same_ext && scale.is_none() && (bytes.len() as u64) >= old_bytes {
        return Err(anyhow!(
            "Already optimal; re-encoding would not reduce the size"
        ));
    }
    let new_path = if same_ext {
        path.to_path_buf()
    } else {
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Capture");
        CaptureOutputNaming::make_unique_file_path(dir, Path::new(stem), new_ext)
    };
    write_atomic(&new_path, &bytes)?;
    if new_path != path {
        let _ = std::fs::remove_file(path);
    }
    Ok(OptimizeOutcome {
        new_path,
        old_bytes,
        new_bytes: bytes.len() as u64,
        backup,
    })
}

fn optimize_presets() -> Vec<(&'static str, OptimizeRequest)> {
    vec![
        (
            "preset:web",
            OptimizeRequest {
                scale_percent: 100.0,
                format: Some(ImageFormatOption::Webp),
                quality: 0.80,
                max_kb: None,
            },
        ),
        (
            "preset:small-jpeg",
            OptimizeRequest {
                scale_percent: 100.0,
                format: Some(ImageFormatOption::Jpeg),
                quality: 0.70,
                max_kb: None,
            },
        ),
        (
            "preset:under-500",
            OptimizeRequest {
                scale_percent: 100.0,
                format: Some(ImageFormatOption::Webp),
                quality: 0.92,
                max_kb: Some(500),
            },
        ),
        (
            "preset:under-1mb",
            OptimizeRequest {
                scale_percent: 100.0,
                format: Some(ImageFormatOption::Webp),
                quality: 0.95,
                max_kb: Some(1000),
            },
        ),
        (
            "preset:lossless",
            OptimizeRequest {
                scale_percent: 100.0,
                format: Some(ImageFormatOption::Png),
                quality: 1.0,
                max_kb: None,
            },
        ),
    ]
}

fn preset_label(key: &str) -> &'static str {
    match key {
        "preset:web" => "Web (WebP, 80%)",
        "preset:small-jpeg" => "Small (JPEG, 70%)",
        "preset:under-500" => "Under 500 KB",
        "preset:under-1mb" => "Under 1 MB",
        "preset:lossless" => "Lossless PNG",
        _ => "Preset",
    }
}

fn request_for_key(key: &str) -> Option<OptimizeRequest> {
    if let Some(frac) = key.strip_prefix("dpi:") {
        let f: f32 = frac.parse().ok()?;
        if !(0.05..=1.0).contains(&f) {
            return None;
        }
        return Some(OptimizeRequest {
            scale_percent: f * 100.0,
            format: None,
            quality: 0.85,
            max_kb: None,
        });
    }
    optimize_presets()
        .into_iter()
        .find(|(k, _)| *k == key)
        .map(|(_, r)| r)
}

// ---------------------------------------------------------------------------------------------
// Card model
// ---------------------------------------------------------------------------------------------

struct CardState {
    path: PathBuf,
    is_video: bool,
    is_gif: bool,
    cloud_link: Option<String>,
    editing: bool,
    uploading: bool,
    optimizing: bool,
    hovered: bool,
    menu_open: bool,
    closing: bool,
    remaining: f64,
    total: f64,
    dims: Option<(u32, u32)>,
    backup: Option<OptimizeBackup>,
    scroll_dx: f64,
    scroll_dy: f64,
}

impl CardState {
    fn is_held(&self, collapsed: bool, pause_on_hover: bool) -> bool {
        self.editing
            || self.uploading
            || self.optimizing
            || self.menu_open
            || self.is_gif
            || collapsed
            || (pause_on_hover && self.hovered)
    }
}

struct QuickAccessCard {
    id: Uuid,
    revealer: gtk4::Revealer,
    card: gtk4::Overlay,
    picture: gtk4::Picture,
    info_label: gtk4::Label,
    link_btn: gtk4::Button,
    ring: gtk4::DrawingArea,
    hover_widgets: Vec<gtk4::Widget>,
    save_btn: RefCell<Option<gtk4::Button>>,
    state: Rc<RefCell<CardState>>,
}

impl QuickAccessCard {
    fn set_hover_visuals(&self, on: bool) {
        for w in &self.hover_widgets {
            w.set_opacity(if on { 1.0 } else { 0.0 });
            w.set_can_target(on);
        }
    }

    fn refresh_info(&self) {
        let st = self.state.borrow();
        let size = std::fs::metadata(&st.path).map(|m| m.len()).unwrap_or(0);
        let mut text = String::new();
        if let Some((w, h)) = st.dims {
            text.push_str(&format!("{w}×{h} · "));
        }
        text.push_str(&format_bytes(size));
        if st.uploading {
            text = "Uploading…".to_string();
        } else if st.optimizing {
            text = "Optimizing…".to_string();
        }
        self.info_label.set_text(&text);
        self.card
            .set_tooltip_text(st.path.file_name().and_then(|n| n.to_str()));
    }
}

// ---------------------------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------------------------

/// Owns the Quick Access card stack, auto-dismiss timers, shortcuts and the edge handle.
pub struct QuickAccessController {
    app: gtk4::Application,
    ctx: Arc<AppContext>,
    pin_mgr: Rc<QuickAccessPinManager>,
    window: gtk4::Window,
    stack: gtk4::Box,
    cards: RefCell<Vec<Rc<QuickAccessCard>>>,
    collapsed: Cell<bool>,
    edge_peek: RefCell<Option<Rc<QuickAccessEdgePeekWindow>>>,
    hovered: Cell<Option<Uuid>>,
    last_shortcut: Cell<Option<(QuickAccessActionKind, Instant)>>,
    last_region: RefCell<Vec<(i32, i32, i32, i32)>>,
    tick_source: Cell<Option<glib::SourceId>>,
    tick_count: Cell<u32>,
    last_tick: Cell<Instant>,
    prefs_cache: RefCell<Option<(Instant, QuickAccessPreferences)>>,
}

impl QuickAccessController {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        pin_mgr: Rc<QuickAccessPinManager>,
    ) -> Rc<Self> {
        install_qa_css();

        let window = make_overlay_window(app, "Snapshotty Quick Access");
        let stack = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        stack.set_halign(gtk4::Align::End);
        stack.set_valign(gtk4::Align::End);
        stack.set_margin_top(16);
        stack.set_margin_bottom(16);
        stack.set_margin_start(16);
        stack.set_margin_end(16);
        window.set_child(Some(&stack));

        let this = Rc::new(Self {
            app: app.clone(),
            ctx,
            pin_mgr,
            window,
            stack,
            cards: RefCell::new(Vec::new()),
            collapsed: Cell::new(false),
            edge_peek: RefCell::new(None),
            hovered: Cell::new(None),
            last_shortcut: Cell::new(None),
            last_region: RefCell::new(Vec::new()),
            tick_source: Cell::new(None),
            tick_count: Cell::new(0),
            last_tick: Cell::new(Instant::now()),
            prefs_cache: RefCell::new(None),
        });
        ACTIVE_CONTROLLER.with(|slot| *slot.borrow_mut() = Rc::downgrade(&this));

        // Hover-armed shortcuts + collapse shortcut (capture phase so child buttons never eat them).
        let key = gtk4::EventControllerKey::new();
        key.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let weak = Rc::downgrade(&this);
            key.connect_key_pressed(move |_c, keyval, _code, state| {
                let Some(this) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                this.handle_key(keyval, state)
            });
        }
        this.window.add_controller(key);

        // Closing the toplevel (e.g. compositor close) dismisses every card.
        {
            let weak = Rc::downgrade(&this);
            this.window.connect_close_request(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.dismiss_all();
                }
                glib::Propagation::Stop
            });
        }
        this
    }

    fn qa_prefs(&self) -> QuickAccessPreferences {
        let mut cache = self.prefs_cache.borrow_mut();
        if let Some((at, prefs)) = cache.as_ref()
            && at.elapsed().as_millis() < PREF_CACHE_MS
        {
            return prefs.clone();
        }
        let fresh = self.ctx.prefs().quick_access;
        *cache = Some((Instant::now(), fresh.clone()));
        fresh
    }

    fn find_card(&self, id: Uuid) -> Option<Rc<QuickAccessCard>> {
        self.cards.borrow().iter().find(|c| c.id == id).cloned()
    }

    // --------------------------------------------------------------------- public API

    /// Adds a freshly captured file to the stack and returns its card id.
    pub fn enqueue_capture(self: &Rc<Self>, path: PathBuf, is_video: bool, is_gif: bool) -> Uuid {
        self.enqueue_internal(path, is_video, is_gif, false)
    }

    pub fn set_cloud_link(&self, id: Uuid, link: String) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        {
            let mut st = card.state.borrow_mut();
            st.cloud_link = Some(link);
            st.uploading = false;
            st.remaining = st.total;
        }
        card.link_btn.set_visible(true);
        card.refresh_info();
        card.ring.queue_draw();
    }

    pub fn mark_editing(self: &Rc<Self>, id: Uuid, editing: bool) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        let hide = self.qa_prefs().hide_card_when_window_open;
        {
            let mut st = card.state.borrow_mut();
            st.editing = editing;
            if !editing {
                st.remaining = st.total;
            }
        }
        if editing {
            card.card.add_css_class("snapshotty-qa-editing");
        } else {
            card.card.remove_css_class("snapshotty-qa-editing");
        }
        if hide {
            card.revealer.set_reveal_child(!editing);
        }
        card.ring.queue_draw();
        self.sync_visibility();
    }

    /// Points a card at the file an editor just rewrote and reloads its preview and size line.
    pub fn refresh_card(self: &Rc<Self>, id: Uuid, path: PathBuf) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        card.state.borrow_mut().path = path;
        self.load_preview(&card);
    }

    pub fn toggle_collapse_to_edge(self: &Rc<Self>) {
        if self.collapsed.get() {
            self.expand();
        } else {
            self.collapse();
        }
    }

    pub fn dismiss_all(self: &Rc<Self>) {
        let ids: Vec<Uuid> = self.cards.borrow().iter().map(|c| c.id).collect();
        for id in ids {
            self.remove_card(id);
        }
        self.collapsed.set(false);
        self.sync_visibility();
    }

    /// Number of live cards (used by the edge handle badge).
    pub fn card_count(&self) -> usize {
        self.cards.borrow().len()
    }

    // --------------------------------------------------------------------- stack management

    fn enqueue_internal(
        self: &Rc<Self>,
        path: PathBuf,
        is_video: bool,
        is_gif: bool,
        force: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let prefs = self.qa_prefs();
        if (!prefs.enabled && !force) || !path.exists() {
            return id;
        }

        // Re-capturing / restoring an already visible file replaces the old card.
        let existing: Vec<Uuid> = self
            .cards
            .borrow()
            .iter()
            .filter(|c| c.state.borrow().path == path)
            .map(|c| c.id)
            .collect();
        for old in existing {
            self.remove_card(old);
        }
        while self.cards.borrow().len() >= MAX_CARDS {
            let oldest = self.cards.borrow().first().map(|c| c.id);
            match oldest {
                Some(oid) => self.remove_card(oid),
                None => break,
            }
        }

        if self.collapsed.get() {
            self.expand();
        }
        self.apply_position(prefs.position);

        let card = self.build_card(id, path, is_video, is_gif, &prefs);
        let top_anchored = matches!(
            prefs.position,
            QuickAccessPosition::TopLeading | QuickAccessPosition::TopTrailing
        );
        if top_anchored {
            self.stack.prepend(&card.revealer);
        } else {
            self.stack.append(&card.revealer);
        }
        self.cards.borrow_mut().push(card.clone());
        card.revealer.set_reveal_child(true);

        if prefs.play_sounds {
            self.ctx.play_sound("pop");
        }
        self.sync_visibility();
        self.ensure_ticking();
        id
    }

    fn apply_position(&self, position: QuickAccessPosition) {
        let (h, v) = match position {
            QuickAccessPosition::TopLeading => (gtk4::Align::Start, gtk4::Align::Start),
            QuickAccessPosition::TopTrailing => (gtk4::Align::End, gtk4::Align::Start),
            QuickAccessPosition::BottomLeading => (gtk4::Align::Start, gtk4::Align::End),
            QuickAccessPosition::BottomTrailing => (gtk4::Align::End, gtk4::Align::End),
        };
        self.stack.set_halign(h);
        self.stack.set_valign(v);
    }

    fn remove_card(self: &Rc<Self>, id: Uuid) {
        let card = {
            let mut cards = self.cards.borrow_mut();
            let Some(idx) = cards.iter().position(|c| c.id == id) else {
                return;
            };
            cards.remove(idx)
        };
        card.state.borrow_mut().closing = true;
        if self.hovered.get() == Some(id) {
            self.hovered.set(None);
        }
        card.revealer.set_reveal_child(false);
        let weak = Rc::downgrade(self);
        let revealer = card.revealer.clone();
        glib::timeout_add_local_once(
            Duration::from_millis(u64::from(REVEAL_MS) + 40),
            move || {
                if let Some(parent) = revealer
                    .parent()
                    .and_then(|p| p.downcast::<gtk4::Box>().ok())
                {
                    parent.remove(&revealer);
                }
                if let Some(this) = weak.upgrade() {
                    this.sync_visibility();
                }
            },
        );
        self.sync_visibility();
    }

    fn collapse(self: &Rc<Self>) {
        if self.cards.borrow().is_empty() || self.collapsed.get() {
            return;
        }
        self.collapsed.set(true);
        let position = self.qa_prefs().position;
        let peek = {
            let mut slot = self.edge_peek.borrow_mut();
            slot.get_or_insert_with(|| {
                let weak = Rc::downgrade(self);
                QuickAccessEdgePeekWindow::new(&self.app, position, self.card_count(), move || {
                    if let Some(this) = weak.upgrade() {
                        this.expand();
                    }
                })
            })
            .clone()
        };
        peek.set_position(position);
        peek.set_count(self.card_count());
        self.sync_visibility();
    }

    fn expand(self: &Rc<Self>) {
        if !self.collapsed.get() {
            return;
        }
        self.collapsed.set(false);
        for card in self.cards.borrow().iter() {
            let mut st = card.state.borrow_mut();
            st.remaining = st.total;
        }
        self.sync_visibility();
        self.ensure_ticking();
    }

    fn sync_visibility(self: &Rc<Self>) {
        let any = !self.cards.borrow().is_empty();
        let collapsed = self.collapsed.get();
        if !any {
            self.collapsed.set(false);
            if let Some(peek) = self.edge_peek.borrow().as_ref() {
                peek.hide();
            }
            if self.window.is_visible() {
                self.window.set_visible(false);
            }
            self.last_region.borrow_mut().clear();
            return;
        }
        if collapsed {
            if self.window.is_visible() {
                self.window.set_visible(false);
            }
            if let Some(peek) = self.edge_peek.borrow().as_ref() {
                peek.set_count(self.cards.borrow().len());
                peek.present();
            }
        } else {
            if let Some(peek) = self.edge_peek.borrow().as_ref() {
                peek.hide();
            }
            if !self.window.is_visible() {
                self.window.present();
                self.last_region.borrow_mut().clear();
            }
            let weak = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                if let Some(this) = weak.upgrade() {
                    this.sync_input_region();
                }
            });
        }
    }

    fn sync_input_region(&self) {
        if !self.window.is_visible() {
            return;
        }
        let mut rects: Vec<Rect> = Vec::new();
        let mut key: Vec<(i32, i32, i32, i32)> = Vec::new();
        for card in self.cards.borrow().iter() {
            if !card.revealer.is_child_revealed() && !card.revealer.reveals_child() {
                continue;
            }
            if let Some(b) = card.card.compute_bounds(&self.window)
                && b.width() > 2.0
                && b.height() > 2.0
            {
                let x = b.x().floor() as i32 - 8;
                let y = b.y().floor() as i32 - 8;
                let w = b.width().ceil() as i32 + 16;
                let h = b.height().ceil() as i32 + 16;
                key.push((x, y, w, h));
                rects.push(Rect::new(
                    f64::from(x.max(0)),
                    f64::from(y.max(0)),
                    f64::from(w),
                    f64::from(h),
                ));
            }
        }
        if *self.last_region.borrow() == key {
            return;
        }
        apply_surface_input_region(&self.window, &rects);
        *self.last_region.borrow_mut() = key;
    }

    // --------------------------------------------------------------------- ticking

    fn ensure_ticking(self: &Rc<Self>) {
        if let Some(running) = self.tick_source.take() {
            self.tick_source.set(Some(running));
            return;
        }
        self.last_tick.set(Instant::now());
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(Duration::from_millis(TICK_MS), move || {
            let Some(this) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if this.cards.borrow().is_empty() && !this.window.is_visible() {
                // Returning Break destroys the source; just forget the id.
                let _ = this.tick_source.take().map(std::mem::forget);
                return glib::ControlFlow::Break;
            }
            this.tick();
            glib::ControlFlow::Continue
        });
        self.tick_source.set(Some(source));
    }

    fn tick(self: &Rc<Self>) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick.get())
            .as_secs_f64()
            .min(0.25);
        self.last_tick.set(now);
        let prefs = self.qa_prefs();
        let collapsed = self.collapsed.get();

        let mut expired: Vec<Uuid> = Vec::new();
        for card in self.cards.borrow().iter() {
            let mut st = card.state.borrow_mut();
            if st.closing {
                continue;
            }
            let held = st.is_held(collapsed, prefs.pause_countdown_on_hover);
            let counting = prefs.auto_dismiss && !st.is_gif;
            if counting && !held {
                st.remaining -= dt;
                if st.remaining <= 0.0 {
                    expired.push(card.id);
                }
            }
            drop(st);
            if card.ring.is_visible() != counting {
                card.ring.set_visible(counting);
            }
            if counting {
                card.ring.queue_draw();
            }
        }
        for id in expired {
            self.remove_card(id);
        }

        let n = self.tick_count.get().wrapping_add(1);
        self.tick_count.set(n);
        if n.is_multiple_of(3) {
            self.sync_input_region();
        }
    }

    // --------------------------------------------------------------------- keyboard

    fn handle_key(
        self: &Rc<Self>,
        keyval: gdk::Key,
        state: gdk::ModifierType,
    ) -> glib::Propagation {
        let prefs = self.ctx.prefs();
        let qa = &prefs.quick_access;
        let shortcuts = &prefs.shortcuts;
        let target = self.hovered.get();

        if qa.open_editor_shortcut_enabled
            && let Some(cfg) = qa.open_editor_shortcut.as_ref()
            && shortcut_matches(cfg, keyval, state)
        {
            let id = target.or_else(|| self.cards.borrow().last().map(|c| c.id));
            if let Some(id) = id {
                self.perform_action(id, QuickAccessActionKind::Edit);
                return glib::Propagation::Stop;
            }
        }

        if !shortcuts.enabled || !shortcuts.quick_access_card_actions_enabled {
            return glib::Propagation::Proceed;
        }

        for kind in QuickAccessActionKind::ALL {
            if !shortcuts.is_quick_access_card_enabled(kind) {
                continue;
            }
            let Some(cfg) = shortcuts.quick_access_card_shortcut(kind) else {
                continue;
            };
            if !shortcut_matches(cfg, keyval, state) {
                continue;
            }
            let needs_card = kind != QuickAccessActionKind::CollapseToEdge;
            if needs_card && target.is_none() {
                continue;
            }
            // Coalesce rapid repeats (auto-repeat / double taps) of the same action.
            if let Some((last_kind, at)) = self.last_shortcut.get()
                && last_kind == kind
                && at.elapsed().as_millis() < SHORTCUT_COALESCE_MS
            {
                return glib::Propagation::Stop;
            }
            self.last_shortcut.set(Some((kind, Instant::now())));
            match (kind, target) {
                (QuickAccessActionKind::CollapseToEdge, _) => self.toggle_collapse_to_edge(),
                (_, Some(id)) => self.perform_action(id, kind),
                _ => {}
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    }

    // --------------------------------------------------------------------- card construction

    fn build_card(
        self: &Rc<Self>,
        id: Uuid,
        path: PathBuf,
        is_video: bool,
        is_gif: bool,
        prefs: &QuickAccessPreferences,
    ) -> Rc<QuickAccessCard> {
        let scale = prefs.overlay_scale.clamp(0.6, 1.8);
        let (cw, ch) = ((CARD_WIDTH * scale) as i32, (CARD_HEIGHT * scale) as i32);
        let saved = !TempCaptureManager::is_temp_file(&path, &self.ctx.paths);

        let total = prefs.auto_dismiss_delay.clamp(1.0, 600.0);
        let state = Rc::new(RefCell::new(CardState {
            path: path.clone(),
            is_video,
            is_gif,
            cloud_link: None,
            editing: false,
            uploading: false,
            optimizing: false,
            hovered: false,
            menu_open: false,
            closing: false,
            remaining: total,
            total,
            dims: None,
            backup: None,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        }));

        let overlay = gtk4::Overlay::new();
        overlay.add_css_class("snapshotty-glass-card");
        overlay.add_css_class("snapshotty-qa-card");
        overlay.set_size_request(cw, ch);
        overlay.set_overflow(gtk4::Overflow::Hidden);

        let picture = gtk4::Picture::new();
        picture.add_css_class("snapshotty-qa-thumb");
        picture.set_content_fit(gtk4::ContentFit::Cover);
        picture.set_can_shrink(true);
        picture.set_size_request(cw, ch);
        overlay.set_child(Some(&picture));

        // Bottom row: type badge, info badge, optional cloud link chip.
        let bottom = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bottom.set_valign(gtk4::Align::End);
        bottom.set_halign(gtk4::Align::Fill);
        bottom.set_margin_start(8);
        bottom.set_margin_end(8);
        bottom.set_margin_bottom(8);
        if is_video || is_gif {
            let badge = gtk4::Label::new(Some(if is_gif { "GIF" } else { "VIDEO" }));
            badge.add_css_class("snapshotty-qa-badge");
            badge.add_css_class("snapshotty-qa-badge-accent");
            bottom.append(&badge);
        }
        let info_label = gtk4::Label::new(None);
        info_label.add_css_class("snapshotty-qa-badge");
        bottom.append(&info_label);
        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bottom.append(&spacer);
        let link_btn = gtk4::Button::with_label("Copy Link");
        link_btn.add_css_class("snapshotty-qa-link");
        link_btn.set_visible(false);
        link_btn.set_tooltip_text(Some("Copy the cloud share link"));
        bottom.append(&link_btn);
        overlay.add_overlay(&bottom);
        overlay.set_measure_overlay(&bottom, false);

        // Auto-dismiss ring (top-center).
        let ring = gtk4::DrawingArea::new();
        ring.set_content_width(22);
        ring.set_content_height(22);
        ring.set_halign(gtk4::Align::Center);
        ring.set_valign(gtk4::Align::Start);
        ring.set_margin_top(8);
        ring.set_can_target(false);
        ring.set_visible(prefs.auto_dismiss && !is_gif);
        {
            let st = state.clone();
            let pause_on_hover = prefs.pause_countdown_on_hover;
            ring.set_draw_func(move |_a, cr, w, h| {
                draw_dismiss_ring(cr, f64::from(w), f64::from(h), &st.borrow(), pause_on_hover);
            });
        }
        overlay.add_overlay(&ring);
        overlay.set_measure_overlay(&ring, false);

        // Action slots (2 centered pills + 4 corner circles), shown on hover.
        let mut hover_widgets: Vec<gtk4::Widget> = Vec::new();
        let mut save_btn: Option<gtk4::Button> = None;
        let shortcuts = self.ctx.prefs().shortcuts;

        let center = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        center.set_halign(gtk4::Align::Center);
        center.set_valign(gtk4::Align::Center);
        let mut center_has_children = false;

        for slot in QuickAccessActionSlot::ALL {
            let Some(&kind) = prefs.slot_assignments.get(&slot) else {
                continue;
            };
            if !prefs.enabled_actions.contains(&kind) {
                continue;
            }
            let hint = shortcuts
                .quick_access_card_shortcut(kind)
                .filter(|_| shortcuts.is_quick_access_card_enabled(kind))
                .map(|cfg| format!("  ({})", cfg.display_parts().join("+")))
                .unwrap_or_default();
            let tooltip = format!("{}{}", kind.display_name(), hint);

            match slot {
                QuickAccessActionSlot::CenterTop | QuickAccessActionSlot::CenterBottom => {
                    let btn = gtk4::Button::with_label(action_short_label(kind, saved));
                    btn.add_css_class("snapshotty-qa-pill");
                    btn.set_tooltip_text(Some(&tooltip));
                    btn.set_size_request(104, -1);
                    if kind == QuickAccessActionKind::SaveOrOpen {
                        save_btn = Some(btn.clone());
                    }
                    self.wire_action_button(&btn, id, kind);
                    if slot == QuickAccessActionSlot::CenterTop {
                        center.prepend(&btn);
                    } else {
                        center.append(&btn);
                    }
                    center_has_children = true;
                }
                _ => {
                    let btn = gtk4::Button::from_icon_name(action_icon(kind));
                    btn.add_css_class("snapshotty-circle-overlay");
                    btn.set_tooltip_text(Some(&tooltip));
                    let (ha, va) = match slot {
                        QuickAccessActionSlot::TopLeading => {
                            (gtk4::Align::Start, gtk4::Align::Start)
                        }
                        QuickAccessActionSlot::TopTrailing => {
                            (gtk4::Align::End, gtk4::Align::Start)
                        }
                        QuickAccessActionSlot::BottomLeading => {
                            (gtk4::Align::Start, gtk4::Align::End)
                        }
                        _ => (gtk4::Align::End, gtk4::Align::End),
                    };
                    btn.set_halign(ha);
                    btn.set_valign(va);
                    btn.set_margin_start(8);
                    btn.set_margin_end(8);
                    btn.set_margin_top(8);
                    // Bottom corners sit above the info row.
                    btn.set_margin_bottom(if va == gtk4::Align::End { 34 } else { 8 });
                    self.wire_action_button(&btn, id, kind);
                    overlay.add_overlay(&btn);
                    overlay.set_measure_overlay(&btn, false);
                    hover_widgets.push(btn.upcast());
                }
            }
        }
        if center_has_children {
            overlay.add_overlay(&center);
            overlay.set_measure_overlay(&center, false);
            hover_widgets.push(center.upcast());
        }
        for w in &hover_widgets {
            w.set_opacity(0.0);
            w.set_can_target(false);
        }

        // Revealer provides the slide / fade appearance and smooth stack reflow.
        let revealer = gtk4::Revealer::new();
        let trailing = matches!(
            prefs.position,
            QuickAccessPosition::TopTrailing | QuickAccessPosition::BottomTrailing
        );
        revealer.set_transition_type(match prefs.animation_style {
            QuickAccessAnimationStyle::Slide => {
                if trailing {
                    gtk4::RevealerTransitionType::SlideLeft
                } else {
                    gtk4::RevealerTransitionType::SlideRight
                }
            }
            QuickAccessAnimationStyle::Scale => gtk4::RevealerTransitionType::Crossfade,
        });
        revealer.set_transition_duration(REVEAL_MS);
        revealer.set_reveal_child(false);
        revealer.set_child(Some(&overlay));
        revealer.set_halign(if trailing {
            gtk4::Align::End
        } else {
            gtk4::Align::Start
        });

        let card = Rc::new(QuickAccessCard {
            id,
            revealer,
            card: overlay,
            picture,
            info_label,
            link_btn,
            ring,
            hover_widgets,
            save_btn: RefCell::new(save_btn),
            state,
        });
        card.refresh_info();
        self.wire_card_interactions(&card, prefs);
        self.load_preview(&card);
        card
    }

    fn wire_action_button(
        self: &Rc<Self>,
        btn: &gtk4::Button,
        id: Uuid,
        kind: QuickAccessActionKind,
    ) {
        let weak = Rc::downgrade(self);
        btn.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.perform_action(id, kind);
            }
        });
    }

    fn wire_card_interactions(
        self: &Rc<Self>,
        card: &Rc<QuickAccessCard>,
        prefs: &QuickAccessPreferences,
    ) {
        let id = card.id;

        // Hover arming.
        let motion = gtk4::EventControllerMotion::new();
        {
            let weak = Rc::downgrade(self);
            let wcard = Rc::downgrade(card);
            motion.connect_enter(move |_c, _x, _y| {
                if let (Some(this), Some(card)) = (weak.upgrade(), wcard.upgrade()) {
                    card.state.borrow_mut().hovered = true;
                    this.hovered.set(Some(id));
                    card.set_hover_visuals(true);
                    card.ring.queue_draw();
                }
            });
        }
        {
            let weak = Rc::downgrade(self);
            let wcard = Rc::downgrade(card);
            motion.connect_leave(move |_c| {
                if let (Some(this), Some(card)) = (weak.upgrade(), wcard.upgrade()) {
                    {
                        let mut st = card.state.borrow_mut();
                        st.hovered = false;
                        // Leaving a card re-arms its countdown with a short grace period.
                        st.remaining = st.remaining.max(st.total.min(3.0));
                    }
                    if this.hovered.get() == Some(id) {
                        this.hovered.set(None);
                    }
                    if !card.state.borrow().menu_open {
                        card.set_hover_visuals(false);
                    }
                    card.ring.queue_draw();
                }
            });
        }
        card.card.add_controller(motion);

        // Double-click opens the editor; right-click opens the context menu.
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        {
            let weak = Rc::downgrade(self);
            click.connect_pressed(move |g, n_press, _x, _y| {
                if n_press == 2
                    && let Some(this) = weak.upgrade()
                {
                    g.set_state(gtk4::EventSequenceState::Claimed);
                    this.perform_action(id, QuickAccessActionKind::Edit);
                }
            });
        }
        card.card.add_controller(click);

        let secondary = gtk4::GestureClick::new();
        secondary.set_button(gdk::BUTTON_SECONDARY);
        {
            let weak = Rc::downgrade(self);
            secondary.connect_pressed(move |g, _n, x, y| {
                if let Some(this) = weak.upgrade() {
                    g.set_state(gtk4::EventSequenceState::Claimed);
                    this.show_context_menu(id, x, y, false);
                }
            });
        }
        card.card.add_controller(secondary);

        // Cloud link chip.
        {
            let wcard = Rc::downgrade(card);
            let ctx = self.ctx.clone();
            card.link_btn.connect_clicked(move |btn| {
                let Some(card) = wcard.upgrade() else { return };
                let link = card.state.borrow().cloud_link.clone();
                if let Some(link) = link
                    && SystemClipboard::copy_text(&link).is_ok()
                {
                    ctx.play_sound("copy");
                    btn.set_label("Copied");
                    let b = btn.clone();
                    glib::timeout_add_local_once(Duration::from_millis(1100), move || {
                        b.set_label("Copy Link");
                    });
                }
            });
        }

        // Outbound drag (drops into browsers / chat apps / file managers).
        if prefs.drag_drop {
            let st = card.state.clone();
            let weak = Rc::downgrade(self);
            attach_file_drag_source(
                &card.card,
                move || {
                    let s = st.borrow();
                    s.path.exists().then(|| s.path.clone())
                },
                move || {
                    if let Some(this) = weak.upgrade() {
                        this.remove_card(id);
                    }
                },
            );
        }

        // Trackpad two-finger swipe: toward the anchored edge dismisses/collapses,
        // downward collapses to the edge, left/right can run configurable actions.
        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
        {
            let weak = Rc::downgrade(self);
            let wcard = Rc::downgrade(card);
            scroll.connect_scroll(move |ctrl, dx, dy| {
                let (Some(this), Some(card)) = (weak.upgrade(), wcard.upgrade()) else {
                    return glib::Propagation::Proceed;
                };
                if ctrl.unit() != gdk::ScrollUnit::Surface {
                    return glib::Propagation::Proceed;
                }
                let qa = this.qa_prefs();
                let sign = match qa.trackpad_swipe_mode {
                    QuickAccessTrackpadSwipeMode::Natural => -1.0,
                    QuickAccessTrackpadSwipeMode::Inverted => 1.0,
                };
                let sens = qa.swipe_sensitivity.clamp(0.25, 4.0);
                {
                    let mut st = card.state.borrow_mut();
                    st.scroll_dx += dx * sign * sens;
                    st.scroll_dy += dy * sign * sens;
                    let progress = (st.scroll_dx.abs() / (SWIPE_THRESHOLD * 2.0)).min(0.8);
                    card.card.set_opacity(1.0 - progress);
                }
                glib::Propagation::Stop
            });
        }
        {
            let weak = Rc::downgrade(self);
            let wcard = Rc::downgrade(card);
            scroll.connect_scroll_end(move |_ctrl| {
                let (Some(this), Some(card)) = (weak.upgrade(), wcard.upgrade()) else {
                    return;
                };
                let (dx, dy) = {
                    let mut st = card.state.borrow_mut();
                    let v = (st.scroll_dx, st.scroll_dy);
                    st.scroll_dx = 0.0;
                    st.scroll_dy = 0.0;
                    v
                };
                card.card.set_opacity(1.0);
                this.handle_swipe(card.id, dx, dy);
            });
        }
        card.card.add_controller(scroll);
    }

    fn handle_swipe(self: &Rc<Self>, id: Uuid, dx: f64, dy: f64) {
        let qa = self.qa_prefs();
        let horizontal = dx.abs() >= dy.abs();
        if horizontal && dx.abs() >= SWIPE_THRESHOLD {
            let toward_trailing = dx > 0.0;
            let anchored_trailing = matches!(
                qa.position,
                QuickAccessPosition::TopTrailing | QuickAccessPosition::BottomTrailing
            );
            let toward_edge = toward_trailing == anchored_trailing;
            if toward_edge && qa.swipe_toward_edge_collapses {
                self.collapse();
                return;
            }
            let configured = if toward_trailing {
                qa.swipe_right_action
            } else {
                qa.swipe_left_action
            };
            match configured {
                Some(kind) => self.perform_action(id, kind),
                None => {
                    if qa.two_finger_swipe_to_dismiss {
                        self.remove_card(id);
                    }
                }
            }
        } else if !horizontal && dy >= SWIPE_THRESHOLD {
            self.collapse();
        }
    }

    // --------------------------------------------------------------------- previews

    fn load_preview(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let (path, is_video) = {
            let st = card.state.borrow();
            (st.path.clone(), st.is_video)
        };
        let wcard = Rc::downgrade(card);
        glib::spawn_future_local(async move {
            let decoded = gio::spawn_blocking(move || decode_preview(&path, is_video)).await;
            let Some(card) = wcard.upgrade() else { return };
            if let Ok(Some(payload)) = decoded {
                card.picture
                    .set_paintable(Some(&rgba_to_texture(&payload.rgba)));
                card.picture.set_content_fit(gtk4::ContentFit::Cover);
                card.state.borrow_mut().dims = Some((payload.orig_width, payload.orig_height));
                card.refresh_info();
            } else {
                let icon = if is_video {
                    "video-x-generic-symbolic"
                } else {
                    "image-missing-symbolic"
                };
                let theme = gtk4::IconTheme::for_display(&card.picture.display());
                let paintable = theme.lookup_icon(
                    icon,
                    &[],
                    64,
                    1,
                    gtk4::TextDirection::None,
                    gtk4::IconLookupFlags::empty(),
                );
                card.picture.set_paintable(Some(&paintable));
                card.picture.set_content_fit(gtk4::ContentFit::ScaleDown);
            }
        });
    }

    // --------------------------------------------------------------------- actions

    pub(crate) fn perform_action(self: &Rc<Self>, id: Uuid, kind: QuickAccessActionKind) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        match kind {
            QuickAccessActionKind::Copy => self.action_copy(&card),
            QuickAccessActionKind::SaveOrOpen => self.action_save_or_open(&card),
            QuickAccessActionKind::Dismiss => self.remove_card(id),
            QuickAccessActionKind::Delete => self.action_delete(&card),
            QuickAccessActionKind::Edit => self.action_edit(&card),
            QuickAccessActionKind::UploadToCloud => self.action_upload(&card),
            QuickAccessActionKind::PinToScreen => self.action_pin(&card),
            QuickAccessActionKind::Optimize => {
                let (w, h) = (card.card.width(), card.card.height());
                self.show_context_menu(id, f64::from(w) / 2.0, f64::from(h) / 2.0, true);
            }
            QuickAccessActionKind::CollapseToEdge => self.toggle_collapse_to_edge(),
        }
    }

    fn flash_info(card: &Rc<QuickAccessCard>, text: &str) {
        card.info_label.set_text(text);
        let weak = Rc::downgrade(card);
        glib::timeout_add_local_once(Duration::from_millis(1300), move || {
            if let Some(card) = weak.upgrade() {
                card.refresh_info();
            }
        });
    }

    fn action_copy(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let (path, is_video, is_gif) = {
            let st = card.state.borrow();
            (st.path.clone(), st.is_video, st.is_gif)
        };
        let result = if is_video || is_gif {
            SystemClipboard::copy_file_uri(&self.ctx, &path)
        } else {
            let mode = self.ctx.prefs().capture.clipboard_content;
            SystemClipboard::copy_captured_image(&self.ctx, &path, mode)
        };
        match result {
            Ok(_) => {
                self.ctx.play_sound("copy");
                Self::flash_info(card, "Copied to clipboard");
            }
            Err(err) => toast(&self.ctx, "Copy Failed", Some(err.to_string()), true),
        }
    }

    fn action_save_or_open(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let (path, is_video) = {
            let st = card.state.borrow();
            // GIFs are recordings: they are saved next to videos, as the recorder does.
            (st.path.clone(), st.is_video || st.is_gif)
        };
        let prefs = self.ctx.prefs();
        if !TempCaptureManager::is_temp_file(&path, &self.ctx.paths) {
            AppContext::reveal_in_file_manager(&path);
            return;
        }
        let export_dir = self
            .ctx
            .paths
            .export_dir_for(&prefs.general.export_location, is_video);
        match TempCaptureManager::save_to_export_location(&path, &export_dir, &self.ctx.paths) {
            Ok(new_path) => {
                sync_history_after_change(&self.ctx, &path, &new_path);
                card.state.borrow_mut().path = new_path.clone();
                if let Some(btn) = card.save_btn.borrow().as_ref() {
                    btn.set_label(action_short_label(QuickAccessActionKind::SaveOrOpen, true));
                }
                card.refresh_info();
                self.ctx.play_sound("complete");
                Self::flash_info(card, "Saved");
                if prefs.quick_access.open_in_finder_after_save {
                    AppContext::reveal_in_file_manager(&new_path);
                }
            }
            Err(err) => toast(&self.ctx, "Save Failed", Some(err.to_string()), true),
        }
    }

    fn action_delete(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let path = card.state.borrow().path.clone();
        delete_capture_everywhere(&self.ctx, &path);
        if let Some(backup) = card.state.borrow().backup.clone()
            && let Some(dir) = backup.backup_path.parent()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.remove_card(card.id);
    }

    fn action_edit(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let (path, is_video) = {
            let st = card.state.borrow();
            (st.path.clone(), st.is_video)
        };
        if is_video {
            self.ctx.dispatch(AppAction::OpenVideoEditor {
                path: Some(path),
                quick_access_id: Some(card.id),
            });
        } else {
            self.ctx.dispatch(AppAction::OpenAnnotate {
                path: Some(path),
                quick_access_id: Some(card.id),
            });
        }
    }

    fn action_upload(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        {
            let mut st = card.state.borrow_mut();
            if st.uploading {
                return;
            }
            st.uploading = true;
        }
        card.refresh_info();
        let path = card.state.borrow().path.clone();
        let ctx = self.ctx.clone();
        let weak = Rc::downgrade(self);
        let id = card.id;
        glib::spawn_future_local(async move {
            let upload_ctx = ctx.clone();
            let outcome = gio::spawn_blocking(move || {
                upload_file_with_configured_provider(&upload_ctx, &path)
            })
            .await;
            let Some(this) = weak.upgrade() else { return };
            match outcome {
                Ok(Ok(uploaded)) => {
                    this.set_cloud_link(id, uploaded.public_url.clone());
                    toast(
                        &ctx,
                        "Uploaded to Cloud",
                        Some(format!("{} (link copied)", uploaded.public_url)),
                        false,
                    );
                }
                Ok(Err(err)) => {
                    if let Some(card) = this.find_card(id) {
                        card.state.borrow_mut().uploading = false;
                        card.refresh_info();
                    }
                    toast(&ctx, "Cloud Upload Failed", Some(err.to_string()), true);
                }
                Err(_) => {
                    if let Some(card) = this.find_card(id) {
                        card.state.borrow_mut().uploading = false;
                        card.refresh_info();
                    }
                    toast(
                        &ctx,
                        "Cloud Upload Failed",
                        Some("The upload worker stopped unexpectedly".to_string()),
                        true,
                    );
                }
            }
        });
    }

    fn action_pin(self: &Rc<Self>, card: &Rc<QuickAccessCard>) {
        let (path, is_video, is_gif) = {
            let st = card.state.borrow();
            (st.path.clone(), st.is_video, st.is_gif)
        };
        if is_video || is_gif {
            toast(
                &self.ctx,
                "Pin to Screen",
                Some("Only screenshots can be pinned".to_string()),
                true,
            );
            return;
        }
        match self.pin_mgr.pin_image(&path) {
            Ok(()) => self.remove_card(card.id),
            Err(err) => toast(&self.ctx, "Pin Failed", Some(err.to_string()), true),
        }
    }

    // --------------------------------------------------------------------- optimize

    fn apply_optimize(self: &Rc<Self>, id: Uuid, req: OptimizeRequest) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        let (path, is_video, is_gif, backup, busy) = {
            let st = card.state.borrow();
            (
                st.path.clone(),
                st.is_video,
                st.is_gif,
                st.backup.clone(),
                st.optimizing || st.uploading,
            )
        };
        if is_video {
            toast(
                &self.ctx,
                "Optimize",
                Some("Optimize applies to screenshots and GIFs".to_string()),
                true,
            );
            return;
        }
        if busy {
            return;
        }
        card.state.borrow_mut().optimizing = true;
        card.refresh_info();

        let paths = self.ctx.paths.clone();
        let ctx = self.ctx.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let old_path = path.clone();
            let outcome =
                gio::spawn_blocking(move || run_optimize(&paths, id, &path, backup, is_gif, &req))
                    .await;
            let Some(this) = weak.upgrade() else { return };
            let Some(card) = this.find_card(id) else {
                return;
            };
            card.state.borrow_mut().optimizing = false;
            match outcome {
                Ok(Ok(done)) => {
                    sync_history_after_change(&ctx, &old_path, &done.new_path);
                    {
                        let mut st = card.state.borrow_mut();
                        st.path = done.new_path.clone();
                        st.backup = Some(done.backup);
                        st.remaining = st.total;
                    }
                    this.load_preview(&card);
                    card.refresh_info();
                    let saved_pct = if done.old_bytes > 0 {
                        100.0 - (done.new_bytes as f64 / done.old_bytes as f64) * 100.0
                    } else {
                        0.0
                    };
                    toast(
                        &ctx,
                        "Optimized",
                        Some(format!(
                            "{} → {} ({:+.0}%)",
                            format_bytes(done.old_bytes),
                            format_bytes(done.new_bytes),
                            -saved_pct
                        )),
                        false,
                    );
                }
                Ok(Err(err)) => {
                    card.refresh_info();
                    toast(&ctx, "Optimize Failed", Some(err.to_string()), true);
                }
                Err(_) => {
                    card.refresh_info();
                    toast(
                        &ctx,
                        "Optimize Failed",
                        Some("The optimize worker stopped unexpectedly".to_string()),
                        true,
                    );
                }
            }
        });
    }

    fn restore_original(self: &Rc<Self>, id: Uuid) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        let (current, backup) = {
            let st = card.state.borrow();
            (st.path.clone(), st.backup.clone())
        };
        let Some(backup) = backup.filter(|b| b.backup_path.exists()) else {
            toast(
                &self.ctx,
                "Restore Original",
                Some("There is no saved original for this capture".to_string()),
                true,
            );
            return;
        };
        let dest = backup.original_path.clone();
        if let Err(err) = std::fs::copy(&backup.backup_path, &dest) {
            toast(
                &self.ctx,
                "Restore Failed",
                Some(format!("{}: {err}", dest.display())),
                true,
            );
            return;
        }
        if current != dest {
            let _ = std::fs::remove_file(&current);
        }
        if let Some(dir) = backup.backup_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        sync_history_after_change(&self.ctx, &current, &dest);
        {
            let mut st = card.state.borrow_mut();
            st.path = dest;
            st.backup = None;
        }
        self.load_preview(&card);
        card.refresh_info();
        toast(&self.ctx, "Original Restored", None, false);
    }

    fn open_custom_optimize(self: &Rc<Self>, id: Uuid) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        if card.state.borrow().is_video {
            toast(
                &self.ctx,
                "Optimize",
                Some("Optimize applies to screenshots and GIFs".to_string()),
                true,
            );
            return;
        }

        let dialog = gtk4::Window::new();
        dialog.set_title(Some("Snapshotty Quick Access — Optimize"));
        dialog.add_css_class("snapshotty-window");
        dialog.set_resizable(false);
        dialog.set_default_size(380, -1);

        let grid = gtk4::Grid::new();
        grid.set_row_spacing(10);
        grid.set_column_spacing(12);
        grid.set_margin_top(18);
        grid.set_margin_bottom(18);
        grid.set_margin_start(20);
        grid.set_margin_end(20);

        let scale_spin = gtk4::SpinButton::with_range(5.0, 100.0, 1.0);
        scale_spin.set_value(75.0);
        let mut formats: Vec<(String, Option<ImageFormatOption>)> = vec![
            ("Keep format".to_string(), None),
            ("PNG".to_string(), Some(ImageFormatOption::Png)),
            ("JPEG".to_string(), Some(ImageFormatOption::Jpeg)),
            ("WebP".to_string(), Some(ImageFormatOption::Webp)),
        ];
        for fmt in [ImageFormatOption::Heic, ImageFormatOption::Avif] {
            if ImageEncoderSupport::can_encode(fmt) {
                formats.push((fmt.raw_value().to_uppercase(), Some(fmt)));
            }
        }
        let labels: Vec<&str> = formats.iter().map(|(l, _)| l.as_str()).collect();
        let format_dd = gtk4::DropDown::from_strings(&labels);
        let quality = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 10.0, 100.0, 1.0);
        quality.set_value(85.0);
        quality.set_draw_value(true);
        quality.set_hexpand(true);
        let max_spin = gtk4::SpinButton::with_range(0.0, 100_000.0, 50.0);
        max_spin.set_value(0.0);
        max_spin.set_tooltip_text(Some("Maximum file size in KB (0 = no limit)"));

        let rows: [(&str, &gtk4::Widget); 4] = [
            ("Scale (%)", scale_spin.upcast_ref()),
            ("Format", format_dd.upcast_ref()),
            ("Quality (%)", quality.upcast_ref()),
            ("Max size (KB)", max_spin.upcast_ref()),
        ];
        for (row, (label, widget)) in rows.iter().enumerate() {
            let l = gtk4::Label::new(Some(label));
            l.set_halign(gtk4::Align::Start);
            grid.attach(&l, 0, row as i32, 1, 1);
            grid.attach(*widget, 1, row as i32, 1, 1);
        }

        let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        buttons.set_halign(gtk4::Align::End);
        buttons.set_margin_top(6);
        let cancel = gtk4::Button::with_label("Cancel");
        cancel.add_css_class("snapshotty-pill");
        let run = gtk4::Button::with_label("Optimize");
        run.add_css_class("snapshotty-pill-primary");
        buttons.append(&cancel);
        buttons.append(&run);
        grid.attach(&buttons, 0, 4, 2, 1);
        dialog.set_child(Some(&grid));

        {
            let d = dialog.clone();
            cancel.connect_clicked(move |_| d.close());
        }
        {
            let d = dialog.clone();
            let weak = Rc::downgrade(self);
            run.connect_clicked(move |_| {
                if let Some(this) = weak.upgrade() {
                    let format = formats
                        .get(format_dd.selected() as usize)
                        .and_then(|(_, f)| *f);
                    let max_kb = max_spin.value() as u64;
                    this.apply_optimize(
                        id,
                        OptimizeRequest {
                            scale_percent: scale_spin.value() as f32,
                            format,
                            quality: (quality.value() / 100.0) as f32,
                            max_kb: (max_kb > 0).then_some(max_kb),
                        },
                    );
                }
                d.close();
            });
        }
        let esc = gtk4::EventControllerKey::new();
        {
            let d = dialog.clone();
            esc.connect_key_pressed(move |_c, key, _code, _state| {
                if key == gdk::Key::Escape {
                    d.close();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        dialog.add_controller(esc);
        dialog.present();
    }

    // --------------------------------------------------------------------- context menu

    fn show_context_menu(self: &Rc<Self>, id: Uuid, x: f64, y: f64, optimize_only: bool) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        let (dims, is_video, is_gif, has_backup, saved) = {
            let st = card.state.borrow();
            (
                st.dims.unwrap_or((1920, 1080)),
                st.is_video,
                st.is_gif,
                st.backup.as_ref().is_some_and(|b| b.backup_path.exists()),
                !TempCaptureManager::is_temp_file(&st.path, &self.ctx.paths),
            )
        };

        let item = |label: &str, key: &str| -> gio::MenuItem {
            gio::MenuItem::new(Some(label), Some(&format!("card.act('{key}')")))
        };

        let optimize_menu = gio::Menu::new();
        if !is_video {
            let scale_section = gio::Menu::new();
            let native_scale = if dims.0.max(dims.1) >= 2200 { 2.0 } else { 1.0 };
            let levels = QuickAccessImageOptimizer::levels(QuickAccessOptimizeSourceInfo {
                pixel_width: dims.0.max(1),
                pixel_height: dims.1.max(1),
                native_scale,
            });
            for lvl in levels {
                let label = if lvl.is_original() {
                    format!(
                        "{} ({}) — Original",
                        lvl.scale_label(),
                        lvl.dimensions_label()
                    )
                } else {
                    format!("{} ({})", lvl.scale_label(), lvl.dimensions_label())
                };
                let key = format!("dpi:{:.3}", lvl.fraction);
                scale_section.append_item(&item(&label, &key));
            }
            optimize_menu.append_section(Some("Resolution"), &scale_section);
            if !is_gif {
                let preset_section = gio::Menu::new();
                for (key, _) in optimize_presets() {
                    preset_section.append_item(&item(preset_label(key), key));
                }
                optimize_menu.append_section(Some("Presets"), &preset_section);
            }
            let custom_section = gio::Menu::new();
            custom_section.append_item(&item("Custom…", "optimize-custom"));
            if has_backup {
                custom_section.append_item(&item("Restore Original", "restore-original"));
            }
            optimize_menu.append_section(None, &custom_section);
        } else {
            let none = gio::Menu::new();
            none.append_item(&gio::MenuItem::new(Some("Not available for videos"), None));
            optimize_menu.append_section(None, &none);
        }

        let menu = gio::Menu::new();
        if optimize_only {
            menu.append_section(None, &optimize_menu);
        } else {
            let primary = gio::Menu::new();
            primary.append_item(&item("Copy", "copy"));
            primary.append_item(&item("Edit", "edit"));
            if !is_video && !is_gif {
                primary.append_item(&item("Pin to Screen", "pin"));
            }
            primary.append_item(&item("Upload to Cloud", "upload"));
            primary.append_item(&item(if saved { "Show in Folder" } else { "Save" }, "save"));
            menu.append_section(None, &primary);

            let tools = gio::Menu::new();
            tools.append_submenu(Some("Optimize"), &optimize_menu);
            let kind = if is_video {
                AutomationFileKind::Video
            } else if is_gif {
                AutomationFileKind::Gif
            } else {
                AutomationFileKind::Image
            };
            let automations: Vec<(String, String)> = self
                .ctx
                .automations
                .read()
                .ok()
                .map(|store| {
                    store
                        .automations_for_slot(AutomationTriggerSlot::QuickAccess, Some(kind))
                        .into_iter()
                        .map(|a| (a.display_name().to_string(), a.id.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if !automations.is_empty() {
                let auto_menu = gio::Menu::new();
                for (name, auto_id) in &automations {
                    auto_menu.append_item(&item(name, &format!("auto:{auto_id}")));
                }
                tools.append_submenu(Some("Run Automation"), &auto_menu);
            }
            menu.append_section(None, &tools);

            let files = gio::Menu::new();
            files.append_item(&item("Reveal in Folder", "reveal"));
            files.append_item(&item("Copy Path", "copy-path"));
            files.append_item(&item("Delete", "delete"));
            menu.append_section(None, &files);
        }

        let group = gio::SimpleActionGroup::new();
        let act = gio::SimpleAction::new("act", Some(glib::VariantTy::STRING));
        {
            let weak = Rc::downgrade(self);
            act.connect_activate(move |_a, param| {
                let Some(key) = param.and_then(|p| p.str().map(str::to_owned)) else {
                    return;
                };
                if let Some(this) = weak.upgrade() {
                    this.handle_menu_key(id, &key);
                }
            });
        }
        group.add_action(&act);
        card.card.insert_action_group("card", Some(&group));

        let popover = gtk4::PopoverMenu::from_model(Some(&menu));
        popover.set_parent(&card.card);
        popover.set_has_arrow(false);
        popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        card.state.borrow_mut().menu_open = true;
        card.set_hover_visuals(true);
        {
            let wcard = Rc::downgrade(&card);
            popover.connect_closed(move |p| {
                if let Some(card) = wcard.upgrade() {
                    let hovered = {
                        let mut st = card.state.borrow_mut();
                        st.menu_open = false;
                        st.hovered
                    };
                    if !hovered {
                        card.set_hover_visuals(false);
                    }
                }
                let p = p.clone();
                glib::idle_add_local_once(move || p.unparent());
            });
        }
        popover.popup();
    }

    fn handle_menu_key(self: &Rc<Self>, id: Uuid, key: &str) {
        let Some(card) = self.find_card(id) else {
            return;
        };
        match key {
            "copy" => self.action_copy(&card),
            "edit" => self.action_edit(&card),
            "pin" => self.action_pin(&card),
            "upload" => self.action_upload(&card),
            "save" => self.action_save_or_open(&card),
            "delete" => self.action_delete(&card),
            "reveal" => {
                let path = card.state.borrow().path.clone();
                AppContext::reveal_in_file_manager(&path);
            }
            "copy-path" => {
                let path = card.state.borrow().path.clone();
                match SystemClipboard::copy_text(&path.to_string_lossy()) {
                    Ok(_) => Self::flash_info(&card, "Path copied"),
                    Err(err) => toast(&self.ctx, "Copy Failed", Some(err.to_string()), true),
                }
            }
            "optimize-custom" => self.open_custom_optimize(id),
            "restore-original" => self.restore_original(id),
            other => {
                if let Some(auto_ref) = other.strip_prefix("auto:") {
                    let path = card.state.borrow().path.clone();
                    self.ctx.dispatch(AppAction::RunAutomation {
                        ref_str: auto_ref.to_string(),
                        files: vec![path],
                        external: false,
                    });
                } else if let Some(req) = request_for_key(other) {
                    self.apply_optimize(id, req);
                }
            }
        }
    }
}

fn draw_dismiss_ring(cr: &cairo::Context, w: f64, h: f64, st: &CardState, pause_on_hover: bool) {
    use std::f64::consts::PI;
    let cx = w / 2.0;
    let cy = h / 2.0;
    let r = (w.min(h) / 2.0 - 2.5).max(2.0);

    cr.set_source_rgba(0.04, 0.05, 0.08, 0.58);
    cr.arc(cx, cy, r + 2.0, 0.0, 2.0 * PI);
    let _ = cr.fill();

    cr.set_line_width(2.4);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.22);
    cr.arc(cx, cy, r, 0.0, 2.0 * PI);
    let _ = cr.stroke();

    let frac = if st.total > 0.0 {
        (st.remaining / st.total).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let held = st.editing
        || st.uploading
        || st.optimizing
        || st.menu_open
        || (pause_on_hover && st.hovered);
    if held {
        cr.set_source_rgba(0.51, 0.55, 0.97, 0.95);
    } else {
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
    }
    cr.set_line_cap(cairo::LineCap::Round);
    cr.arc(cx, cy, r, -PI / 2.0, -PI / 2.0 + 2.0 * PI * frac);
    let _ = cr.stroke();

    if held {
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.92);
        cr.rectangle(cx - 3.0, cy - 3.5, 2.0, 7.0);
        cr.rectangle(cx + 1.0, cy - 3.5, 2.0, 7.0);
        let _ = cr.fill();
    }
}

// ---------------------------------------------------------------------------------------------
// Edge peek handle shown while the stack is collapsed
// ---------------------------------------------------------------------------------------------

/// Small tab docked at the screen edge while Quick Access is collapsed; hovering (after a short
/// dwell) or clicking it re-expands the card stack.
pub struct QuickAccessEdgePeekWindow {
    window: gtk4::Window,
    handle: gtk4::Box,
    arrow: gtk4::Label,
    count: gtk4::Label,
    hover_generation: Rc<Cell<u64>>,
}

impl QuickAccessEdgePeekWindow {
    const DWELL_MS: u64 = 350;

    pub fn new<F>(
        app: &gtk4::Application,
        position: QuickAccessPosition,
        count: usize,
        on_expand: F,
    ) -> Rc<Self>
    where
        F: Fn() + 'static,
    {
        install_qa_css();
        let window = make_overlay_window(app, "Snapshotty Quick Access Edge");

        let handle = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        handle.add_css_class("snapshotty-glass-card");
        handle.set_size_request(30, 84);
        handle.set_tooltip_text(Some("Show Quick Access"));
        let arrow = gtk4::Label::new(None);
        arrow.set_vexpand(true);
        arrow.set_valign(gtk4::Align::End);
        let count_label = gtk4::Label::new(Some(&count.to_string()));
        count_label.add_css_class("snapshotty-keycap");
        count_label.set_valign(gtk4::Align::Start);
        count_label.set_vexpand(true);
        handle.append(&arrow);
        handle.append(&count_label);
        window.set_child(Some(&handle));

        let this = Rc::new(Self {
            window,
            handle,
            arrow,
            count: count_label,
            hover_generation: Rc::new(Cell::new(0)),
        });
        this.set_position(position);

        let on_expand: Rc<dyn Fn()> = Rc::new(on_expand);

        let click = gtk4::GestureClick::new();
        {
            let cb = on_expand.clone();
            click.connect_pressed(move |_g, _n, _x, _y| cb());
        }
        this.handle.add_controller(click);

        let motion = gtk4::EventControllerMotion::new();
        {
            let generation = this.hover_generation.clone();
            let cb = on_expand.clone();
            motion.connect_enter(move |_c, _x, _y| {
                let g = generation.get().wrapping_add(1);
                generation.set(g);
                let generation = generation.clone();
                let cb = cb.clone();
                glib::timeout_add_local_once(Duration::from_millis(Self::DWELL_MS), move || {
                    if generation.get() == g {
                        cb();
                    }
                });
            });
        }
        {
            let generation = this.hover_generation.clone();
            motion.connect_leave(move |_c| {
                generation.set(generation.get().wrapping_add(1));
            });
        }
        this.handle.add_controller(motion);
        this
    }

    pub fn set_count(&self, count: usize) {
        self.count.set_text(&count.to_string());
    }

    pub fn set_position(&self, position: QuickAccessPosition) {
        let (h, v) = match position {
            QuickAccessPosition::TopLeading => (gtk4::Align::Start, gtk4::Align::Start),
            QuickAccessPosition::TopTrailing => (gtk4::Align::End, gtk4::Align::Start),
            QuickAccessPosition::BottomLeading => (gtk4::Align::Start, gtk4::Align::End),
            QuickAccessPosition::BottomTrailing => (gtk4::Align::End, gtk4::Align::End),
        };
        self.handle.set_halign(h);
        self.handle.set_valign(v);
        self.handle
            .set_margin_top(if v == gtk4::Align::Start { 72 } else { 0 });
        self.handle
            .set_margin_bottom(if v == gtk4::Align::End { 72 } else { 0 });
        self.arrow.set_text(if h == gtk4::Align::Start {
            "›"
        } else {
            "‹"
        });
    }

    pub fn present(&self) {
        if !self.window.is_visible() {
            self.window.present();
        }
        self.sync_input_region();
        let window = self.window.clone();
        let handle = self.handle.clone();
        glib::timeout_add_local_once(Duration::from_millis(180), move || {
            Self::apply_region(&window, &handle);
        });
    }

    pub fn hide(&self) {
        self.hover_generation
            .set(self.hover_generation.get().wrapping_add(1));
        if self.window.is_visible() {
            self.window.set_visible(false);
        }
    }

    fn sync_input_region(&self) {
        let window = self.window.clone();
        let handle = self.handle.clone();
        glib::idle_add_local_once(move || Self::apply_region(&window, &handle));
    }

    fn apply_region(window: &gtk4::Window, handle: &gtk4::Box) {
        if !window.is_visible() {
            return;
        }
        let rects: Vec<Rect> = handle
            .compute_bounds(window)
            .map(|b| {
                vec![Rect::new(
                    f64::from((b.x() - 6.0).max(0.0)),
                    f64::from((b.y() - 6.0).max(0.0)),
                    f64::from(b.width() + 12.0),
                    f64::from(b.height() + 12.0),
                )]
            })
            .unwrap_or_default();
        apply_surface_input_region(window, &rects);
    }
}

// ---------------------------------------------------------------------------------------------
// restore_to_quick_access
// ---------------------------------------------------------------------------------------------

/// Re-shows an existing capture in the Quick Access stack (used by History's
/// "Restore to Quick Access"). Must be called on the GTK main thread. Returns the new card id when
/// the controller is live; otherwise falls back to the regular post-capture routing.
pub fn restore_to_quick_access(ctx: &AppContext, path: &Path) -> Option<Uuid> {
    if !path.exists() {
        toast(
            ctx,
            "Restore to Quick Access",
            Some(format!("File no longer exists: {}", path.display())),
            true,
        );
        return None;
    }
    let (is_video, is_gif) = classify_media(path);
    let controller = ACTIVE_CONTROLLER.with(|slot| slot.borrow().upgrade());
    match controller {
        Some(controller) => {
            Some(controller.enqueue_internal(path.to_path_buf(), is_video, is_gif, true))
        }
        None => {
            ctx.dispatch(AppAction::PostCaptureCompleted {
                path: path.to_path_buf(),
                is_video,
                is_gif,
                pin_to_screen: false,
                skip_quick_access: false,
            });
            None
        }
    }
}
