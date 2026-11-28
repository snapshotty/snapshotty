//! Center Cairo canvas of the Annotate editor: 7 render layers, zoom/pan, selection chrome,
//! tool interactions, crop / cut-out overlays and the in-canvas text editor.

use crate::state::AppContext;
use anyhow::{Result, anyhow};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use image::{DynamicImage, RgbaImage};
use snapshotty_annotate::background::rgba_to_cairo_surface;
use snapshotty_annotate::models::{TextBubbleGeometry, tool_requires_drag_to_create};
use snapshotty_annotate::{
    AnnotateImageAdjustmentRenderer, AnnotateRenderSnapshot, AnnotateState,
    AnnotationCreationContext, AnnotationFactory, AnnotationItem, AnnotationKind,
    AnnotationRenderer, BackgroundStyle, CombineDropEdge, CombineDropResolver, CombineDropResult,
    CutOutMode, CutOutOrientation, EditorMode, ImageAlignment, StampAnnotation, StampContent,
    TextStyle,
};
use snapshotty_config::AnnotationToolType;
use snapshotty_core::{Color, Point, Rect, Size};
use snapshotty_measure::MeasureAxis;
use snapshotty_media::{OcrLine, OcrService, OcrTextBlock, OcrWord};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const MIN_ZOOM: f64 = 0.25;
pub const MAX_ZOOM: f64 = 16.0;
const PREVIEW_MAX_DIM: u32 = 1800;
const HANDLE_PX: f64 = 8.0;
const HIT_TOLERANCE_PX: f64 = 6.0;

// =============================================================================
// Small shared helpers
// =============================================================================

pub fn gdk_rgba(c: Color) -> gdk::RGBA {
    gdk::RGBA::new(c.r as f32, c.g as f32, c.b as f32, c.a as f32)
}

pub fn color_from_rgba(c: &gdk::RGBA) -> Color {
    Color::rgba(
        f64::from(c.red()),
        f64::from(c.green()),
        f64::from(c.blue()),
        f64::from(c.alpha()),
    )
}

pub fn lock_state(state: &Arc<Mutex<AnnotateState>>) -> MutexGuard<'_, AnnotateState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn decode_image_file(path: &Path) -> Result<RgbaImage> {
    let img = image::open(path).map_err(|e| anyhow!("Could not open {}: {e}", path.display()))?;
    Ok(img.to_rgba8())
}

pub fn texture_from_rgba(img: &RgbaImage) -> gdk::MemoryTexture {
    let bytes = glib::Bytes::from(img.as_raw().as_slice());
    gdk::MemoryTexture::new(
        img.width() as i32,
        img.height() as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        (img.width() * 4) as usize,
    )
}

/// Scales OCR pixel geometry into logical (point) coordinates.
fn scale_rect(r: Rect, sx: f64, sy: f64) -> Rect {
    Rect::new(r.x * sx, r.y * sy, r.width * sx, r.height * sy)
}

#[derive(Debug, Clone, Default)]
pub struct OcrLayout {
    pub words: Vec<OcrWord>,
    pub lines: Vec<OcrLine>,
    pub blocks: Vec<OcrTextBlock>,
}

impl OcrLayout {
    /// Blocking OCR layout analysis; coordinates are returned in image-pixel space.
    pub fn analyze(image: RgbaImage, models_dir: Option<PathBuf>) -> Result<OcrLayout> {
        let dyn_img = DynamicImage::ImageRgba8(image);
        let res = OcrService::recognize_layout(&dyn_img, None, models_dir.as_deref())
            .map_err(|e| anyhow!("Text recognition failed: {e}"))?;
        Ok(OcrLayout {
            words: res.words,
            lines: res.lines,
            blocks: res.blocks,
        })
    }

    /// Converts pixel space to logical space.
    pub fn scaled(&self, sx: f64, sy: f64) -> OcrLayout {
        if (sx - 1.0).abs() < 1e-6 && (sy - 1.0).abs() < 1e-6 {
            return self.clone();
        }
        let words = self
            .words
            .iter()
            .map(|w| OcrWord {
                text: w.text.clone(),
                bounds: scale_rect(w.bounds, sx, sy),
                confidence: w.confidence,
            })
            .collect();
        let lines = self
            .lines
            .iter()
            .map(|l| OcrLine {
                text: l.text.clone(),
                bounds: scale_rect(l.bounds, sx, sy),
                confidence: l.confidence,
                words: l
                    .words
                    .iter()
                    .map(|w| OcrWord {
                        text: w.text.clone(),
                        bounds: scale_rect(w.bounds, sx, sy),
                        confidence: w.confidence,
                    })
                    .collect(),
            })
            .collect();
        let blocks = self
            .blocks
            .iter()
            .map(|b| OcrTextBlock {
                text: b.text.clone(),
                bounds: scale_rect(b.bounds, sx, sy),
                row_bounds: b
                    .row_bounds
                    .iter()
                    .map(|r| scale_rect(*r, sx, sy))
                    .collect(),
            })
            .collect();
        OcrLayout {
            words,
            lines,
            blocks,
        }
    }
}

// =============================================================================
// Layout (mirrors `AnnotateExporter::render_final_image` geometry)
// =============================================================================

#[derive(Debug, Clone, Copy)]
pub struct CanvasLayout {
    /// Total output canvas size in logical units (background + padding + image).
    pub total: Size,
    /// Origin of the effective content inside the total canvas.
    pub origin: Point,
    /// Effective content bounds in image coordinates.
    pub effective: Rect,
}

impl CanvasLayout {
    pub fn compute(st: &AnnotateState) -> Self {
        let log = Size::new(
            st.source_logical_size.width.max(1.0),
            st.source_logical_size.height.max(1.0),
        );
        let combine = st.is_combine_mode;
        let effective = if combine {
            st.effective_content_bounds()
        } else if let Some(c) = st.crop_rect.filter(|_| !st.is_crop_active) {
            c.standardized()
        } else {
            Rect::new(0.0, 0.0, log.width, log.height)
        };
        let has_bg = !matches!(st.effects.background, BackgroundStyle::None);
        let padding = if combine || has_bg {
            st.effects.padding.max(0.0)
        } else {
            0.0
        };
        let alignment_space = if !combine && st.effects.alignment != ImageAlignment::Center {
            40.0
        } else {
            0.0
        };
        let total = if combine {
            Size::new(
                effective.width + padding * 2.0,
                effective.height + padding * 2.0,
            )
        } else {
            st.effects.aspect_ratio.canvas_size(
                effective.size(),
                padding,
                alignment_space,
                st.effects.orientation,
            )
        };
        let alignment = if combine {
            ImageAlignment::Center
        } else {
            st.effects.alignment
        };
        let origin = alignment.destination_origin(effective.size(), total);
        Self {
            total,
            origin,
            effective,
        }
    }

    /// Image-space → total-space translation.
    pub fn shift(&self) -> (f64, f64) {
        (
            -self.effective.min_x() + self.origin.x,
            -self.effective.min_y() + self.origin.y,
        )
    }
}

// =============================================================================
// Interaction types
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// Annotation list / selection / properties changed.
    Annotations,
    /// Source pixels, effects, adjustments, crop, mockup or mode changed.
    Base,
    /// Only selection / tool / zoom changed.
    Ui,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

impl Handle {
    const ALL: [Handle; 8] = [
        Handle::TopLeft,
        Handle::Top,
        Handle::TopRight,
        Handle::Right,
        Handle::BottomRight,
        Handle::Bottom,
        Handle::BottomLeft,
        Handle::Left,
    ];

    fn position(self, r: Rect) -> Point {
        let r = r.standardized();
        let (cx, cy) = (r.x + r.width * 0.5, r.y + r.height * 0.5);
        match self {
            Handle::TopLeft => Point::new(r.min_x(), r.min_y()),
            Handle::Top => Point::new(cx, r.min_y()),
            Handle::TopRight => Point::new(r.max_x(), r.min_y()),
            Handle::Right => Point::new(r.max_x(), cy),
            Handle::BottomRight => Point::new(r.max_x(), r.max_y()),
            Handle::Bottom => Point::new(cx, r.max_y()),
            Handle::BottomLeft => Point::new(r.min_x(), r.max_y()),
            Handle::Left => Point::new(r.min_x(), cy),
        }
    }

    fn cursor(self) -> &'static str {
        match self {
            Handle::TopLeft | Handle::BottomRight => "nwse-resize",
            Handle::TopRight | Handle::BottomLeft => "nesw-resize",
            Handle::Top | Handle::Bottom => "ns-resize",
            Handle::Left | Handle::Right => "ew-resize",
        }
    }

    fn apply(self, r: Rect, dx: f64, dy: f64, lock_aspect: bool) -> Rect {
        let r = r.standardized();
        let (mut x0, mut y0, mut x1, mut y1) = (r.min_x(), r.min_y(), r.max_x(), r.max_y());
        match self {
            Handle::TopLeft => {
                x0 += dx;
                y0 += dy;
            }
            Handle::Top => y0 += dy,
            Handle::TopRight => {
                x1 += dx;
                y0 += dy;
            }
            Handle::Right => x1 += dx,
            Handle::BottomRight => {
                x1 += dx;
                y1 += dy;
            }
            Handle::Bottom => y1 += dy,
            Handle::BottomLeft => {
                x0 += dx;
                y1 += dy;
            }
            Handle::Left => x0 += dx,
        }
        if lock_aspect && r.width > 0.0 && r.height > 0.0 {
            let ratio = r.width / r.height;
            let w = (x1 - x0).abs();
            let h = (y1 - y0).abs();
            let (nw, nh) = if w / ratio > h {
                (w, w / ratio)
            } else {
                (h * ratio, h)
            };
            match self {
                Handle::TopLeft => {
                    x0 = x1 - nw;
                    y0 = y1 - nh;
                }
                Handle::TopRight => {
                    x1 = x0 + nw;
                    y0 = y1 - nh;
                }
                Handle::BottomRight => {
                    x1 = x0 + nw;
                    y1 = y0 + nh;
                }
                Handle::BottomLeft => {
                    x0 = x1 - nw;
                    y1 = y0 + nh;
                }
                _ => {}
            }
        }
        Rect::new(
            x0.min(x1),
            y0.min(y1),
            (x1 - x0).abs().max(1.0),
            (y1 - y0).abs().max(1.0),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndpointKind {
    Start,
    End,
    Control,
}

#[derive(Debug, Clone)]
enum Drag {
    None,
    Pan {
        start_pan: Point,
    },
    Draw {
        tool: AnnotationToolType,
        start: Point,
        current: Point,
        path: Vec<Point>,
    },
    Move {
        start: Point,
        originals: Vec<AnnotationItem>,
        moved: bool,
    },
    Resize {
        handle: Handle,
        original: AnnotationItem,
        start: Point,
    },
    Endpoint {
        kind: EndpointKind,
        original: AnnotationItem,
    },
    Marquee {
        start: Point,
        current: Point,
        additive: bool,
    },
    Crop {
        handle: Option<Handle>,
        start: Point,
        original: Rect,
    },
    CutOut {
        start: Point,
        current: Point,
    },
    Area {
        start: Point,
        current: Point,
    },
    #[allow(dead_code)]
    Combine {
        id: Uuid,
        start: Point,
        original: Rect,
    },
}

/// Transient pointer modes that temporarily override the selected tool.
#[derive(Clone)]
pub enum PointerMode {
    Normal,
    Eyedropper(Rc<dyn Fn(Color)>),
    /// Drag a rectangle (image coordinates) and hand it to the callback.
    Area(Rc<dyn Fn(Rect)>),
}

#[derive(Debug, Clone, Copy)]
pub struct ViewState {
    pub zoom: f64,
    pub pan: Point,
    pub fit: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan: Point::ZERO,
            fit: true,
        }
    }
}

struct BaseCache {
    key: Option<(u64, u64, EditorMode)>,
    surface: Option<cairo::ImageSurface>,
    scale: (f64, f64),
    mockup_total: Option<Size>,
    preview: Option<Rc<RgbaImage>>,
    preview_key: Option<u64>,
}

struct TextEditSession {
    id: Uuid,
    is_new: bool,
    original_text: String,
    view: gtk4::TextView,
    css: gtk4::CssProvider,
}

#[derive(Debug, Clone)]
pub struct CropUiState {
    pub active: bool,
}

type ChangeListener = Rc<dyn Fn(ChangeKind)>;

pub struct EditorCore {
    pub ctx: Arc<AppContext>,
    pub state: Arc<Mutex<AnnotateState>>,
    pub overlay: gtk4::Overlay,
    pub canvas: gtk4::DrawingArea,
    pub source_path: RefCell<Option<PathBuf>>,
    pub dirty: Cell<bool>,
    pub base_rev: Cell<u64>,
    pub ann_rev: Cell<u64>,
    pub view: RefCell<ViewState>,
    pub pointer_mode: RefCell<PointerMode>,
    pub show_chrome: Cell<bool>,
    pub cutout_orientation: Cell<CutOutOrientation>,
    pub cutout_mode: Cell<CutOutMode>,
    pub status: RefCell<Option<String>>,
    cache: RefCell<BaseCache>,
    drag: RefCell<Drag>,
    drag_pushed: RefCell<bool>,
    pointer: Cell<Point>,
    space_down: Cell<bool>,
    text_edit: RefCell<Option<TextEditSession>>,
    listeners: RefCell<Vec<ChangeListener>>,
    coalesce: Cell<Option<(&'static str, Instant)>>,
    ocr_cache: RefCell<Option<(u64, Arc<OcrLayout>)>>,
    ocr_inflight: Cell<bool>,
    self_weak: RefCell<Weak<EditorCore>>,
}

impl EditorCore {
    pub fn new(
        ctx: Arc<AppContext>,
        state: AnnotateState,
        source_path: Option<PathBuf>,
    ) -> Rc<Self> {
        let canvas = gtk4::DrawingArea::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        canvas.set_can_focus(true);
        canvas.set_content_width(400);
        canvas.set_content_height(300);

        let overlay = gtk4::Overlay::new();
        overlay.set_child(Some(&canvas));
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        overlay.set_overflow(gtk4::Overflow::Hidden);

        let core = Rc::new(Self {
            ctx,
            state: Arc::new(Mutex::new(state)),
            overlay,
            canvas,
            source_path: RefCell::new(source_path),
            dirty: Cell::new(false),
            base_rev: Cell::new(1),
            ann_rev: Cell::new(1),
            view: RefCell::new(ViewState::default()),
            pointer_mode: RefCell::new(PointerMode::Normal),
            show_chrome: Cell::new(true),
            cutout_orientation: Cell::new(CutOutOrientation::Horizontal),
            cutout_mode: Cell::new(CutOutMode::Remove),
            status: RefCell::new(None),
            cache: RefCell::new(BaseCache {
                key: None,
                surface: None,
                scale: (1.0, 1.0),
                mockup_total: None,
                preview: None,
                preview_key: None,
            }),
            drag: RefCell::new(Drag::None),
            drag_pushed: RefCell::new(false),
            pointer: Cell::new(Point::ZERO),
            space_down: Cell::new(false),
            text_edit: RefCell::new(None),
            listeners: RefCell::new(Vec::new()),
            coalesce: Cell::new(None),
            ocr_cache: RefCell::new(None),
            ocr_inflight: Cell::new(false),
            self_weak: RefCell::new(Weak::new()),
        });
        *core.self_weak.borrow_mut() = Rc::downgrade(&core);
        core.install_draw();
        core.install_controllers();
        core
    }

    pub fn widget(&self) -> &gtk4::Overlay {
        &self.overlay
    }

    pub fn lock(&self) -> MutexGuard<'_, AnnotateState> {
        lock_state(&self.state)
    }

    pub fn add_listener(&self, f: impl Fn(ChangeKind) + 'static) {
        self.listeners.borrow_mut().push(Rc::new(f));
    }

    pub fn notify(&self, kind: ChangeKind) {
        match kind {
            ChangeKind::Base => {
                self.base_rev.set(self.base_rev.get() + 1);
                self.ann_rev.set(self.ann_rev.get() + 1);
                self.dirty.set(true);
            }
            ChangeKind::Annotations => {
                self.ann_rev.set(self.ann_rev.get() + 1);
                self.dirty.set(true);
            }
            ChangeKind::Ui => {}
        }
        self.canvas.queue_draw();
        let listeners: Vec<_> = self.listeners.borrow().clone();
        for l in listeners {
            l(kind);
        }
    }

    pub fn mutate<R>(&self, kind: ChangeKind, f: impl FnOnce(&mut AnnotateState) -> R) -> R {
        let r = {
            let mut g = self.lock();
            f(&mut g)
        };
        self.notify(kind);
        r
    }

    pub fn set_status(&self, msg: Option<String>) {
        *self.status.borrow_mut() = msg;
        self.notify(ChangeKind::Ui);
    }

    pub fn weak(&self) -> Weak<EditorCore> {
        self.self_weak.borrow().clone()
    }

    // -------------------------------------------------------------------------
    // Tool + selection helpers
    // -------------------------------------------------------------------------

    pub fn tool(&self) -> AnnotationToolType {
        self.lock().selected_tool
    }

    pub fn set_tool(&self, tool: AnnotationToolType) {
        self.commit_text_edit();
        {
            let mut st = self.lock();
            let was_crop = st.is_crop_active;
            st.selected_tool = tool;
            if tool != AnnotationToolType::Crop {
                st.is_crop_active = false;
            }
            if tool == AnnotationToolType::Crop && !was_crop {
                let base = st.base_canvas_rect();
                if st.crop_rect.is_none() {
                    st.crop_rect = None;
                }
                st.is_crop_active = true;
                st.crop_rect = st.crop_rect.or(Some(base));
                st.refresh_crop_edge_profile();
            }
            if tool == AnnotationToolType::Mockup {
                st.editor_mode = EditorMode::Mockup;
            } else if st.editor_mode == EditorMode::Mockup {
                st.editor_mode = EditorMode::Annotate;
            }
            if tool != AnnotationToolType::Selection && !st.selected_annotation_ids.is_empty() {
                // Keep selection so Quick Properties still edits it, but stop text editing.
                st.editing_text_id = None;
            }
        }
        self.notify(ChangeKind::Base);
        self.update_cursor(None);
        if self.ctx.prefs().annotate.remember_last_tool && tool != AnnotationToolType::Mockup {
            self.ctx
                .update_preferences(|p| p.annotate.last_used_tool = Some(tool));
        }
    }

    /// Edits all selected items; coalesces undo pushes with the same `key` within 700 ms.
    pub fn edit_selected(&self, key: &'static str, f: impl Fn(&mut AnnotationItem)) -> bool {
        let now = Instant::now();
        let coalesce = self
            .coalesce
            .get()
            .is_some_and(|(k, t)| k == key && now.duration_since(t) < Duration::from_millis(700));
        self.coalesce.set(Some((key, now)));
        let changed = {
            let mut st = self.lock();
            if st.selected_annotation_ids.is_empty() {
                false
            } else {
                if !coalesce {
                    st.push_annotations_undo();
                }
                let sel = st.selected_annotation_ids.clone();
                for item in st.annotations.iter_mut() {
                    if sel.contains(&item.id) {
                        f(item);
                    }
                }
                true
            }
        };
        if changed {
            self.notify(ChangeKind::Annotations);
        }
        changed
    }

    pub fn has_selection(&self) -> bool {
        !self.lock().selected_annotation_ids.is_empty()
    }

    pub fn selected_items(&self) -> Vec<AnnotationItem> {
        let st = self.lock();
        st.annotations
            .iter()
            .filter(|a| st.selected_annotation_ids.contains(&a.id))
            .cloned()
            .collect()
    }

    pub fn undo(&self) {
        self.commit_text_edit();
        let ok = self.lock().undo();
        if ok {
            self.notify(ChangeKind::Base);
        }
    }

    pub fn redo(&self) {
        self.commit_text_edit();
        let ok = self.lock().redo();
        if ok {
            self.notify(ChangeKind::Base);
        }
    }

    pub fn delete_selection(&self) {
        let n = self.mutate(ChangeKind::Annotations, |st| st.delete_selected());
        let _ = n;
    }

    pub fn duplicate_selection(&self) {
        self.mutate(ChangeKind::Annotations, |st| {
            st.duplicate_selected_annotations()
        });
    }

    pub fn select_all(&self) {
        self.mutate(ChangeKind::Ui, |st| st.select_all());
    }

    pub fn deselect(&self) {
        self.commit_text_edit();
        self.mutate(ChangeKind::Ui, |st| st.deselect_all());
    }

    pub fn copy_selection(&self) -> usize {
        self.mutate(ChangeKind::Ui, |st| st.copy_selected_annotations())
    }

    pub fn paste_annotations(&self) -> usize {
        let at = self.pointer.get();
        self.mutate(ChangeKind::Annotations, |st| {
            st.paste_from_clipboard(Some(at))
        })
    }

    pub fn arrange(&self, action: snapshotty_annotate::AnnotationArrangeAction) {
        self.mutate(ChangeKind::Annotations, |st| st.arrange_selection(action));
    }

    pub fn nudge_selection(&self, dx: f64, dy: f64) {
        self.edit_selected("nudge", |item| {
            *item = item.translated_by(dx, dy);
        });
    }

    pub fn pointer_image_point(&self) -> Point {
        self.pointer.get()
    }

    /// Final composited output for export / clipboard / agent vision.
    pub fn export_image(&self) -> Result<RgbaImage> {
        self.commit_text_edit();
        let st = self.lock();
        let mode = if st.editor_mode == EditorMode::Mockup {
            EditorMode::Mockup
        } else {
            EditorMode::Annotate
        };
        st.export_final_image(mode)
    }

    pub fn export_size_label(&self) -> String {
        let st = self.lock();
        if st.editor_mode == EditorMode::Mockup {
            return "Mockup".to_string();
        }
        let layout = CanvasLayout::compute(&st);
        let sx =
            f64::from(st.active_source_image().width()) / st.source_logical_size.width.max(1.0);
        let sy =
            f64::from(st.active_source_image().height()) / st.source_logical_size.height.max(1.0);
        format!(
            "{} × {} px",
            (layout.total.width * sx).ceil() as i64,
            (layout.total.height * sy).ceil() as i64
        )
    }

    // -------------------------------------------------------------------------
    // Zoom / pan / coordinate mapping
    // -------------------------------------------------------------------------

    pub fn zoom(&self) -> f64 {
        self.view.borrow().zoom
    }

    pub fn zoom_percent_label(&self) -> String {
        format!("{}%", (self.zoom() * 100.0).round() as i64)
    }

    pub fn set_zoom_at(&self, new_zoom: f64, anchor: Option<(f64, f64)>) {
        let z = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let (w, h) = (
            f64::from(self.canvas.width().max(1)),
            f64::from(self.canvas.height().max(1)),
        );
        let mut v = self.view.borrow_mut();
        let old = v.zoom;
        if let Some((ax, ay)) = anchor
            && old > 0.0
        {
            // Keep the content point under the anchor stationary.
            let cx = w * 0.5 + v.pan.x;
            let cy = h * 0.5 + v.pan.y;
            let kx = (ax - cx) * (z / old);
            let ky = (ay - cy) * (z / old);
            v.pan = Point::new(ax - kx - w * 0.5, ay - ky - h * 0.5);
        }
        v.zoom = z;
        v.fit = false;
        drop(v);
        self.notify(ChangeKind::Ui);
    }

    pub fn zoom_in(&self) {
        self.set_zoom_at(self.zoom() * 1.25, None);
    }

    pub fn zoom_out(&self) {
        self.set_zoom_at(self.zoom() / 1.25, None);
    }

    pub fn zoom_actual(&self) {
        let mut v = self.view.borrow_mut();
        v.zoom = 1.0;
        v.pan = Point::ZERO;
        v.fit = false;
        drop(v);
        self.notify(ChangeKind::Ui);
    }

    pub fn zoom_fit(&self) {
        let mut v = self.view.borrow_mut();
        v.fit = true;
        v.pan = Point::ZERO;
        drop(v);
        self.notify(ChangeKind::Ui);
    }

    /// Returns `(origin_x, origin_y, zoom)` mapping total-space to widget space.
    fn view_transform(&self, total: Size, w: f64, h: f64) -> (f64, f64, f64) {
        let mut v = self.view.borrow_mut();
        if v.fit {
            let margin = 36.0;
            let zx = (w - margin * 2.0) / total.width.max(1.0);
            let zy = (h - margin * 2.0) / total.height.max(1.0);
            v.zoom = zx.min(zy).clamp(0.05, 4.0);
            v.pan = Point::ZERO;
        }
        let z = v.zoom;
        (
            (w - total.width * z) * 0.5 + v.pan.x,
            (h - total.height * z) * 0.5 + v.pan.y,
            z,
        )
    }

    fn current_layout(&self) -> (CanvasLayout, f64) {
        let st = self.lock();
        let cache = self.cache.borrow();
        let mut layout = CanvasLayout::compute(&st);
        if st.editor_mode == EditorMode::Mockup
            && let Some(t) = cache.mockup_total
        {
            layout.total = t;
            layout.origin = Point::ZERO;
        }
        (layout, cache.scale.0)
    }

    /// Widget coordinates → image coordinates.
    pub fn widget_to_image(&self, wx: f64, wy: f64) -> Point {
        let (layout, _) = self.current_layout();
        let (w, h) = (
            f64::from(self.canvas.width().max(1)),
            f64::from(self.canvas.height().max(1)),
        );
        let (ox, oy, z) = self.view_transform(layout.total, w, h);
        let (sx, sy) = layout.shift();
        Point::new((wx - ox) / z - sx, (wy - oy) / z - sy)
    }

    /// Image coordinates → widget coordinates.
    pub fn image_to_widget(&self, p: Point) -> (f64, f64) {
        let (layout, _) = self.current_layout();
        let (w, h) = (
            f64::from(self.canvas.width().max(1)),
            f64::from(self.canvas.height().max(1)),
        );
        let (ox, oy, z) = self.view_transform(layout.total, w, h);
        let (sx, sy) = layout.shift();
        (ox + (p.x + sx) * z, oy + (p.y + sy) * z)
    }

    // -------------------------------------------------------------------------
    // OCR layout cache (shared by highlighter snap, auto-redact, auto-translate)
    // -------------------------------------------------------------------------

    /// Runs OCR layout analysis on a worker thread (cached per source revision) and invokes
    /// `done` on the GTK thread with logical-space geometry.
    pub fn with_ocr_layout(self: &Rc<Self>, done: impl FnOnce(Result<Arc<OcrLayout>>) + 'static) {
        let rev = self.base_rev.get();
        if let Some((r, layout)) = self.ocr_cache.borrow().as_ref()
            && *r == rev
        {
            done(Ok(layout.clone()));
            return;
        }
        if self.ocr_inflight.get() {
            done(Err(anyhow!("Text recognition is already running")));
            return;
        }
        self.ocr_inflight.set(true);
        let (image, logical) = {
            let st = self.lock();
            (st.displayed_source_image(), st.source_logical_size)
        };
        let sx = logical.width.max(1.0) / f64::from(image.width().max(1));
        let sy = logical.height.max(1.0) / f64::from(image.height().max(1));
        let models_dir = Some(self.ctx.paths.models_dir());
        let this = self.clone();
        self.set_status(Some("Analyzing text…".to_string()));
        glib::spawn_future_local(async move {
            let res =
                gtk4::gio::spawn_blocking(move || OcrLayout::analyze(image, models_dir)).await;
            this.ocr_inflight.set(false);
            this.set_status(None);
            match res {
                Ok(Ok(layout)) => {
                    let scaled = Arc::new(layout.scaled(sx, sy));
                    *this.ocr_cache.borrow_mut() = Some((rev, scaled.clone()));
                    done(Ok(scaled));
                }
                Ok(Err(e)) => done(Err(e)),
                Err(_) => done(Err(anyhow!("Text recognition crashed"))),
            }
        });
    }

    // -------------------------------------------------------------------------
    // Adding images (combine / paste / drop)
    // -------------------------------------------------------------------------

    /// Adds an image as an embedded layer. In combine mode the image stitches to the nearest edge
    /// of the layer under `at`; otherwise it is dropped centered on `at` (or the canvas center).
    pub fn add_embedded_image(&self, image: RgbaImage, at: Option<Point>) -> Uuid {
        let id = {
            let mut st = self.lock();
            let canvas = st.effective_content_bounds();
            let target = at.unwrap_or_else(|| canvas.center());
            let layers: Vec<(Uuid, Rect)> = st
                .annotations
                .iter()
                .filter(|a| matches!(a.kind, AnnotationKind::EmbeddedImage(_)))
                .map(|a| (a.id, a.bounds))
                .collect();
            let mut all_layers = vec![(Uuid::nil(), st.base_canvas_rect())];
            all_layers.extend(layers);
            let (iw, ih) = (f64::from(image.width()), f64::from(image.height()));
            if st.is_combine_mode {
                match CombineDropResolver::resolve_drop(target, &all_layers, false) {
                    Some(CombineDropResult::Stitch { anchor_id, edge }) => {
                        let anchor = if anchor_id.is_nil() {
                            None
                        } else {
                            Some((anchor_id, edge))
                        };
                        match anchor {
                            Some(a) => st.add_embedded_image_at(image, Rect::ZERO, Some(a)),
                            None => {
                                // Stitch relative to the base canvas using a synthetic anchor.
                                let base = st.base_canvas_rect();
                                let bounds = stitch_beside_base(
                                    base,
                                    Size::new(iw, ih),
                                    edge,
                                    st.combine_gap,
                                );
                                st.add_embedded_image_at(image, bounds, None)
                            }
                        }
                    }
                    _ => {
                        let base = st.base_canvas_rect();
                        let bounds = stitch_beside_base(
                            base,
                            Size::new(iw, ih),
                            CombineDropEdge::Right,
                            st.combine_gap,
                        );
                        st.add_embedded_image_at(image, bounds, None)
                    }
                }
            } else {
                let max_w = (canvas.width * 0.6).max(64.0);
                let max_h = (canvas.height * 0.6).max(64.0);
                let scale = (max_w / iw).min(max_h / ih).min(1.0);
                let (w, h) = ((iw * scale).max(8.0), (ih * scale).max(8.0));
                let bounds = Rect::new(target.x - w * 0.5, target.y - h * 0.5, w, h);
                st.add_embedded_image_at(image, bounds, None)
            }
        };
        self.notify(ChangeKind::Base);
        id
    }

    pub fn add_embedded_image_file(&self, path: &Path, at: Option<Point>) -> Result<Uuid> {
        let img = decode_image_file(path)?;
        Ok(self.add_embedded_image(img, at))
    }

    /// Adds a stamp annotation at the given point using the current creation context.
    pub fn add_stamp_at(&self, content: StampContent, at: Point) {
        let (size, opacity, sticker) = {
            let st = self.lock();
            (
                st.creation_context.stamp_size,
                st.creation_context.stamp_opacity,
                st.creation_context
                    .stamp
                    .as_ref()
                    .map(|s| s.is_sticker_style)
                    .unwrap_or(true),
            )
        };
        let bounds = StampAnnotation::bounds_for_size(&content, size, at);
        let stamp = StampAnnotation::new(content, sticker);
        self.mutate(ChangeKind::Annotations, |st| {
            st.add_stamp(stamp, bounds, opacity)
        });
    }

    // -------------------------------------------------------------------------
    // Crop / cut-out
    // -------------------------------------------------------------------------

    pub fn apply_crop(&self) {
        let ok = {
            let mut st = self.lock();
            match st.crop_rect {
                Some(r) => st.apply_crop(r),
                None => false,
            }
        };
        if ok {
            self.view.borrow_mut().fit = true;
        }
        self.finish_crop_tool();
    }

    pub fn cancel_crop(&self) {
        {
            let mut st = self.lock();
            st.is_crop_active = false;
        }
        self.finish_crop_tool();
    }

    pub fn reset_crop(&self) {
        self.mutate(ChangeKind::Base, |st| {
            st.clear_crop();
        });
        self.finish_crop_tool();
    }

    pub fn auto_crop(&self) -> bool {
        let r = self.mutate(ChangeKind::Base, |st| st.auto_crop_to_content());
        if r.is_some() {
            self.view.borrow_mut().fit = true;
        }
        self.finish_crop_tool();
        r.is_some()
    }

    fn finish_crop_tool(&self) {
        {
            let mut st = self.lock();
            st.is_crop_active = false;
            if st.selected_tool == AnnotationToolType::Crop {
                st.selected_tool = AnnotationToolType::Selection;
            }
        }
        self.notify(ChangeKind::Base);
    }

    pub fn apply_cutout_strip(&self, strip: Rect) -> bool {
        let orientation = self.cutout_orientation.get();
        let mode = self.cutout_mode.get();
        let ok = self.mutate(ChangeKind::Base, |st| {
            st.apply_cutout(strip, orientation, mode)
        });
        if ok {
            self.view.borrow_mut().fit = true;
        }
        ok
    }

    // -------------------------------------------------------------------------
    // Text editing (in-canvas TextView overlay)
    // -------------------------------------------------------------------------

    pub fn is_text_editing(&self) -> bool {
        self.text_edit.borrow().is_some()
    }

    pub fn begin_text_edit(self: &Rc<Self>, id: Uuid, is_new: bool) {
        self.commit_text_edit();
        let item = {
            let mut st = self.lock();
            let Some(item) = st.annotations.iter().find(|a| a.id == id).cloned() else {
                return;
            };
            st.editing_text_id = Some(id);
            st.select_single(Some(id));
            item
        };
        let AnnotationKind::Text(text) = &item.kind else {
            return;
        };
        let view = gtk4::TextView::new();
        view.set_wrap_mode(gtk4::WrapMode::WordChar);
        view.set_halign(gtk4::Align::Start);
        view.set_valign(gtk4::Align::Start);
        view.set_accepts_tab(false);
        view.add_css_class("snapshotty-canvas-text-editor");
        view.buffer().set_text(text);
        let css = gtk4::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &css,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 5,
            );
        }
        self.overlay.add_overlay(&view);

        let weak = self.weak();
        let key = gtk4::EventControllerKey::new();
        key.connect_key_pressed(move |_, keyval, _, state| {
            let Some(core) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if keyval == gdk::Key::Escape {
                core.commit_text_edit();
                return glib::Propagation::Stop;
            }
            if (keyval == gdk::Key::Return || keyval == gdk::Key::KP_Enter)
                && state.contains(gdk::ModifierType::CONTROL_MASK)
            {
                core.commit_text_edit();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        view.add_controller(key);
        let weak = self.weak();
        view.buffer().connect_changed(move |_| {
            if let Some(core) = weak.upgrade() {
                core.position_text_editor();
            }
        });
        let focus = gtk4::EventControllerFocus::new();
        let weak = self.weak();
        focus.connect_leave(move |_| {
            if let Some(core) = weak.upgrade() {
                let w2 = core.weak();
                glib::idle_add_local_once(move || {
                    if let Some(c) = w2.upgrade() {
                        c.commit_text_edit();
                    }
                });
            }
        });
        view.add_controller(focus);

        *self.text_edit.borrow_mut() = Some(TextEditSession {
            id,
            is_new,
            original_text: text.clone(),
            view: view.clone(),
            css,
        });
        self.position_text_editor();
        view.grab_focus();
        let buf = view.buffer();
        buf.select_range(&buf.start_iter(), &buf.end_iter());
        self.notify(ChangeKind::Ui);
    }

    fn position_text_editor(&self) {
        let te = self.text_edit.borrow();
        let Some(session) = te.as_ref() else {
            return;
        };
        let (item, zoom) = {
            let st = self.lock();
            let Some(item) = st.annotations.iter().find(|a| a.id == session.id).cloned() else {
                return;
            };
            (item, self.zoom())
        };
        let b = item.bounds.standardized();
        let (x, y) = self.image_to_widget(Point::new(b.x, b.y));
        let font_px = (item.properties.font_size.clamp(8.0, 144.0) * zoom).max(6.0);
        let insets = TextBubbleGeometry::content_insets(
            item.properties.text_style,
            item.properties.font_size.clamp(8.0, 144.0),
        );
        let family = item
            .properties
            .font_name
            .split_whitespace()
            .filter(|w| {
                !matches!(
                    w.to_ascii_lowercase().as_str(),
                    "bold" | "italic" | "regular"
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        let family = if family.is_empty() {
            "Sans".to_string()
        } else {
            family
        };
        let sc = item.properties.stroke_color;
        let css = format!(
            "textview.snapshotty-canvas-text-editor, textview.snapshotty-canvas-text-editor text {{ background-color: rgba(255,255,255,0.10); color: rgba({},{},{},{:.3}); font-family: \"{}\"; font-size: {:.1}px; caret-color: rgba({},{},{},1.0); }}",
            (sc.r * 255.0).round() as u8,
            (sc.g * 255.0).round() as u8,
            (sc.b * 255.0).round() as u8,
            sc.a,
            family.replace('"', ""),
            font_px,
            (sc.r * 255.0).round() as u8,
            (sc.g * 255.0).round() as u8,
            (sc.b * 255.0).round() as u8,
        );
        session.css.load_from_data(&css);
        session.view.set_margin_start(x.max(0.0) as i32);
        session.view.set_margin_top(y.max(0.0) as i32);
        session.view.set_size_request(
            ((b.width * zoom).max(60.0)) as i32,
            ((b.height * zoom).max(font_px * 1.6)) as i32,
        );
        session.view.set_left_margin((insets.width * zoom) as i32);
        session.view.set_right_margin((insets.width * zoom) as i32);
        session.view.set_top_margin(2);
    }

    pub fn commit_text_edit(&self) {
        let Some(session) = self.text_edit.borrow_mut().take() else {
            return;
        };
        let buf = session.view.buffer();
        let new_text = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        self.overlay.remove_overlay(&session.view);
        let changed = new_text != session.original_text;
        {
            let mut st = self.lock();
            st.editing_text_id = None;
            if new_text.trim().is_empty() {
                if session.is_new {
                    // Discard the freshly created, still-empty text item.
                    if st.annotations.iter().any(|a| a.id == session.id) {
                        st.annotations.retain(|a| a.id != session.id);
                        st.undo_stack.pop();
                        st.deselect_all();
                    }
                } else if changed {
                    st.push_annotations_undo();
                    st.annotations.retain(|a| a.id != session.id);
                    st.deselect_all();
                }
            } else if changed
                && let Some(idx) = st.annotations.iter().position(|a| a.id == session.id)
            {
                if !session.is_new {
                    st.push_annotations_undo();
                }
                let mut item = st.annotations[idx].clone();
                item.kind = AnnotationKind::Text(new_text.clone());
                item.bounds = grow_text_bounds(&item, &new_text);
                st.annotations[idx] = item;
            }
        }
        self.notify(ChangeKind::Annotations);
    }

    // -------------------------------------------------------------------------
    // Cursor
    // -------------------------------------------------------------------------

    fn update_cursor(&self, hover_handle: Option<&'static str>) {
        let name = if self.space_down.get() {
            "grab"
        } else if let Some(h) = hover_handle {
            h
        } else {
            match &*self.pointer_mode.borrow() {
                PointerMode::Eyedropper(_) => "crosshair",
                PointerMode::Area(_) => "crosshair",
                PointerMode::Normal => match self.tool() {
                    AnnotationToolType::Selection => "default",
                    AnnotationToolType::Text => "text",
                    AnnotationToolType::Mockup => "default",
                    _ => "crosshair",
                },
            }
        };
        self.canvas.set_cursor_from_name(Some(name));
    }

    pub fn set_space_down(&self, down: bool) {
        if self.space_down.get() != down {
            self.space_down.set(down);
            self.update_cursor(None);
        }
    }

    pub fn is_pointer_busy(&self) -> bool {
        !matches!(*self.drag.borrow(), Drag::None)
    }

    pub fn start_eyedropper(&self, cb: impl Fn(Color) + 'static) {
        *self.pointer_mode.borrow_mut() = PointerMode::Eyedropper(Rc::new(cb));
        self.update_cursor(None);
    }

    pub fn start_area_pick(&self, cb: impl Fn(Rect) + 'static) {
        *self.pointer_mode.borrow_mut() = PointerMode::Area(Rc::new(cb));
        self.update_cursor(None);
    }

    pub fn cancel_pointer_mode(&self) {
        *self.pointer_mode.borrow_mut() = PointerMode::Normal;
        *self.drag.borrow_mut() = Drag::None;
        self.update_cursor(None);
        self.canvas.queue_draw();
    }

    fn sample_color_at(&self, p: Point) -> Option<Color> {
        let st = self.lock();
        let img = st.displayed_source_image();
        let sx = f64::from(img.width()) / st.source_logical_size.width.max(1.0);
        let sy = f64::from(img.height()) / st.source_logical_size.height.max(1.0);
        let (px, py) = ((p.x * sx).floor(), (p.y * sy).floor());
        if px < 0.0 || py < 0.0 || px >= f64::from(img.width()) || py >= f64::from(img.height()) {
            return None;
        }
        let pix = img.get_pixel(px as u32, py as u32);
        Some(Color::from_u8(pix[0], pix[1], pix[2], 255))
    }
}

/// Places an image beside the base canvas on `edge`, scaled like `CombineImagesLayout`.
fn stitch_beside_base(base: Rect, size: Size, edge: CombineDropEdge, gap: f64) -> Rect {
    snapshotty_annotate::CombineImagesLayout::beside_bounds(size, edge, base, gap, &[base])
}

fn grow_text_bounds(item: &AnnotationItem, text: &str) -> Rect {
    let b = item.bounds.standardized();
    let font_size = item.properties.font_size.clamp(8.0, 144.0);
    let insets = TextBubbleGeometry::content_insets(item.properties.text_style, font_size);
    let content_w = (b.width - insets.width * 2.0).max(20.0);
    let surface = match cairo::ImageSurface::create(cairo::Format::ARgb32, 4, 4) {
        Ok(s) => s,
        Err(_) => return b,
    };
    let Ok(cr) = cairo::Context::new(&surface) else {
        return b;
    };
    let layout = pangocairo::functions::create_layout(&cr);
    let font_name = if item.properties.font_name.is_empty() {
        "Sans"
    } else {
        &item.properties.font_name
    };
    let mut desc = pango::FontDescription::from_string(font_name);
    desc.set_absolute_size(font_size * f64::from(pango::SCALE));
    layout.set_font_description(Some(&desc));
    layout.set_width((content_w * f64::from(pango::SCALE)) as i32);
    layout.set_wrap(pango::WrapMode::WordChar);
    layout.set_text(text);
    let (_, th) = layout.pixel_size();
    let needed = f64::from(th) + insets.height * 2.0;
    Rect::new(b.x, b.y, b.width, b.height.max(needed))
}

// =============================================================================
// Rendering
// =============================================================================

#[derive(Clone, Copy)]
struct Xf {
    ox: f64,
    oy: f64,
    z: f64,
    sx: f64,
    sy: f64,
}

impl Xf {
    fn to_w(self, p: Point) -> (f64, f64) {
        (
            self.ox + (p.x + self.sx) * self.z,
            self.oy + (p.y + self.sy) * self.z,
        )
    }

    fn to_img(self, x: f64, y: f64) -> Point {
        Point::new(
            (x - self.ox) / self.z - self.sx,
            (y - self.oy) / self.z - self.sy,
        )
    }

    fn rect_w(self, r: Rect) -> (f64, f64, f64, f64) {
        let r = r.standardized();
        let (x, y) = self.to_w(Point::new(r.x, r.y));
        (x, y, r.width * self.z, r.height * self.z)
    }
}

fn build_preview(st: &AnnotateState) -> RgbaImage {
    let src = st.active_source_image();
    let (w, h) = src.dimensions();
    let longest = w.max(h);
    let (small, detail) = if longest > PREVIEW_MAX_DIM {
        let scale = f64::from(PREVIEW_MAX_DIM) / f64::from(longest);
        let nw = ((f64::from(w) * scale).round() as u32).max(1);
        let nh = ((f64::from(h) * scale).round() as u32).max(1);
        (
            image::imageops::resize(src, nw, nh, image::imageops::FilterType::Triangle),
            scale,
        )
    } else {
        (src.clone(), 1.0)
    };
    if st.image_adjustments.is_identity() {
        small
    } else {
        AnnotateImageAdjustmentRenderer::apply_with_detail_scale(
            &small,
            &st.image_adjustments,
            detail,
        )
    }
}

fn draw_checker(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, dark: bool) {
    let (a, b) = if dark {
        ((0.17, 0.18, 0.21), (0.21, 0.22, 0.26))
    } else {
        ((0.86, 0.87, 0.89), (0.93, 0.94, 0.95))
    };
    cr.save().ok();
    cr.rectangle(x, y, w, h);
    cr.clip();
    cr.set_source_rgb(a.0, a.1, a.2);
    let _ = cr.paint();
    cr.set_source_rgb(b.0, b.1, b.2);
    let cell = 10.0;
    let mut row = 0;
    let mut yy = y;
    while yy < y + h {
        let mut col = 0;
        let mut xx = x;
        while xx < x + w {
            if (row + col) % 2 == 0 {
                cr.rectangle(xx, yy, cell, cell);
            }
            xx += cell;
            col += 1;
        }
        yy += cell;
        row += 1;
    }
    let _ = cr.fill();
    cr.restore().ok();
}

fn draw_handle(cr: &cairo::Context, x: f64, y: f64, round: bool) {
    cr.save().ok();
    if round {
        cr.arc(x, y, HANDLE_PX * 0.55, 0.0, std::f64::consts::TAU);
    } else {
        cr.rectangle(
            x - HANDLE_PX * 0.5,
            y - HANDLE_PX * 0.5,
            HANDLE_PX,
            HANDLE_PX,
        );
    }
    cr.set_source_rgb(1.0, 1.0, 1.0);
    let _ = cr.fill_preserve();
    cr.set_source_rgb(0.31, 0.27, 0.9);
    cr.set_line_width(1.5);
    let _ = cr.stroke();
    cr.restore().ok();
}

fn draw_pill(cr: &cairo::Context, text: &str, x: f64, y: f64) {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = pango::FontDescription::from_string("Sans Bold 10");
    desc.set_absolute_size(11.0 * f64::from(pango::SCALE));
    layout.set_font_description(Some(&desc));
    layout.set_text(text);
    let (tw, th) = layout.pixel_size();
    let (pw, ph) = (f64::from(tw) + 14.0, f64::from(th) + 6.0);
    cr.save().ok();
    crate::design_system::rounded_rect_path(cr, x - pw * 0.5, y, pw, ph, ph * 0.5);
    cr.set_source_rgba(0.05, 0.06, 0.09, 0.82);
    let _ = cr.fill();
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.move_to(x - pw * 0.5 + 7.0, y + 3.0);
    pangocairo::functions::show_layout(cr, &layout);
    cr.restore().ok();
}

fn selection_chrome_rect(item: &AnnotationItem) -> Rect {
    item.selection_bounds().standardized()
}

impl EditorCore {
    fn ensure_cache(&self) {
        let st = self.lock();
        let mockup = st.editor_mode == EditorMode::Mockup;
        let mode = if mockup {
            EditorMode::Mockup
        } else {
            EditorMode::Annotate
        };
        let key = (
            self.base_rev.get(),
            if mockup { self.ann_rev.get() } else { 0 },
            mode,
        );
        let mut cache = self.cache.borrow_mut();
        if cache.key == Some(key) {
            return;
        }
        if cache.preview_key != Some(self.base_rev.get()) || cache.preview.is_none() {
            cache.preview = Some(Rc::new(build_preview(&st)));
            cache.preview_key = Some(self.base_rev.get());
        }
        let Some(preview) = cache.preview.clone() else {
            return;
        };
        let log = Size::new(
            st.source_logical_size.width.max(1.0),
            st.source_logical_size.height.max(1.0),
        );
        let crop = if st.is_crop_active {
            None
        } else {
            st.crop_rect
        };
        let mut snapshot = AnnotateRenderSnapshot {
            source_image: (*preview).clone(),
            source_logical_size: log,
            editor_mode: mode,
            is_combine_mode: st.is_combine_mode,
            effective_content_bounds: st.effective_content_bounds(),
            crop_rect: crop,
            annotations: Vec::new(),
            embedded_images: Default::default(),
            effects: st.effects.clone(),
            mockup: None,
        };
        if mockup {
            snapshot.annotations = st.annotations.clone();
            snapshot.embedded_images = st.embedded_images.clone();
            snapshot.mockup = st
                .mockup_transform
                .or_else(|| Some(st.mockup_preset.to_transform(st.effects.shadow)));
        }
        let scale = (
            f64::from(preview.width()) / log.width,
            f64::from(preview.height()) / log.height,
        );
        match snapshotty_annotate::AnnotateExporter::render_final_image(&snapshot) {
            Ok(img) => {
                cache.mockup_total = mockup.then(|| {
                    Size::new(
                        f64::from(img.width()) / scale.0,
                        f64::from(img.height()) / scale.1,
                    )
                });
                cache.surface = rgba_to_cairo_surface(&img).ok();
                cache.scale = scale;
            }
            Err(_) => {
                cache.surface = None;
                cache.mockup_total = None;
                cache.scale = scale;
            }
        }
        cache.key = Some(key);
    }

    fn install_draw(&self) {
        let weak = self.weak();
        self.canvas.set_draw_func(move |_area, cr, w, h| {
            if let Some(core) = weak.upgrade() {
                core.draw(cr, f64::from(w), f64::from(h));
            }
        });
    }

    fn draw(&self, cr: &cairo::Context, w: f64, h: f64) {
        self.ensure_cache();
        let dark = self.ctx.is_dark_mode();
        if dark {
            cr.set_source_rgb(0.075, 0.08, 0.10);
        } else {
            cr.set_source_rgb(0.80, 0.81, 0.84);
        }
        let _ = cr.paint();

        let st = self.lock();
        let cache = self.cache.borrow();
        let mockup = st.editor_mode == EditorMode::Mockup;
        let mut layout = CanvasLayout::compute(&st);
        if mockup && let Some(t) = cache.mockup_total {
            layout.total = t;
            layout.origin = Point::ZERO;
        }
        let (ox, oy, z) = self.view_transform(layout.total, w, h);
        let (sx, sy) = layout.shift();
        let xf = Xf { ox, oy, z, sx, sy };
        let (cw, ch) = (layout.total.width * z, layout.total.height * z);

        // Layer 1: backdrop + transparency checker + drop shadow.
        cr.save().ok();
        crate::design_system::rounded_rect_path(cr, ox - 1.0, oy + 3.0, cw + 2.0, ch + 2.0, 2.0);
        cr.set_source_rgba(0.0, 0.0, 0.0, if dark { 0.45 } else { 0.22 });
        let _ = cr.fill();
        cr.restore().ok();
        draw_checker(cr, ox, oy, cw, ch, dark);

        // Layer 2: effects composite (background, padding, shadow, frame, adjusted source).
        if let Some(surf) = &cache.surface {
            cr.save().ok();
            cr.translate(ox, oy);
            cr.scale(z / cache.scale.0, z / cache.scale.1);
            let _ = cr.set_source_surface(surf, 0.0, 0.0);
            cr.source().set_filter(if z >= 3.0 {
                cairo::Filter::Nearest
            } else {
                cairo::Filter::Good
            });
            let _ = cr.paint();
            cr.restore().ok();
        }

        if mockup {
            return;
        }

        // Layers 3-4: spotlight pass + annotation pass (vector, drawn in image space).
        let preview = cache.preview.clone();
        let blur_items: Vec<AnnotationItem> = st
            .annotations
            .iter()
            .filter(|a| matches!(a.kind, AnnotationKind::Blur(_)))
            .cloned()
            .collect();
        let mut renderer = AnnotationRenderer::new(
            preview.as_deref(),
            st.source_logical_size,
            &st.embedded_images,
        );
        renderer.source_image_origin = Point::new(sx, sy);
        renderer.magnifier_blur_items = blur_items;
        renderer.editing_text_id = st.editing_text_id;
        let crop = if st.is_crop_active {
            None
        } else {
            st.crop_rect
        };

        cr.save().ok();
        cr.translate(ox, oy);
        cr.scale(z, z);
        let spotlights: Vec<AnnotationItem> = st
            .annotations
            .iter()
            .filter(|a| matches!(a.kind, AnnotationKind::Spotlight))
            .map(|a| a.translated_by(sx, sy))
            .collect();
        if !spotlights.is_empty() {
            let _ = renderer.draw_spotlight_overlay(
                cr,
                &spotlights,
                Rect::new(
                    layout.origin.x,
                    layout.origin.y,
                    layout.effective.width,
                    layout.effective.height,
                ),
            );
        }
        for item in AnnotationItem::render_ordered(&st.annotations) {
            if matches!(item.kind, AnnotationKind::Spotlight) {
                continue;
            }
            if let Some(c) = crop
                && item.render_bounds().intersection(c).is_none()
            {
                continue;
            }
            let _ = renderer.draw(cr, &item.translated_by(sx, sy));
        }

        // Layer 6: in-progress creation preview.
        if let Drag::Draw {
            tool,
            start,
            current,
            path,
        } = &*self.drag.borrow()
        {
            let mut cctx: AnnotationCreationContext = st.creation_context.clone();
            cctx.active_annotation_bounds = st.effective_content_bounds();
            cctx.counter_value = st.next_counter_value;
            if let Some(item) = AnnotationFactory::create(*tool, *start, *current, path, &cctx) {
                let _ = renderer.draw(cr, &item.translated_by(sx, sy));
            } else if *tool == AnnotationToolType::Text {
                let r = Rect::from_points(*start, *current);
                cr.save().ok();
                cr.set_source_rgba(0.31, 0.27, 0.9, 0.9);
                cr.set_line_width(1.5 / z);
                cr.set_dash(&[4.0 / z, 3.0 / z], 0.0);
                cr.rectangle(r.x + sx, r.y + sy, r.width, r.height);
                let _ = cr.stroke();
                cr.restore().ok();
            }
        }
        cr.restore().ok();

        // Dim everything outside the exported canvas so clipping is visible.
        cr.save().ok();
        cr.set_fill_rule(cairo::FillRule::EvenOdd);
        cr.rectangle(0.0, 0.0, w, h);
        cr.rectangle(ox, oy, cw, ch);
        if dark {
            cr.set_source_rgba(0.075, 0.08, 0.10, 0.72);
        } else {
            cr.set_source_rgba(0.80, 0.81, 0.84, 0.72);
        }
        let _ = cr.fill();
        cr.restore().ok();

        // Layers 5 & 7: selection chrome, crop / cut-out / marquee overlays (widget space).
        if st.is_crop_active
            && let Some(crop_rect) = st.crop_rect
        {
            self.draw_crop_overlay(cr, &xf, crop_rect, &layout);
        }
        if self.show_chrome.get() && !st.is_crop_active {
            let editing = st.editing_text_id;
            let selected: Vec<&AnnotationItem> = st
                .annotations
                .iter()
                .filter(|a| st.selected_annotation_ids.contains(&a.id))
                .collect();
            for item in &selected {
                let (x, y, rw, rh) = xf.rect_w(selection_chrome_rect(item));
                cr.save().ok();
                cr.set_source_rgba(0.39, 0.4, 0.95, 0.95);
                cr.set_line_width(1.25);
                cr.set_dash(&[5.0, 3.0], 0.0);
                cr.rectangle(x - 2.0, y - 2.0, rw + 4.0, rh + 4.0);
                let _ = cr.stroke();
                cr.restore().ok();
            }
            if selected.len() == 1 && editing != Some(selected[0].id) {
                for ((pt, _), round) in handle_points(selected[0]) {
                    let (hx, hy) = xf.to_w(pt);
                    draw_handle(cr, hx, hy, round);
                }
            }
        }
        match &*self.drag.borrow() {
            Drag::Marquee { start, current, .. } => {
                let (x, y, rw, rh) = xf.rect_w(Rect::from_points(*start, *current));
                cr.save().ok();
                cr.rectangle(x, y, rw, rh);
                cr.set_source_rgba(0.39, 0.4, 0.95, 0.16);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(0.39, 0.4, 0.95, 0.9);
                cr.set_line_width(1.0);
                let _ = cr.stroke();
                cr.restore().ok();
            }
            Drag::Area { start, current } => {
                let r = Rect::from_points(*start, *current);
                let (x, y, rw, rh) = xf.rect_w(r);
                cr.save().ok();
                cr.rectangle(x, y, rw, rh);
                cr.set_source_rgba(0.2, 0.7, 1.0, 0.14);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(0.2, 0.7, 1.0, 0.95);
                cr.set_line_width(1.5);
                cr.set_dash(&[6.0, 4.0], 0.0);
                let _ = cr.stroke();
                cr.restore().ok();
            }
            Drag::CutOut { start, current } => {
                let orientation = self.cutout_orientation.get();
                let drag_rect = Rect::from_points(*start, *current);
                if let Some(strip) =
                    snapshotty_annotate::AnnotateCutOutTransform::full_crossing_strip(
                        drag_rect,
                        st.source_logical_size,
                        orientation,
                    )
                {
                    let (x, y, rw, rh) = xf.rect_w(strip);
                    cr.save().ok();
                    cr.rectangle(x, y, rw, rh);
                    if self.cutout_mode.get() == CutOutMode::Remove {
                        cr.set_source_rgba(0.95, 0.25, 0.25, 0.28);
                    } else {
                        cr.set_source_rgba(0.25, 0.6, 0.95, 0.28);
                    }
                    let _ = cr.fill_preserve();
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
                    cr.set_line_width(1.5);
                    cr.set_dash(&[7.0, 4.0], 0.0);
                    let _ = cr.stroke();
                    cr.restore().ok();
                }
            }
            _ => {}
        }
        if let Some(status) = self.status.borrow().as_ref() {
            draw_pill(cr, status, w * 0.5, 14.0);
        }
        if matches!(&*self.pointer_mode.borrow(), PointerMode::Eyedropper(_)) {
            draw_pill(
                cr,
                "Click anywhere on the image to pick a color  ·  Esc to cancel",
                w * 0.5,
                14.0,
            );
        }
        if matches!(&*self.pointer_mode.borrow(), PointerMode::Area(_)) {
            draw_pill(
                cr,
                "Drag to select an area  ·  Esc to cancel",
                w * 0.5,
                14.0,
            );
        }
    }

    fn draw_crop_overlay(&self, cr: &cairo::Context, xf: &Xf, crop: Rect, layout: &CanvasLayout) {
        let (cx, cy, cw, ch) = xf.rect_w(crop);
        let (bx, by, bw, bh) = xf.rect_w(layout.effective);
        cr.save().ok();
        cr.set_fill_rule(cairo::FillRule::EvenOdd);
        cr.rectangle(bx, by, bw, bh);
        cr.rectangle(cx, cy, cw, ch);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.58);
        let _ = cr.fill();
        cr.restore().ok();

        cr.save().ok();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
        cr.set_line_width(1.5);
        cr.rectangle(cx, cy, cw, ch);
        let _ = cr.stroke();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.35);
        cr.set_line_width(1.0);
        for i in 1..3 {
            let f = f64::from(i) / 3.0;
            cr.move_to(cx + cw * f, cy);
            cr.line_to(cx + cw * f, cy + ch);
            cr.move_to(cx, cy + ch * f);
            cr.line_to(cx + cw, cy + ch * f);
        }
        let _ = cr.stroke();
        cr.restore().ok();
        for hdl in Handle::ALL {
            let p = hdl.position(crop);
            let (hx, hy) = xf.to_w(p);
            draw_handle(cr, hx, hy, false);
        }
        draw_pill(
            cr,
            &format!(
                "{} × {}",
                crop.width.round() as i64,
                crop.height.round() as i64
            ),
            cx + cw * 0.5,
            cy + ch + 10.0,
        );
    }
}

/// Handle anchor points (image space) for a single selected item: `(point, is_round)`.
fn handle_points(item: &AnnotationItem) -> Vec<((Point, ()), bool)> {
    match &item.kind {
        AnnotationKind::Arrow(g) => {
            let mut v = vec![((g.start, ()), true), ((g.end, ()), true)];
            if let Some(cp) = g.resolved_control_point() {
                v.push(((cp, ()), true));
            }
            v
        }
        AnnotationKind::Line { start, end } => vec![((*start, ()), true), ((*end, ()), true)],
        AnnotationKind::Path(_) | AnnotationKind::Highlight(_) | AnnotationKind::Measurement(_) => {
            Vec::new()
        }
        _ => {
            let r = item.resize_bounds();
            Handle::ALL
                .iter()
                .map(|h| ((h.position(r), ()), false))
                .collect()
        }
    }
}

// =============================================================================
// Input handling
// =============================================================================

fn mods_shift(state: gdk::ModifierType) -> bool {
    state.contains(gdk::ModifierType::SHIFT_MASK)
}

impl EditorCore {
    fn xf(&self) -> Xf {
        let (layout, _) = self.current_layout();
        let (w, h) = (
            f64::from(self.canvas.width().max(1)),
            f64::from(self.canvas.height().max(1)),
        );
        let (ox, oy, z) = self.view_transform(layout.total, w, h);
        let (sx, sy) = layout.shift();
        Xf { ox, oy, z, sx, sy }
    }

    fn install_controllers(&self) {
        // Primary button drag (tools, selection, crop, cut-out).
        let primary = gtk4::GestureDrag::new();
        primary.set_button(1);
        let origin = Rc::new(Cell::new((0.0f64, 0.0f64)));
        {
            let weak = self.weak();
            let origin = origin.clone();
            primary.connect_drag_begin(move |g, x, y| {
                let Some(core) = weak.upgrade() else { return };
                origin.set((x, y));
                let state = g.current_event_state();
                core.canvas.grab_focus();
                core.on_press(x, y, state);
            });
        }
        {
            let weak = self.weak();
            let origin = origin.clone();
            primary.connect_drag_update(move |g, dx, dy| {
                let Some(core) = weak.upgrade() else { return };
                let (ox, oy) = origin.get();
                core.on_motion(ox + dx, oy + dy, (dx, dy), g.current_event_state());
            });
        }
        {
            let weak = self.weak();
            let origin = origin.clone();
            primary.connect_drag_end(move |g, dx, dy| {
                let Some(core) = weak.upgrade() else { return };
                let (ox, oy) = origin.get();
                core.on_release(ox + dx, oy + dy, g.current_event_state());
            });
        }
        self.canvas.add_controller(primary);

        // Double click (text edit, crop apply).
        let clicks = gtk4::GestureClick::new();
        clicks.set_button(1);
        {
            let weak = self.weak();
            clicks.connect_pressed(move |_, n, x, y| {
                if n == 2
                    && let Some(core) = weak.upgrade()
                {
                    if let Some(c) = weak.upgrade() {
                        c.on_double_click(x, y);
                    }
                    let _ = core;
                }
            });
        }
        self.canvas.add_controller(clicks);

        // Middle-button pan.
        let middle = gtk4::GestureDrag::new();
        middle.set_button(2);
        {
            let weak = self.weak();
            middle.connect_drag_begin(move |_, _, _| {
                if let Some(core) = weak.upgrade() {
                    let pan = core.view.borrow().pan;
                    let mut v = core.view.borrow_mut();
                    v.fit = false;
                    drop(v);
                    *core.drag.borrow_mut() = Drag::Pan { start_pan: pan };
                    core.canvas.set_cursor_from_name(Some("grabbing"));
                }
            });
        }
        {
            let weak = self.weak();
            middle.connect_drag_update(move |_, dx, dy| {
                if let Some(core) = weak.upgrade() {
                    core.pan_update(dx, dy);
                }
            });
        }
        {
            let weak = self.weak();
            middle.connect_drag_end(move |_, _, _| {
                if let Some(core) = weak.upgrade() {
                    *core.drag.borrow_mut() = Drag::None;
                    core.update_cursor(None);
                }
            });
        }
        self.canvas.add_controller(middle);

        // Pointer motion (hover cursor + paste anchor).
        let motion = gtk4::EventControllerMotion::new();
        {
            let weak = self.weak();
            motion.connect_motion(move |_, x, y| {
                if let Some(core) = weak.upgrade() {
                    core.on_hover(x, y);
                }
            });
        }
        self.canvas.add_controller(motion);

        // Scroll: Ctrl+wheel zoom, wheel pan.
        let scroll = gtk4::EventControllerScroll::new(
            gtk4::EventControllerScrollFlags::BOTH_AXES | gtk4::EventControllerScrollFlags::KINETIC,
        );
        {
            let weak = self.weak();
            scroll.connect_scroll(move |c, dx, dy| {
                let Some(core) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let state = c.current_event_state();
                if state.contains(gdk::ModifierType::CONTROL_MASK) {
                    let factor = (-dy * 0.12).exp();
                    let (px, py) = core.pointer_widget();
                    core.set_zoom_at(core.zoom() * factor, Some((px, py)));
                } else {
                    let (mut ddx, mut ddy) = (dx * 24.0, dy * 24.0);
                    if state.contains(gdk::ModifierType::SHIFT_MASK) && ddx == 0.0 {
                        ddx = ddy;
                        ddy = 0.0;
                    }
                    {
                        let mut v = core.view.borrow_mut();
                        v.fit = false;
                        v.pan = Point::new(v.pan.x - ddx, v.pan.y - ddy);
                    }
                    core.notify(ChangeKind::Ui);
                }
                glib::Propagation::Stop
            });
        }
        self.canvas.add_controller(scroll);

        // Pinch zoom.
        let pinch = gtk4::GestureZoom::new();
        let pinch_start = Rc::new(Cell::new(1.0f64));
        {
            let weak = self.weak();
            let ps = pinch_start.clone();
            pinch.connect_begin(move |_, _| {
                if let Some(core) = weak.upgrade() {
                    ps.set(core.zoom());
                }
            });
        }
        {
            let weak = self.weak();
            let ps = pinch_start.clone();
            pinch.connect_scale_changed(move |g, scale| {
                if let Some(core) = weak.upgrade() {
                    let anchor = g.bounding_box_center();
                    core.set_zoom_at(ps.get() * scale, anchor);
                }
            });
        }
        self.canvas.add_controller(pinch);

        // Drag-and-drop of image files / textures onto the canvas.
        let file_drop = gtk4::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        {
            let weak = self.weak();
            file_drop.connect_drop(move |_, value, x, y| {
                let Some(core) = weak.upgrade() else {
                    return false;
                };
                let Ok(list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let at = core.widget_to_image(x, y);
                let mut any = false;
                for f in list.files() {
                    if let Some(p) = f.path() {
                        match core.add_embedded_image_file(&p, Some(at)) {
                            Ok(_) => any = true,
                            Err(e) => core.set_status(Some(e.to_string())),
                        }
                    }
                }
                any
            });
        }
        self.canvas.add_controller(file_drop);
        let tex_drop = gtk4::DropTarget::new(gdk::Texture::static_type(), gdk::DragAction::COPY);
        {
            let weak = self.weak();
            tex_drop.connect_drop(move |_, value, x, y| {
                let Some(core) = weak.upgrade() else {
                    return false;
                };
                let Ok(tex) = value.get::<gdk::Texture>() else {
                    return false;
                };
                let Some(img) = texture_to_rgba(&tex) else {
                    return false;
                };
                let at = core.widget_to_image(x, y);
                core.add_embedded_image(img, Some(at));
                true
            });
        }
        self.canvas.add_controller(tex_drop);
    }

    fn pointer_widget(&self) -> (f64, f64) {
        let p = self.pointer.get();
        let (x, y) = self.image_to_widget(p);
        if x.is_finite() && y.is_finite() {
            (x, y)
        } else {
            (
                f64::from(self.canvas.width()) * 0.5,
                f64::from(self.canvas.height()) * 0.5,
            )
        }
    }

    fn pan_update(&self, dx: f64, dy: f64) {
        let start = match &*self.drag.borrow() {
            Drag::Pan { start_pan } => *start_pan,
            _ => return,
        };
        self.view.borrow_mut().pan = Point::new(start.x + dx, start.y + dy);
        self.notify(ChangeKind::Ui);
    }

    fn on_hover(&self, wx: f64, wy: f64) {
        let xf = self.xf();
        self.pointer.set(xf.to_img(wx, wy));
        if self.is_pointer_busy() || self.space_down.get() {
            return;
        }
        let hover = self.hover_cursor(&xf, wx, wy);
        self.update_cursor(hover);
    }

    fn hover_cursor(&self, xf: &Xf, wx: f64, wy: f64) -> Option<&'static str> {
        let st = self.lock();
        if st.is_crop_active
            && let Some(crop) = st.crop_rect
        {
            if let Some(h) = Self::hit_rect_handle(xf, crop, wx, wy) {
                return Some(h.cursor());
            }
            if crop.contains_point(xf.to_img(wx, wy)) {
                return Some("move");
            }
            return None;
        }
        if st.selected_annotation_ids.len() == 1
            && let Some(item) = st
                .annotations
                .iter()
                .find(|a| Some(a.id) == st.selected_annotation_id)
        {
            for (i, ((p, _), _)) in handle_points(item).iter().enumerate() {
                let (hx, hy) = xf.to_w(*p);
                if (hx - wx).hypot(hy - wy) <= HANDLE_PX {
                    return Some(match &item.kind {
                        AnnotationKind::Arrow(_) | AnnotationKind::Line { .. } => "pointer",
                        _ => Handle::ALL[i.min(7)].cursor(),
                    });
                }
            }
        }
        if st.selected_tool == AnnotationToolType::Selection {
            let tol = HIT_TOLERANCE_PX / xf.z;
            if st.hit_test_annotation(xf.to_img(wx, wy), tol).is_some() {
                return Some("move");
            }
        }
        None
    }

    fn hit_rect_handle(xf: &Xf, r: Rect, wx: f64, wy: f64) -> Option<Handle> {
        Handle::ALL.into_iter().find(|h| {
            let (hx, hy) = xf.to_w(h.position(r));
            (hx - wx).abs() <= HANDLE_PX && (hy - wy).abs() <= HANDLE_PX
        })
    }

    fn constrain(tool: AnnotationToolType, start: Point, p: Point, shift: bool) -> Point {
        if !shift {
            return p;
        }
        let (dx, dy) = (p.x - start.x, p.y - start.y);
        match tool {
            AnnotationToolType::Rectangle
            | AnnotationToolType::FilledRectangle
            | AnnotationToolType::Oval
            | AnnotationToolType::Spotlight
            | AnnotationToolType::Blur
            | AnnotationToolType::Stamp => {
                let side = dx.abs().max(dy.abs());
                Point::new(start.x + side.copysign(dx), start.y + side.copysign(dy))
            }
            AnnotationToolType::Line | AnnotationToolType::Arrow => {
                let ang = dy.atan2(dx);
                let step = std::f64::consts::FRAC_PI_4;
                let snapped = (ang / step).round() * step;
                let len = dx.hypot(dy);
                Point::new(start.x + len * snapped.cos(), start.y + len * snapped.sin())
            }
            _ => p,
        }
    }

    fn on_press(self: &Rc<Self>, wx: f64, wy: f64, state: gdk::ModifierType) {
        *self.drag_pushed_cell().borrow_mut() = false;
        if self.is_text_editing() {
            self.commit_text_edit();
        }
        let xf = self.xf();
        let p = xf.to_img(wx, wy);
        self.pointer.set(p);

        if self.space_down.get() {
            let pan = self.view.borrow().pan;
            self.view.borrow_mut().fit = false;
            *self.drag.borrow_mut() = Drag::Pan { start_pan: pan };
            self.canvas.set_cursor_from_name(Some("grabbing"));
            return;
        }

        let mode = self.pointer_mode.borrow().clone();
        match mode {
            PointerMode::Eyedropper(cb) => {
                if let Some(c) = self.sample_color_at(p) {
                    cb(c);
                }
                self.cancel_pointer_mode();
                return;
            }
            PointerMode::Area(_) => {
                *self.drag.borrow_mut() = Drag::Area {
                    start: p,
                    current: p,
                };
                return;
            }
            PointerMode::Normal => {}
        }

        let (tool, mockup, crop_active, crop_rect) = {
            let st = self.lock();
            (
                st.selected_tool,
                st.editor_mode == EditorMode::Mockup,
                st.is_crop_active,
                st.crop_rect,
            )
        };

        if mockup {
            let pan = self.view.borrow().pan;
            self.view.borrow_mut().fit = false;
            *self.drag.borrow_mut() = Drag::Pan { start_pan: pan };
            return;
        }

        if crop_active && let Some(rect) = crop_rect {
            let handle = Self::hit_rect_handle(&xf, rect, wx, wy);
            if handle.is_some() || rect.contains_point(p) {
                *self.drag.borrow_mut() = Drag::Crop {
                    handle,
                    start: p,
                    original: rect,
                };
            } else {
                let bounds = self.lock().source_image_bounds();
                let start = clamp_point(p, bounds);
                self.lock().crop_rect = Some(Rect::new(start.x, start.y, 1.0, 1.0));
                *self.drag.borrow_mut() = Drag::Crop {
                    handle: Some(Handle::BottomRight),
                    start,
                    original: Rect::new(start.x, start.y, 1.0, 1.0),
                };
            }
            return;
        }

        if tool == AnnotationToolType::CutOut {
            *self.drag.borrow_mut() = Drag::CutOut {
                start: p,
                current: p,
            };
            return;
        }

        let shift = mods_shift(state);
        let tol = HIT_TOLERANCE_PX / xf.z;

        // Handles of the single selected item take priority.
        let selected_single = {
            let st = self.lock();
            if st.selected_annotation_ids.len() == 1 {
                st.annotations
                    .iter()
                    .find(|a| Some(a.id) == st.selected_annotation_id)
                    .cloned()
            } else {
                None
            }
        };
        if let Some(item) = &selected_single {
            let pts = handle_points(item);
            for (i, ((hp, _), _)) in pts.iter().enumerate() {
                let (hx, hy) = xf.to_w(*hp);
                if (hx - wx).hypot(hy - wy) <= HANDLE_PX {
                    match &item.kind {
                        AnnotationKind::Arrow(_) | AnnotationKind::Line { .. } => {
                            let kind = match i {
                                0 => EndpointKind::Start,
                                1 => EndpointKind::End,
                                _ => EndpointKind::Control,
                            };
                            *self.drag.borrow_mut() = Drag::Endpoint {
                                kind,
                                original: item.clone(),
                            };
                        }
                        _ => {
                            *self.drag.borrow_mut() = Drag::Resize {
                                handle: Handle::ALL[i.min(7)],
                                original: item.clone(),
                                start: p,
                            };
                        }
                    }
                    return;
                }
            }
        }

        if tool == AnnotationToolType::Selection {
            let hit = self.lock().hit_test_annotation(p, tol);
            if let Some(id) = hit {
                {
                    let mut st = self.lock();
                    if shift {
                        st.toggle_selection(id);
                    } else if !st.selected_annotation_ids.contains(&id) {
                        st.select_single(Some(id));
                    }
                }
                self.begin_move(p);
                self.notify(ChangeKind::Ui);
            } else {
                if !shift {
                    self.lock().deselect_all();
                    self.notify(ChangeKind::Ui);
                }
                *self.drag.borrow_mut() = Drag::Marquee {
                    start: p,
                    current: p,
                    additive: shift,
                };
            }
            return;
        }

        // Drawing tools: an existing item's edge grabs the pointer first.
        let edge_hit = {
            let st = self.lock();
            if tool == AnnotationToolType::Text {
                st.hit_test_annotation(p, tol).filter(|id| {
                    st.annotations
                        .iter()
                        .any(|a| a.id == *id && matches!(a.kind, AnnotationKind::Text(_)))
                })
            } else {
                st.hit_test_annotation_edge(p, tol)
            }
        };
        if let Some(id) = edge_hit {
            self.lock().select_single(Some(id));
            self.begin_move(p);
            self.notify(ChangeKind::Ui);
            return;
        }

        if !self.lock().selected_annotation_ids.is_empty() {
            self.lock().deselect_all();
            self.notify(ChangeKind::Ui);
        }
        *self.drag.borrow_mut() = Drag::Draw {
            tool,
            start: p,
            current: p,
            path: vec![p],
        };
    }

    fn begin_move(&self, p: Point) {
        let originals = self.selected_items();
        *self.drag.borrow_mut() = Drag::Move {
            start: p,
            originals,
            moved: false,
        };
    }

    fn drag_pushed_cell(&self) -> &RefCell<bool> {
        &self.drag_pushed
    }

    fn push_undo_once(&self) {
        let mut pushed = self.drag_pushed.borrow_mut();
        if !*pushed {
            *pushed = true;
            self.lock().push_annotations_undo();
        }
    }

    fn on_motion(&self, wx: f64, wy: f64, offset: (f64, f64), state: gdk::ModifierType) {
        let xf = self.xf();
        let p = xf.to_img(wx, wy);
        self.pointer.set(p);
        let shift = mods_shift(state);
        let drag = self.drag.borrow().clone();
        match drag {
            Drag::None => {}
            Drag::Pan { start_pan } => {
                self.view.borrow_mut().pan =
                    Point::new(start_pan.x + offset.0, start_pan.y + offset.1);
                self.notify(ChangeKind::Ui);
            }
            Drag::Draw {
                tool, start, path, ..
            } => {
                let cur = Self::constrain(tool, start, p, shift);
                let mut path = path;
                if matches!(
                    tool,
                    AnnotationToolType::Pencil | AnnotationToolType::Highlighter
                ) {
                    if path.last().is_none_or(|l| l.distance_to(p) > 1.5 / xf.z) {
                        path.push(p);
                    }
                } else {
                    path = vec![start, cur];
                }
                *self.drag.borrow_mut() = Drag::Draw {
                    tool,
                    start,
                    current: cur,
                    path,
                };
                self.canvas.queue_draw();
            }
            Drag::Move {
                start,
                originals,
                moved,
            } => {
                let (dx, dy) = (p.x - start.x, p.y - start.y);
                let threshold = 2.5 / xf.z;
                let mut moved = moved;
                if !moved && dx.hypot(dy) > threshold {
                    moved = true;
                    self.push_undo_once();
                }
                if moved {
                    let (mut dx, mut dy) = (dx, dy);
                    if shift {
                        if dx.abs() > dy.abs() {
                            dy = 0.0;
                        } else {
                            dx = 0.0;
                        }
                    }
                    {
                        let mut st = self.lock();
                        for orig in &originals {
                            if let Some(slot) = st.annotations.iter_mut().find(|a| a.id == orig.id)
                            {
                                *slot = orig.translated_by(dx, dy);
                            }
                        }
                    }
                    *self.drag.borrow_mut() = Drag::Move {
                        start,
                        originals,
                        moved,
                    };
                    self.notify(ChangeKind::Annotations);
                } else {
                    *self.drag.borrow_mut() = Drag::Move {
                        start,
                        originals,
                        moved,
                    };
                }
            }
            Drag::Resize {
                handle,
                original,
                start,
            } => {
                self.push_undo_once();
                let (dx, dy) = (p.x - start.x, p.y - start.y);
                let new_bounds = handle.apply(original.resize_bounds(), dx, dy, shift);
                let resized = original.applying_resize_bounds(new_bounds);
                {
                    let mut st = self.lock();
                    if let Some(slot) = st.annotations.iter_mut().find(|a| a.id == original.id) {
                        *slot = resized;
                    }
                }
                self.notify(ChangeKind::Annotations);
            }
            Drag::Endpoint { kind, original } => {
                self.push_undo_once();
                let mut item = original.clone();
                match &mut item.kind {
                    AnnotationKind::Arrow(g) => {
                        let target = if shift && kind != EndpointKind::Control {
                            let anchor = if kind == EndpointKind::Start {
                                g.end
                            } else {
                                g.start
                            };
                            Self::constrain(AnnotationToolType::Arrow, anchor, p, true)
                        } else {
                            p
                        };
                        let ng = match kind {
                            EndpointKind::Start => g.with_endpoints(target, g.end),
                            EndpointKind::End => g.with_endpoints(g.start, target),
                            EndpointKind::Control => g.with_control_point(p),
                        };
                        item.bounds = ng.bounds();
                        *g = ng;
                    }
                    AnnotationKind::Line { start, end } => {
                        match kind {
                            EndpointKind::Start => {
                                *start = Self::constrain(AnnotationToolType::Line, *end, p, shift);
                            }
                            _ => {
                                *end = Self::constrain(AnnotationToolType::Line, *start, p, shift);
                            }
                        }
                        item.bounds = Rect::from_points(*start, *end);
                    }
                    _ => {}
                }
                {
                    let mut st = self.lock();
                    if let Some(slot) = st.annotations.iter_mut().find(|a| a.id == original.id) {
                        *slot = item;
                    }
                }
                self.notify(ChangeKind::Annotations);
            }
            Drag::Marquee {
                start, additive, ..
            } => {
                *self.drag.borrow_mut() = Drag::Marquee {
                    start,
                    current: p,
                    additive,
                };
                let rect = Rect::from_points(start, p);
                {
                    let mut st = self.lock();
                    let hits: Vec<Uuid> = st
                        .annotations
                        .iter()
                        .filter(|a| a.selection_bounds().intersection(rect).is_some())
                        .map(|a| a.id)
                        .collect();
                    if !additive {
                        st.selected_annotation_ids.clear();
                    }
                    for id in &hits {
                        st.selected_annotation_ids.insert(*id);
                    }
                    st.selected_annotation_id = hits.last().copied().or(st.selected_annotation_id);
                    if st.selected_annotation_ids.is_empty() {
                        st.selected_annotation_id = None;
                    }
                }
                self.notify(ChangeKind::Ui);
            }
            Drag::Crop {
                handle,
                start,
                original,
            } => {
                let mut st = self.lock();
                let bounds = st.source_image_bounds();
                let (dx, dy) = (p.x - start.x, p.y - start.y);
                let tol = 7.0 / xf.z;
                let new_rect = match handle {
                    None => {
                        let mut r = Rect::new(
                            original.x + dx,
                            original.y + dy,
                            original.width,
                            original.height,
                        );
                        r.x = r.x.clamp(
                            bounds.min_x(),
                            (bounds.max_x() - r.width).max(bounds.min_x()),
                        );
                        r.y = r.y.clamp(
                            bounds.min_y(),
                            (bounds.max_y() - r.height).max(bounds.min_y()),
                        );
                        r
                    }
                    Some(h) => {
                        let mut r = h.apply(original, dx, dy, shift);
                        let (mut x0, mut y0, mut x1, mut y1) =
                            (r.min_x(), r.min_y(), r.max_x(), r.max_y());
                        let (ml, mr, mt, mb) = match h {
                            Handle::TopLeft => (true, false, true, false),
                            Handle::Top => (false, false, true, false),
                            Handle::TopRight => (false, true, true, false),
                            Handle::Right => (false, true, false, false),
                            Handle::BottomRight => (false, true, false, true),
                            Handle::Bottom => (false, false, false, true),
                            Handle::BottomLeft => (true, false, false, true),
                            Handle::Left => (true, false, false, false),
                        };
                        if ml {
                            x0 = st.snap_crop_edge(x0, false, tol);
                        }
                        if mr {
                            x1 = st.snap_crop_edge(x1, false, tol);
                        }
                        if mt {
                            y0 = st.snap_crop_edge(y0, true, tol);
                        }
                        if mb {
                            y1 = st.snap_crop_edge(y1, true, tol);
                        }
                        x0 = x0.clamp(bounds.min_x(), bounds.max_x());
                        x1 = x1.clamp(bounds.min_x(), bounds.max_x());
                        y0 = y0.clamp(bounds.min_y(), bounds.max_y());
                        y1 = y1.clamp(bounds.min_y(), bounds.max_y());
                        r = Rect::new(
                            x0.min(x1),
                            y0.min(y1),
                            (x1 - x0).abs().max(1.0),
                            (y1 - y0).abs().max(1.0),
                        );
                        r
                    }
                };
                st.crop_rect = Some(new_rect);
                drop(st);
                self.notify(ChangeKind::Ui);
            }
            Drag::CutOut { start, .. } => {
                *self.drag.borrow_mut() = Drag::CutOut { start, current: p };
                self.canvas.queue_draw();
            }
            Drag::Area { start, .. } => {
                *self.drag.borrow_mut() = Drag::Area { start, current: p };
                self.canvas.queue_draw();
            }
            Drag::Combine { .. } => {}
        }
    }

    fn on_release(self: &Rc<Self>, wx: f64, wy: f64, state: gdk::ModifierType) {
        let xf = self.xf();
        let p = xf.to_img(wx, wy);
        let drag = std::mem::replace(&mut *self.drag.borrow_mut(), Drag::None);
        let shift = mods_shift(state);
        match drag {
            Drag::Draw {
                tool,
                start,
                current,
                path,
            } => {
                let end = Self::constrain(
                    tool,
                    start,
                    if current == start { p } else { current },
                    shift,
                );
                self.finish_draw(tool, start, end, path, xf.z);
            }
            Drag::Pan { .. } => self.update_cursor(None),
            Drag::CutOut { start, .. } => {
                if start.distance_to(p) * xf.z > 4.0 {
                    let rect = Rect::from_points(start, p);
                    if !self.apply_cutout_strip(rect) {
                        self.set_status(Some(
                            "Cut-out region is too small or covers the whole image".to_string(),
                        ));
                        let weak = self.weak();
                        glib::timeout_add_local_once(Duration::from_millis(2200), move || {
                            if let Some(c) = weak.upgrade() {
                                c.set_status(None);
                            }
                        });
                    }
                }
                self.canvas.queue_draw();
            }
            Drag::Area { start, .. } => {
                let rect = Rect::from_points(start, p);
                let mode =
                    std::mem::replace(&mut *self.pointer_mode.borrow_mut(), PointerMode::Normal);
                if let PointerMode::Area(cb) = mode
                    && rect.width * xf.z > 4.0
                    && rect.height * xf.z > 4.0
                {
                    cb(rect);
                }
                self.update_cursor(None);
                self.canvas.queue_draw();
            }
            Drag::Move { .. } | Drag::Resize { .. } | Drag::Endpoint { .. } => {
                self.notify(ChangeKind::Annotations);
            }
            Drag::Marquee { .. } | Drag::Crop { .. } | Drag::Combine { .. } | Drag::None => {
                self.notify(ChangeKind::Ui);
            }
        }
    }

    fn finish_draw(
        self: &Rc<Self>,
        tool: AnnotationToolType,
        start: Point,
        end: Point,
        path: Vec<Point>,
        zoom: f64,
    ) {
        let dragged = start.distance_to(end) * zoom;
        if tool_requires_drag_to_create(tool)
            && dragged < 3.0
            && !matches!(
                tool,
                AnnotationToolType::Pencil | AnnotationToolType::Highlighter
            )
        {
            return;
        }
        match tool {
            AnnotationToolType::Text => self.create_text_item(start, end, dragged),
            AnnotationToolType::Measure => {
                let prefs = self.ctx.prefs();
                let tolerance = self.ctx.prefs().capture.screen_ruler_edge_tolerance;
                let axis = match prefs.annotate.measure_axis {
                    snapshotty_config::MeasureAxis::Horizontal => {
                        snapshotty_measure::MeasureAxis::Horizontal
                    }
                    snapshotty_config::MeasureAxis::Vertical => {
                        snapshotty_measure::MeasureAxis::Vertical
                    }
                    snapshotty_config::MeasureAxis::Both => snapshotty_measure::MeasureAxis::Both,
                };
                let unit = match prefs.annotate.measure_unit {
                    snapshotty_config::MeasureUnit::Pixels => {
                        snapshotty_measure::MeasureUnit::Pixels
                    }
                    snapshotty_config::MeasureUnit::Points => {
                        snapshotty_measure::MeasureUnit::Points
                    }
                };
                let res = self.lock().measure_span_at(start, axis, tolerance, unit);
                match res {
                    Ok(_) => self.notify(ChangeKind::Annotations),
                    Err(e) => self.set_status(Some(format!("Measure failed: {e}"))),
                }
            }
            AnnotationToolType::Highlighter
                if path.len() >= 2 && self.ctx.prefs().annotate.highlighter_text_snapping =>
            {
                let core = self.clone();
                self.with_ocr_layout(move |res| {
                    let created = match res {
                        Ok(layout) => {
                            let ids = core.lock().apply_highlighter_text_snap(
                                start,
                                end,
                                &path,
                                &layout.lines,
                                &layout.blocks,
                                8.0,
                            );
                            !ids.is_empty()
                        }
                        Err(_) => false,
                    };
                    if !created {
                        core.lock()
                            .create_annotation_with_tool(tool, start, end, &path);
                    }
                    core.after_create();
                });
            }
            _ => {
                let id = self
                    .lock()
                    .create_annotation_with_tool(tool, start, end, &path);
                if id.is_some() {
                    self.after_create();
                }
            }
        }
    }

    fn after_create(&self) {
        if self.ctx.prefs().annotate.bring_forward_after_drag {
            self.lock()
                .arrange_selection(snapshotty_annotate::AnnotationArrangeAction::BringToFront);
        }
        self.notify(ChangeKind::Annotations);
    }

    fn create_text_item(self: &Rc<Self>, start: Point, end: Point, dragged: f64) {
        let id = {
            let mut st = self.lock();
            let mut props = st.creation_context.properties.clone();
            props.counter_arrow_target = None;
            let fs = props.font_size.clamp(8.0, 144.0);
            let insets = TextBubbleGeometry::content_insets(props.text_style, fs);
            let bounds = if dragged > 24.0 {
                Rect::from_points(start, end)
            } else {
                Rect::new(
                    start.x,
                    start.y - fs * 0.6,
                    (fs * 11.0).max(140.0),
                    fs * 1.25 + insets.height * 2.0,
                )
            };
            if props.text_style != TextStyle::Plain && props.fill_color.a <= 0.001 {
                props.fill_color = Color::rgba(1.0, 1.0, 1.0, 0.95);
            }
            let item = AnnotationItem::new(AnnotationKind::Text(String::new()), bounds, props);
            st.add_annotation(item)
        };
        self.notify(ChangeKind::Annotations);
        self.begin_text_edit(id, true);
    }

    fn on_double_click(self: &Rc<Self>, wx: f64, wy: f64) {
        let xf = self.xf();
        let p = xf.to_img(wx, wy);
        let (crop_active, hit) = {
            let st = self.lock();
            (
                st.is_crop_active,
                st.hit_test_annotation(p, HIT_TOLERANCE_PX / xf.z)
                    .and_then(|id| st.annotations.iter().find(|a| a.id == id).cloned()),
            )
        };
        if crop_active {
            *self.drag.borrow_mut() = Drag::None;
            self.apply_crop();
            return;
        }
        if let Some(item) = hit
            && matches!(item.kind, AnnotationKind::Text(_))
        {
            *self.drag.borrow_mut() = Drag::None;
            self.begin_text_edit(item.id, false);
        }
    }
}

fn clamp_point(p: Point, bounds: Rect) -> Point {
    Point::new(
        p.x.clamp(bounds.min_x(), bounds.max_x()),
        p.y.clamp(bounds.min_y(), bounds.max_y()),
    )
}

/// Converts a GDK texture to an RGBA8 image.
pub fn texture_to_rgba(tex: &gdk::Texture) -> Option<RgbaImage> {
    let mut dl = gdk::TextureDownloader::new(tex);
    dl.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = dl.download_bytes();
    let (w, h) = (tex.width() as usize, tex.height() as usize);
    if w == 0 || h == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        let start = row * stride;
        out.extend_from_slice(bytes.get(start..start + w * 4)?);
    }
    RgbaImage::from_raw(w as u32, h as u32, out)
}

pub fn measure_axis_label(axis: MeasureAxis) -> &'static str {
    match axis {
        MeasureAxis::Horizontal => "Horizontal",
        MeasureAxis::Vertical => "Vertical",
        MeasureAxis::Both => "Both",
    }
}
