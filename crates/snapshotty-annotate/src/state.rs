use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use image::{DynamicImage, Rgba, RgbaImage};
use snapshotty_config::AnnotationToolType;
use snapshotty_core::{Color, Point, Rect, Size};
use snapshotty_measure::{
    MeasureAxis, MeasureEdgeScanner, MeasurePixel, MeasureRaster, MeasureUnit,
};
use snapshotty_media::{
    ForegroundAutoCropDecision, ForegroundCutoutService, OcrLine, OcrTextBlock, OcrWord,
    SensitiveCategory, SensitiveDataDetector, VisualRedactionDetector,
};
use uuid::Uuid;

use crate::adjustments::{AnnotateImageAdjustmentRenderer, ImageAdjustments};
use crate::background::{CanvasEffects, MockupPreset, MockupTransform};
use crate::models::{
    AnnotationCreationContext, AnnotationFactory, AnnotationItem, AnnotationKind,
    AnnotationProperties, ArrowGeometry, ArrowStyle, BlurType, EmbeddedImageItem, MeasureGeometry,
    StampAnnotation, TranslatedTextBlock, TranslationCoverStyle, TranslationTextAlignment,
};
use crate::renderer::{AnnotateExporter, AnnotateRenderSnapshot, EditorMode};

/// Default point offset applied when pasting or duplicating annotations.
pub const ANNOTATION_DUPLICATION_OFFSET: (f64, f64) = (10.0, 10.0);

// =============================================================================
// Arrange / CutOut / Rotation Enums
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotationArrangeAction {
    BringToFront,
    BringForward,
    SendBackward,
    SendToBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CutOutOrientation {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CutOutMode {
    Remove,
    Insert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageRotationDirection {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFlipAxis {
    Horizontal,
    Vertical,
}

// =============================================================================
// Undo / Redo Entries
// =============================================================================

#[derive(Debug, Clone)]
pub struct ImageTransformSnapshot {
    pub source_image: RgbaImage,
    pub source_logical_size: Size,
    pub original_source_image: Option<RgbaImage>,
    pub cutout_image: Option<RgbaImage>,
    pub has_subject_cutout: bool,
    pub crop_rect: Option<Rect>,
    pub crop_baseline_footprints: HashMap<Uuid, Rect>,
    pub annotations: Vec<AnnotationItem>,
    pub embedded_images: HashMap<Uuid, RgbaImage>,
    pub selected_annotation_id: Option<Uuid>,
    pub selected_annotation_ids: HashSet<Uuid>,
}

#[derive(Debug, Clone)]
pub enum UndoEntry {
    Annotations(Vec<AnnotationItem>),
    ImageTransform(Box<ImageTransformSnapshot>),
    ImageAdjustments(ImageAdjustments),
}

// =============================================================================
// Crop Edge Analysis & Auto-Crop
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropEdgeCandidate {
    pub position: f64,
    pub strength: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CropEdgeProfile {
    pub horizontal: Vec<CropEdgeCandidate>,
    pub vertical: Vec<CropEdgeCandidate>,
    pub image_size: Size,
}

pub struct CropContentAnalyzer;

impl CropContentAnalyzer {
    pub const DEFAULT_MAX_ANALYSIS_DIMENSION: u32 = 1024;
    pub const DEFAULT_MIN_CONTENT_SIZE: f64 = 20.0;
    pub const DEFAULT_MIN_AREA_REDUCTION: f64 = 0.05;
    pub const DEFAULT_MIN_GRADIENT_THRESHOLD: f64 = 255.0 * 3.0 * 0.05;

    pub fn edge_profile(
        image: &RgbaImage,
        point_size: Size,
        max_analysis_dim: u32,
    ) -> Option<CropEdgeProfile> {
        let orig_w = image.width();
        let orig_h = image.height();
        if orig_w == 0 || orig_h == 0 || point_size.width <= 0.0 || point_size.height <= 0.0 {
            return None;
        }

        let max_dim = orig_w.max(orig_h);
        let analysis_img: std::borrow::Cow<'_, RgbaImage> = if max_dim > max_analysis_dim.max(16) {
            let scale = f64::from(max_analysis_dim) / f64::from(max_dim);
            let tw = ((f64::from(orig_w) * scale).round() as u32).max(1);
            let th = ((f64::from(orig_h) * scale).round() as u32).max(1);
            std::borrow::Cow::Owned(image::imageops::resize(
                image,
                tw,
                th,
                image::imageops::FilterType::Triangle,
            ))
        } else {
            std::borrow::Cow::Borrowed(image)
        };

        let w = analysis_img.width() as usize;
        let h = analysis_img.height() as usize;
        if w < 2 || h < 2 {
            return None;
        }
        let raw = analysis_img.as_raw();

        let premul = |idx: usize| -> [f64; 4] {
            let a = f64::from(raw[idx + 3]) / 255.0;
            [
                f64::from(raw[idx]) * a,
                f64::from(raw[idx + 1]) * a,
                f64::from(raw[idx + 2]) * a,
                f64::from(raw[idx + 3]),
            ]
        };

        // Vertical edge candidates (x positions across columns)
        let row_stride = (h / 512).max(1);
        let mut x_gradients = vec![0.0f64; w];
        let mut x_max = 0.0f64;
        for (x, slot) in x_gradients.iter_mut().enumerate().take(w).skip(1) {
            let mut sum = 0.0;
            let mut count = 0usize;
            for y in (0..h).step_by(row_stride) {
                let p0 = premul((y * w + (x - 1)) * 4);
                let p1 = premul((y * w + x) * 4);
                let g = (p1[0] - p0[0]).abs()
                    + (p1[1] - p0[1]).abs()
                    + (p1[2] - p0[2]).abs()
                    + 2.0 * (p1[3] - p0[3]).abs();
                sum += g;
                count += 1;
            }
            let mean = if count > 0 { sum / count as f64 } else { 0.0 };
            *slot = mean;
            if mean > x_max {
                x_max = mean;
            }
        }

        // Horizontal edge candidates (y positions across rows)
        let col_stride = (w / 512).max(1);
        let mut y_gradients = vec![0.0f64; h];
        let mut y_max = 0.0f64;
        for (y, slot) in y_gradients.iter_mut().enumerate().take(h).skip(1) {
            let mut sum = 0.0;
            let mut count = 0usize;
            for x in (0..w).step_by(col_stride) {
                let p0 = premul(((y - 1) * w + x) * 4);
                let p1 = premul((y * w + x) * 4);
                let g = (p1[0] - p0[0]).abs()
                    + (p1[1] - p0[1]).abs()
                    + (p1[2] - p0[2]).abs()
                    + 2.0 * (p1[3] - p0[3]).abs();
                sum += g;
                count += 1;
            }
            let mean = if count > 0 { sum / count as f64 } else { 0.0 };
            *slot = mean;
            if mean > y_max {
                y_max = mean;
            }
        }

        let vertical = Self::extract_peaks(&x_gradients, x_max, w, point_size.width);
        let horizontal = Self::extract_peaks(&y_gradients, y_max, h, point_size.height);

        Some(CropEdgeProfile {
            horizontal,
            vertical,
            image_size: point_size,
        })
    }

    fn extract_peaks(
        gradients: &[f64],
        max_strength: f64,
        dim: usize,
        point_extent: f64,
    ) -> Vec<CropEdgeCandidate> {
        let threshold = (0.2 * max_strength).max(Self::DEFAULT_MIN_GRADIENT_THRESHOLD);
        let min_sep = ((dim / 256).max(2)) as f64;
        let scale = point_extent / dim as f64;

        let mut peaks: Vec<(usize, f64)> = Vec::new();
        for i in 1..gradients.len().saturating_sub(1) {
            let v = gradients[i];
            if v >= threshold && v >= gradients[i - 1] && v >= gradients[i + 1] {
                peaks.push((i, v));
            }
        }
        // Sort strongest first for greedy 1D non-maximum suppression
        peaks.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut kept: Vec<(usize, f64)> = Vec::new();
        for (idx, val) in peaks {
            if kept
                .iter()
                .all(|&(k_idx, _)| (idx as f64 - k_idx as f64).abs() >= min_sep)
            {
                kept.push((idx, val));
            }
        }

        let mut candidates: Vec<CropEdgeCandidate> = kept
            .into_iter()
            .map(|(idx, strength)| CropEdgeCandidate {
                position: idx as f64 * scale,
                strength,
            })
            .collect();

        // Ensure outer bounds [0.0, point_extent] exist unless covered within 0.5pt
        for boundary in [0.0, point_extent] {
            if !candidates
                .iter()
                .any(|c| (c.position - boundary).abs() <= 0.5)
            {
                candidates.push(CropEdgeCandidate {
                    position: boundary,
                    strength: 0.0,
                });
            }
        }

        candidates.sort_by(|a, b| a.position.total_cmp(&b.position));
        candidates
    }

    pub fn snap_edge(
        position: f64,
        candidates: &[CropEdgeCandidate],
        min_val: f64,
        max_val: f64,
        tolerance: f64,
    ) -> f64 {
        let clamped = position.clamp(min_val, max_val);
        let mut best_pos = clamped;
        let mut best_dist = tolerance;
        for c in candidates {
            if c.position < min_val || c.position > max_val {
                continue;
            }
            let d = (c.position - clamped).abs();
            if d < best_dist {
                best_dist = d;
                best_pos = c.position;
            }
        }
        best_pos
    }

    pub fn content_bounds(
        rect: Rect,
        profile: &CropEdgeProfile,
        min_content_size: f64,
    ) -> Option<Rect> {
        let rect = rect.standardized();
        if rect.width <= min_content_size || rect.height <= min_content_size {
            return None;
        }
        let mid_x = rect.center().x;
        let mid_y = rect.center().y;

        let pick_outermost_strongest = |candidates: &[CropEdgeCandidate],
                                        low: f64,
                                        high: f64,
                                        prefer_min: bool,
                                        fallback: f64|
         -> f64 {
            let mut best: Option<CropEdgeCandidate> = None;
            for &c in candidates {
                if c.position < low || c.position > high || c.strength <= 0.0 {
                    continue;
                }
                match best {
                    None => best = Some(c),
                    Some(prev) => {
                        if c.strength > prev.strength + 1.0 {
                            best = Some(c);
                        } else if (c.strength - prev.strength).abs() <= 1.0 {
                            let is_outer = if prefer_min {
                                c.position < prev.position
                            } else {
                                c.position > prev.position
                            };
                            if is_outer {
                                best = Some(c);
                            }
                        }
                    }
                }
            }
            best.map(|c| c.position).unwrap_or(fallback)
        };

        let left =
            pick_outermost_strongest(&profile.vertical, rect.min_x(), mid_x, true, rect.min_x());
        let right =
            pick_outermost_strongest(&profile.vertical, mid_x, rect.max_x(), false, rect.max_x());
        let top =
            pick_outermost_strongest(&profile.horizontal, rect.min_y(), mid_y, true, rect.min_y());
        let bottom = pick_outermost_strongest(
            &profile.horizontal,
            mid_y,
            rect.max_y(),
            false,
            rect.max_y(),
        );

        let result = Rect::new(left, top, right - left, bottom - top).standardized();
        if result.width < min_content_size || result.height < min_content_size {
            return None;
        }
        let orig_area = rect.width * rect.height;
        let new_area = result.width * result.height;
        let reduction = 1.0 - (new_area / orig_area.max(1e-6));
        if reduction < Self::DEFAULT_MIN_AREA_REDUCTION {
            return None;
        }
        Some(result)
    }
}

// =============================================================================
// Cut Out Transform
// =============================================================================

pub struct AnnotateCutOutTransform;

impl AnnotateCutOutTransform {
    pub const MIN_STRIP_EXTENT: f64 = 4.0;
    pub const MIN_REMAINING_EXTENT: f64 = 1.0;

    pub fn full_crossing_strip(
        drag_rect: Rect,
        image_size: Size,
        orientation: CutOutOrientation,
    ) -> Option<Rect> {
        let drag = drag_rect.standardized();
        let canvas = Rect::new(0.0, 0.0, image_size.width, image_size.height);
        let clipped = drag.intersection(canvas)?;
        let strip = match orientation {
            CutOutOrientation::Horizontal => {
                Rect::new(0.0, clipped.min_y(), image_size.width, clipped.height)
            }
            CutOutOrientation::Vertical => {
                Rect::new(clipped.min_x(), 0.0, clipped.width, image_size.height)
            }
        };
        let extent = match orientation {
            CutOutOrientation::Horizontal => strip.height,
            CutOutOrientation::Vertical => strip.width,
        };
        if extent < Self::MIN_STRIP_EXTENT {
            return None;
        }
        Some(strip)
    }

    pub fn pixel_aligned_strip(
        strip_points: Rect,
        pixel_width: u32,
        pixel_height: u32,
        logical_size: Size,
        orientation: CutOutOrientation,
    ) -> Option<Rect> {
        if pixel_width == 0
            || pixel_height == 0
            || logical_size.width <= 0.0
            || logical_size.height <= 0.0
        {
            return None;
        }
        let sx = f64::from(pixel_width) / logical_size.width;
        let sy = f64::from(pixel_height) / logical_size.height;
        match orientation {
            CutOutOrientation::Horizontal => {
                let y0 = (strip_points.min_y() * sy)
                    .round()
                    .clamp(0.0, f64::from(pixel_height));
                let y1 = (strip_points.max_y() * sy)
                    .round()
                    .clamp(y0, f64::from(pixel_height));
                let h = y1 - y0;
                if h < 1.0 {
                    return None;
                }
                Some(Rect::new(0.0, y0 / sy, logical_size.width, h / sy))
            }
            CutOutOrientation::Vertical => {
                let x0 = (strip_points.min_x() * sx)
                    .round()
                    .clamp(0.0, f64::from(pixel_width));
                let x1 = (strip_points.max_x() * sx)
                    .round()
                    .clamp(x0, f64::from(pixel_width));
                let w = x1 - x0;
                if w < 1.0 {
                    return None;
                }
                Some(Rect::new(x0 / sx, 0.0, w / sx, logical_size.height))
            }
        }
    }

    pub fn apply_to_image(
        image: &RgbaImage,
        strip_points: Rect,
        logical_size: Size,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> Option<RgbaImage> {
        let w = image.width();
        let h = image.height();
        if w == 0 || h == 0 || logical_size.width <= 0.0 || logical_size.height <= 0.0 {
            return None;
        }
        let sx = f64::from(w) / logical_size.width;
        let sy = f64::from(h) / logical_size.height;

        match orientation {
            CutOutOrientation::Horizontal => {
                let y0 = (strip_points.min_y() * sy).round().clamp(0.0, f64::from(h)) as u32;
                let y1 = (strip_points.max_y() * sy)
                    .round()
                    .clamp(f64::from(y0), f64::from(h)) as u32;
                let strip_h = y1.saturating_sub(y0);
                if strip_h == 0 {
                    return None;
                }
                match mode {
                    CutOutMode::Remove => {
                        let new_h = h.saturating_sub(strip_h);
                        if new_h == 0 {
                            return None;
                        }
                        let mut out = RgbaImage::from_pixel(w, new_h, Rgba([0, 0, 0, 0]));
                        let src_raw = image.as_raw();
                        let dst_raw = out.as_mut();
                        let row_bytes = (w as usize) * 4;
                        if y0 > 0 {
                            let bytes = (y0 as usize) * row_bytes;
                            dst_raw[..bytes].copy_from_slice(&src_raw[..bytes]);
                        }
                        let tail_h = h - y1;
                        if tail_h > 0 {
                            let src_off = (y1 as usize) * row_bytes;
                            let dst_off = (y0 as usize) * row_bytes;
                            let bytes = (tail_h as usize) * row_bytes;
                            dst_raw[dst_off..dst_off + bytes]
                                .copy_from_slice(&src_raw[src_off..src_off + bytes]);
                        }
                        Some(out)
                    }
                    CutOutMode::Insert => {
                        let new_h = h.saturating_add(strip_h);
                        let mut out = RgbaImage::from_pixel(w, new_h, Rgba([0, 0, 0, 0]));
                        let src_raw = image.as_raw();
                        let dst_raw = out.as_mut();
                        let row_bytes = (w as usize) * 4;
                        if y0 > 0 {
                            let bytes = (y0 as usize) * row_bytes;
                            dst_raw[..bytes].copy_from_slice(&src_raw[..bytes]);
                        }
                        let tail_h = h - y0;
                        if tail_h > 0 {
                            let src_off = (y0 as usize) * row_bytes;
                            let dst_off = ((y0 + strip_h) as usize) * row_bytes;
                            let bytes = (tail_h as usize) * row_bytes;
                            dst_raw[dst_off..dst_off + bytes]
                                .copy_from_slice(&src_raw[src_off..src_off + bytes]);
                        }
                        Some(out)
                    }
                }
            }
            CutOutOrientation::Vertical => {
                let x0 = (strip_points.min_x() * sx).round().clamp(0.0, f64::from(w)) as u32;
                let x1 = (strip_points.max_x() * sx)
                    .round()
                    .clamp(f64::from(x0), f64::from(w)) as u32;
                let strip_w = x1.saturating_sub(x0);
                if strip_w == 0 {
                    return None;
                }
                match mode {
                    CutOutMode::Remove => {
                        let new_w = w.saturating_sub(strip_w);
                        if new_w == 0 {
                            return None;
                        }
                        let mut out = RgbaImage::from_pixel(new_w, h, Rgba([0, 0, 0, 0]));
                        let src_raw = image.as_raw();
                        let dst_raw = out.as_mut();
                        let src_stride = (w as usize) * 4;
                        let dst_stride = (new_w as usize) * 4;
                        let left_bytes = (x0 as usize) * 4;
                        let right_bytes = ((w - x1) as usize) * 4;
                        for y in 0..h as usize {
                            let s_row = y * src_stride;
                            let d_row = y * dst_stride;
                            if left_bytes > 0 {
                                dst_raw[d_row..d_row + left_bytes]
                                    .copy_from_slice(&src_raw[s_row..s_row + left_bytes]);
                            }
                            if right_bytes > 0 {
                                let s_right = s_row + (x1 as usize) * 4;
                                dst_raw[d_row + left_bytes..d_row + left_bytes + right_bytes]
                                    .copy_from_slice(&src_raw[s_right..s_right + right_bytes]);
                            }
                        }
                        Some(out)
                    }
                    CutOutMode::Insert => {
                        let new_w = w.saturating_add(strip_w);
                        let mut out = RgbaImage::from_pixel(new_w, h, Rgba([0, 0, 0, 0]));
                        let src_raw = image.as_raw();
                        let dst_raw = out.as_mut();
                        let src_stride = (w as usize) * 4;
                        let dst_stride = (new_w as usize) * 4;
                        let left_bytes = (x0 as usize) * 4;
                        let right_bytes = ((w - x0) as usize) * 4;
                        for y in 0..h as usize {
                            let s_row = y * src_stride;
                            let d_row = y * dst_stride;
                            if left_bytes > 0 {
                                dst_raw[d_row..d_row + left_bytes]
                                    .copy_from_slice(&src_raw[s_row..s_row + left_bytes]);
                            }
                            if right_bytes > 0 {
                                let s_right = s_row + left_bytes;
                                let d_right = d_row + ((x0 + strip_w) as usize) * 4;
                                dst_raw[d_right..d_right + right_bytes]
                                    .copy_from_slice(&src_raw[s_right..s_right + right_bytes]);
                            }
                        }
                        Some(out)
                    }
                }
            }
        }
    }

    pub fn is_far_side_point(
        point: Point,
        strip: Rect,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> bool {
        match (orientation, mode) {
            (CutOutOrientation::Horizontal, CutOutMode::Remove) => point.y >= strip.max_y(),
            (CutOutOrientation::Horizontal, CutOutMode::Insert) => point.y >= strip.min_y(),
            (CutOutOrientation::Vertical, CutOutMode::Remove) => point.x >= strip.max_x(),
            (CutOutOrientation::Vertical, CutOutMode::Insert) => point.x >= strip.min_x(),
        }
    }

    pub fn shift_point(
        point: Point,
        strip: Rect,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> Point {
        if !Self::is_far_side_point(point, strip, orientation, mode) {
            return point;
        }
        match (orientation, mode) {
            (CutOutOrientation::Horizontal, CutOutMode::Remove) => {
                Point::new(point.x, point.y - strip.height)
            }
            (CutOutOrientation::Horizontal, CutOutMode::Insert) => {
                Point::new(point.x, point.y + strip.height)
            }
            (CutOutOrientation::Vertical, CutOutMode::Remove) => {
                Point::new(point.x - strip.width, point.y)
            }
            (CutOutOrientation::Vertical, CutOutMode::Insert) => {
                Point::new(point.x + strip.width, point.y)
            }
        }
    }

    pub fn shift_rect(
        rect: Rect,
        strip: Rect,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> Rect {
        let r = rect.standardized();
        match (orientation, mode) {
            (CutOutOrientation::Horizontal, CutOutMode::Remove) => {
                if r.max_y() <= strip.min_y() {
                    r
                } else if r.min_y() >= strip.max_y() {
                    Rect::new(r.x, r.y - strip.height, r.width, r.height)
                } else {
                    // Majority of height determines far vs near side
                    let overlap_top = (strip.min_y() - r.min_y()).max(0.0);
                    let overlap_bottom = (r.max_y() - strip.max_y()).max(0.0);
                    if overlap_bottom > overlap_top {
                        Rect::new(r.x, r.y - strip.height, r.width, r.height)
                    } else {
                        r
                    }
                }
            }
            (CutOutOrientation::Horizontal, CutOutMode::Insert) => {
                if r.max_y() <= strip.min_y() {
                    r
                } else if r.min_y() >= strip.min_y() {
                    Rect::new(r.x, r.y + strip.height, r.width, r.height)
                } else {
                    let above = (strip.min_y() - r.min_y()).max(0.0);
                    let below = (r.max_y() - strip.min_y()).max(0.0);
                    if below > above {
                        Rect::new(r.x, r.y + strip.height, r.width, r.height)
                    } else {
                        r
                    }
                }
            }
            (CutOutOrientation::Vertical, CutOutMode::Remove) => {
                if r.max_x() <= strip.min_x() {
                    r
                } else if r.min_x() >= strip.max_x() {
                    Rect::new(r.x - strip.width, r.y, r.width, r.height)
                } else {
                    let left = (strip.min_x() - r.min_x()).max(0.0);
                    let right = (r.max_x() - strip.max_x()).max(0.0);
                    if right > left {
                        Rect::new(r.x - strip.width, r.y, r.width, r.height)
                    } else {
                        r
                    }
                }
            }
            (CutOutOrientation::Vertical, CutOutMode::Insert) => {
                if r.max_x() <= strip.min_x() {
                    r
                } else if r.min_x() >= strip.min_x() {
                    Rect::new(r.x + strip.width, r.y, r.width, r.height)
                } else {
                    let left = (strip.min_x() - r.min_x()).max(0.0);
                    let right = (r.max_x() - strip.min_x()).max(0.0);
                    if right > left {
                        Rect::new(r.x + strip.width, r.y, r.width, r.height)
                    } else {
                        r
                    }
                }
            }
        }
    }

    pub fn transform_crop_rect(
        crop_rect: Rect,
        strip: Rect,
        new_image_size: Size,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> Option<Rect> {
        let mut r = crop_rect.standardized();
        match (orientation, mode) {
            (CutOutOrientation::Horizontal, CutOutMode::Remove) => {
                let top = r.min_y();
                let bottom = r.max_y();
                let new_top = if top >= strip.max_y() {
                    top - strip.height
                } else {
                    top.min(strip.min_y())
                };
                let new_bottom = if bottom >= strip.max_y() {
                    bottom - strip.height
                } else {
                    bottom.min(strip.min_y())
                };
                r.y = new_top;
                r.height = (new_bottom - new_top).max(Self::MIN_REMAINING_EXTENT);
            }
            (CutOutOrientation::Horizontal, CutOutMode::Insert) => {
                let top = r.min_y();
                let bottom = r.max_y();
                let new_top = if top >= strip.min_y() {
                    top + strip.height
                } else {
                    top
                };
                let new_bottom = if bottom >= strip.min_y() {
                    bottom + strip.height
                } else {
                    bottom
                };
                r.y = new_top;
                r.height = (new_bottom - new_top).max(Self::MIN_REMAINING_EXTENT);
            }
            (CutOutOrientation::Vertical, CutOutMode::Remove) => {
                let left = r.min_x();
                let right = r.max_x();
                let new_left = if left >= strip.max_x() {
                    left - strip.width
                } else {
                    left.min(strip.min_x())
                };
                let new_right = if right >= strip.max_x() {
                    right - strip.width
                } else {
                    right.min(strip.min_x())
                };
                r.x = new_left;
                r.width = (new_right - new_left).max(Self::MIN_REMAINING_EXTENT);
            }
            (CutOutOrientation::Vertical, CutOutMode::Insert) => {
                let left = r.min_x();
                let right = r.max_x();
                let new_left = if left >= strip.min_x() {
                    left + strip.width
                } else {
                    left
                };
                let new_right = if right >= strip.min_x() {
                    right + strip.width
                } else {
                    right
                };
                r.x = new_left;
                r.width = (new_right - new_left).max(Self::MIN_REMAINING_EXTENT);
            }
        }
        let canvas = Rect::new(0.0, 0.0, new_image_size.width, new_image_size.height);
        let clipped = r.intersection(canvas)?;
        if clipped.width >= Self::MIN_REMAINING_EXTENT
            && clipped.height >= Self::MIN_REMAINING_EXTENT
        {
            Some(clipped)
        } else {
            None
        }
    }

    pub fn transform_annotation(
        item: &AnnotationItem,
        strip: Rect,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> AnnotationItem {
        let mut copy = item.clone();
        if let Some(t) = copy.properties.callout_tail_target {
            copy.properties.callout_tail_target =
                Some(Self::shift_point(t, strip, orientation, mode));
        }
        if let Some(t) = copy.properties.counter_arrow_target {
            copy.properties.counter_arrow_target =
                Some(Self::shift_point(t, strip, orientation, mode));
        }

        match &mut copy.kind {
            AnnotationKind::Arrow(geom) => {
                let start = Self::shift_point(geom.start, strip, orientation, mode);
                let end = Self::shift_point(geom.end, strip, orientation, mode);
                let cp = geom
                    .resolved_control_point()
                    .map(|p| Self::shift_point(p, strip, orientation, mode));
                let updated = ArrowGeometry::new(
                    start,
                    end,
                    geom.style,
                    cp,
                    geom.arrow_type,
                    geom.start_head,
                    geom.end_head,
                );
                copy.bounds = updated.bounds();
                *geom = updated;
            }
            AnnotationKind::Line { start, end } => {
                *start = Self::shift_point(*start, strip, orientation, mode);
                *end = Self::shift_point(*end, strip, orientation, mode);
                copy.bounds = Rect::from_points(*start, *end);
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                for p in pts.iter_mut() {
                    *p = Self::shift_point(*p, strip, orientation, mode);
                }
                if let (Some(first), false) = (pts.first().copied(), pts.is_empty()) {
                    let mut min_x = first.x;
                    let mut max_x = first.x;
                    let mut min_y = first.y;
                    let mut max_y = first.y;
                    for &p in pts.iter().skip(1) {
                        min_x = min_x.min(p.x);
                        max_x = max_x.max(p.x);
                        min_y = min_y.min(p.y);
                        max_y = max_y.max(p.y);
                    }
                    copy.bounds = Rect::new(
                        min_x,
                        min_y,
                        (max_x - min_x).max(1.0),
                        (max_y - min_y).max(1.0),
                    );
                }
            }
            AnnotationKind::Magnifier(geom) => {
                copy.bounds = Self::shift_rect(copy.bounds, strip, orientation, mode);
                geom.bounds = copy.bounds;
                geom.source_center =
                    Self::shift_point(geom.source_center, strip, orientation, mode);
            }
            AnnotationKind::Measurement(geom) => {
                copy.bounds = Self::shift_rect(copy.bounds, strip, orientation, mode);
                let dx = copy.bounds.x - item.bounds.x;
                let dy = copy.bounds.y - item.bounds.y;
                *geom = geom.translated(dx, dy);
            }
            _ => {
                copy.bounds = Self::shift_rect(copy.bounds, strip, orientation, mode);
            }
        }
        copy
    }
}

// =============================================================================
// Rotate 90° L/R & Flip H/V
// =============================================================================

pub struct AnnotateImageRotation;

impl AnnotateImageRotation {
    pub fn rotate_rgba_90(image: &RgbaImage, dir: ImageRotationDirection) -> RgbaImage {
        match dir {
            ImageRotationDirection::Left => image::imageops::rotate270(image),
            ImageRotationDirection::Right => image::imageops::rotate90(image),
        }
    }

    pub fn flip_rgba(image: &RgbaImage, axis: ImageFlipAxis) -> RgbaImage {
        match axis {
            ImageFlipAxis::Horizontal => image::imageops::flip_horizontal(image),
            ImageFlipAxis::Vertical => image::imageops::flip_vertical(image),
        }
    }

    pub fn rotated_point(pt: Point, old_size: Size, dir: ImageRotationDirection) -> Point {
        match dir {
            ImageRotationDirection::Left => Point::new(pt.y, old_size.width - pt.x),
            ImageRotationDirection::Right => Point::new(old_size.height - pt.y, pt.x),
        }
    }

    pub fn flipped_point(pt: Point, size: Size, axis: ImageFlipAxis) -> Point {
        match axis {
            ImageFlipAxis::Horizontal => Point::new(size.width - pt.x, pt.y),
            ImageFlipAxis::Vertical => Point::new(pt.x, size.height - pt.y),
        }
    }

    pub fn rotated_rect(rect: Rect, old_size: Size, dir: ImageRotationDirection) -> Rect {
        let p0 = Self::rotated_point(Point::new(rect.min_x(), rect.min_y()), old_size, dir);
        let p1 = Self::rotated_point(Point::new(rect.max_x(), rect.max_y()), old_size, dir);
        Rect::from_points(p0, p1)
    }

    pub fn rotated_layout_rect_preserving_size(
        rect: Rect,
        old_size: Size,
        dir: ImageRotationDirection,
    ) -> Rect {
        let new_center = Self::rotated_point(rect.center(), old_size, dir);
        Rect::new(
            new_center.x - rect.width * 0.5,
            new_center.y - rect.height * 0.5,
            rect.width,
            rect.height,
        )
    }

    pub fn flipped_rect(rect: Rect, size: Size, axis: ImageFlipAxis) -> Rect {
        let p0 = Self::flipped_point(Point::new(rect.min_x(), rect.min_y()), size, axis);
        let p1 = Self::flipped_point(Point::new(rect.max_x(), rect.max_y()), size, axis);
        Rect::from_points(p0, p1)
    }

    pub fn rotate_annotation(
        item: &AnnotationItem,
        old_size: Size,
        dir: ImageRotationDirection,
    ) -> AnnotationItem {
        let mut copy = item.clone();
        if let Some(t) = copy.properties.callout_tail_target {
            copy.properties.callout_tail_target = Some(Self::rotated_point(t, old_size, dir));
        }
        if let Some(t) = copy.properties.counter_arrow_target {
            copy.properties.counter_arrow_target = Some(Self::rotated_point(t, old_size, dir));
        }

        match &mut copy.kind {
            AnnotationKind::Arrow(geom) => {
                let start = Self::rotated_point(geom.start, old_size, dir);
                let end = Self::rotated_point(geom.end, old_size, dir);
                let cp = geom
                    .resolved_control_point()
                    .map(|p| Self::rotated_point(p, old_size, dir));
                let updated = ArrowGeometry::new(
                    start,
                    end,
                    geom.style,
                    cp,
                    geom.arrow_type,
                    geom.start_head,
                    geom.end_head,
                );
                copy.bounds = updated.bounds();
                *geom = updated;
            }
            AnnotationKind::Line { start, end } => {
                *start = Self::rotated_point(*start, old_size, dir);
                *end = Self::rotated_point(*end, old_size, dir);
                copy.bounds = Rect::from_points(*start, *end);
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                for p in pts.iter_mut() {
                    *p = Self::rotated_point(*p, old_size, dir);
                }
                copy.bounds = Self::rotated_rect(item.bounds, old_size, dir);
            }
            AnnotationKind::Text(_) | AnnotationKind::Translation(_) | AnnotationKind::Stamp(_) => {
                copy.bounds = Self::rotated_layout_rect_preserving_size(item.bounds, old_size, dir);
            }
            AnnotationKind::Measurement(geom) => {
                let new_bounds = Self::rotated_rect(item.bounds, old_size, dir);
                copy.bounds = new_bounds;
                *geom = geom.rotated(|p| Self::rotated_point(p, old_size, dir), new_bounds);
            }
            AnnotationKind::Magnifier(geom) => {
                let new_bounds = Self::rotated_rect(item.bounds, old_size, dir);
                copy.bounds = new_bounds;
                geom.bounds = new_bounds;
                geom.source_center = Self::rotated_point(geom.source_center, old_size, dir);
            }
            _ => {
                copy.bounds = Self::rotated_rect(item.bounds, old_size, dir);
            }
        }
        copy
    }

    pub fn flip_annotation(
        item: &AnnotationItem,
        size: Size,
        axis: ImageFlipAxis,
    ) -> AnnotationItem {
        let mut copy = item.clone();
        if item.kind.supports_rotation() {
            copy.properties.rotation_degrees = AnnotationProperties::normalized_rotation_degrees(
                -copy.properties.rotation_degrees,
            );
        }
        if let Some(t) = copy.properties.callout_tail_target {
            copy.properties.callout_tail_target = Some(Self::flipped_point(t, size, axis));
        }
        if let Some(t) = copy.properties.counter_arrow_target {
            copy.properties.counter_arrow_target = Some(Self::flipped_point(t, size, axis));
        }

        match &mut copy.kind {
            AnnotationKind::Arrow(geom) => {
                let start = Self::flipped_point(geom.start, size, axis);
                let end = Self::flipped_point(geom.end, size, axis);
                let flipped_style = match geom.style {
                    ArrowStyle::Straight => ArrowStyle::Straight,
                    ArrowStyle::CurvedRight => ArrowStyle::CurvedLeft,
                    ArrowStyle::CurvedLeft => ArrowStyle::CurvedRight,
                };
                let cp = geom
                    .resolved_control_point()
                    .map(|p| Self::flipped_point(p, size, axis));
                let updated = ArrowGeometry::new(
                    start,
                    end,
                    flipped_style,
                    cp,
                    geom.arrow_type,
                    geom.start_head,
                    geom.end_head,
                );
                copy.bounds = updated.bounds();
                *geom = updated;
            }
            AnnotationKind::Line { start, end } => {
                *start = Self::flipped_point(*start, size, axis);
                *end = Self::flipped_point(*end, size, axis);
                copy.bounds = Rect::from_points(*start, *end);
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                for p in pts.iter_mut() {
                    *p = Self::flipped_point(*p, size, axis);
                }
                copy.bounds = Self::flipped_rect(item.bounds, size, axis);
            }
            AnnotationKind::Measurement(geom) => {
                let new_bounds = Self::flipped_rect(item.bounds, size, axis);
                copy.bounds = new_bounds;
                *geom = geom.mirrored(|p| Self::flipped_point(p, size, axis), new_bounds);
            }
            AnnotationKind::Magnifier(geom) => {
                let new_bounds = Self::flipped_rect(item.bounds, size, axis);
                copy.bounds = new_bounds;
                geom.bounds = new_bounds;
                geom.source_center = Self::flipped_point(geom.source_center, size, axis);
            }
            _ => {
                copy.bounds = Self::flipped_rect(item.bounds, size, axis);
            }
        }
        copy
    }
}

// =============================================================================
// Combine Images Drop Resolver, Layout & Snapping
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CombineDropEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CombineDropResult {
    Stitch {
        anchor_id: Uuid,
        edge: CombineDropEdge,
    },
    Overlay {
        origin: Point,
    },
}

pub struct CombineDropResolver;

impl CombineDropResolver {
    pub const EDGE_BAND_FRACTION: f64 = 0.22;

    pub fn resolve_drop(
        point: Point,
        layers: &[(Uuid, Rect)],
        allows_overlay: bool,
    ) -> Option<CombineDropResult> {
        if layers.is_empty() {
            return None;
        }

        // 1. Inside-layer hit check (topmost layer first)
        for &(id, rect) in layers.iter().rev() {
            let r = rect.standardized();
            if r.width <= 0.0 || r.height <= 0.0 || !r.contains_point(point) {
                continue;
            }
            let band_x = (r.width * Self::EDGE_BAND_FRACTION).max(1.0);
            let band_y = (r.height * Self::EDGE_BAND_FRACTION).max(1.0);

            let candidates = [
                (CombineDropEdge::Left, (point.x - r.min_x()) / band_x),
                (CombineDropEdge::Right, (r.max_x() - point.x) / band_x),
                (CombineDropEdge::Top, (point.y - r.min_y()) / band_y),
                (CombineDropEdge::Bottom, (r.max_y() - point.y) / band_y),
            ];
            let best = candidates
                .into_iter()
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .expect("non-empty candidates");

            if best.1 <= 1.0 || !allows_overlay {
                return Some(CombineDropResult::Stitch {
                    anchor_id: id,
                    edge: best.0,
                });
            }
            return Some(CombineDropResult::Overlay { origin: point });
        }

        // 2. Outside all layers -> nearest layer & normalized overshoot direction
        let mut best_layer: Option<(Uuid, Rect, f64)> = None;
        for &(id, rect) in layers {
            let r = rect.standardized();
            let dx = if point.x < r.min_x() {
                r.min_x() - point.x
            } else if point.x > r.max_x() {
                point.x - r.max_x()
            } else {
                0.0
            };
            let dy = if point.y < r.min_y() {
                r.min_y() - point.y
            } else if point.y > r.max_y() {
                point.y - r.max_y()
            } else {
                0.0
            };
            let dist = dx * dx + dy * dy;
            if best_layer.as_ref().is_none_or(|b| dist < b.2) {
                best_layer = Some((id, r, dist));
            }
        }

        let (anchor_id, r, _) = best_layer?;
        let w = r.width.max(1.0);
        let h = r.height.max(1.0);
        let edge_scores = [
            (CombineDropEdge::Left, (r.min_x() - point.x) / w),
            (CombineDropEdge::Right, (point.x - r.max_x()) / w),
            (CombineDropEdge::Top, (r.min_y() - point.y) / h),
            (CombineDropEdge::Bottom, (point.y - r.max_y()) / h),
        ];
        let best_edge = edge_scores
            .into_iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(edge, _)| edge)
            .unwrap_or(CombineDropEdge::Right);

        Some(CombineDropResult::Stitch {
            anchor_id,
            edge: best_edge,
        })
    }
}

pub struct CombineImagesLayout;

impl CombineImagesLayout {
    pub fn beside_bounds(
        image_size: Size,
        edge: CombineDropEdge,
        anchor: Rect,
        gap: f64,
        occupied: &[Rect],
    ) -> Rect {
        let anchor = anchor.standardized();
        let src_w = image_size.width.max(1.0);
        let src_h = image_size.height.max(1.0);
        let gap = gap.max(0.0);

        let scale = match edge {
            CombineDropEdge::Left | CombineDropEdge::Right => {
                if anchor.height > 0.0 && src_h > anchor.height {
                    anchor.height / src_h
                } else {
                    1.0
                }
            }
            CombineDropEdge::Top | CombineDropEdge::Bottom => {
                if anchor.width > 0.0 && src_w > anchor.width {
                    anchor.width / src_w
                } else {
                    1.0
                }
            }
        };

        let w = (src_w * scale).max(1.0);
        let h = (src_h * scale).max(1.0);

        let mut candidate = match edge {
            CombineDropEdge::Right => Rect::new(anchor.max_x() + gap, anchor.min_y(), w, h),
            CombineDropEdge::Left => Rect::new(anchor.min_x() - gap - w, anchor.min_y(), w, h),
            CombineDropEdge::Bottom => Rect::new(anchor.min_x(), anchor.max_y() + gap, w, h),
            CombineDropEdge::Top => Rect::new(anchor.min_x(), anchor.min_y() - gap - h, w, h),
        };

        // Push past any intersecting occupied layers along the stitch axis
        for _ in 0..occupied.len() {
            let mut moved = false;
            for occ in occupied {
                let occ = occ.standardized();
                if candidate.intersection(occ).is_some() {
                    match edge {
                        CombineDropEdge::Right => {
                            candidate.x = occ.max_x() + gap;
                        }
                        CombineDropEdge::Left => {
                            candidate.x = occ.min_x() - gap - candidate.width;
                        }
                        CombineDropEdge::Bottom => {
                            candidate.y = occ.max_y() + gap;
                        }
                        CombineDropEdge::Top => {
                            candidate.y = occ.min_y() - gap - candidate.height;
                        }
                    }
                    moved = true;
                    break;
                }
            }
            if !moved {
                break;
            }
        }
        candidate
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CombineSnapResult {
    pub frame: Rect,
    pub guide_x: Option<f64>,
    pub guide_y: Option<f64>,
}

pub struct CombineSnapping;

impl CombineSnapping {
    pub fn resolve(dragged: Rect, others: &[Rect], gap: f64, tolerance: f64) -> CombineSnapResult {
        let mut frame = dragged.standardized();
        let gap = gap.max(0.0);
        let tol = tolerance.max(0.5);

        let mut best_dx: Option<(f64, Option<f64>)> = None;
        let mut best_dy: Option<(f64, Option<f64>)> = None;

        for &other in others {
            let o = other.standardized();
            // Horizontal gap snapping when vertically overlapping
            let v_overlap = (frame.max_y().min(o.max_y()) - frame.min_y().max(o.min_y())) > -tol;
            if v_overlap {
                // Place left edge `gap` right of `o.max_x`
                let d_right = (o.max_x() + gap) - frame.min_x();
                if d_right.abs() <= tol && best_dx.is_none_or(|b| d_right.abs() < b.0.abs()) {
                    best_dx = Some((d_right, Some(o.max_x() + gap * 0.5)));
                }
                // Place right edge `gap` left of `o.min_x`
                let d_left = (o.min_x() - gap) - frame.max_x();
                if d_left.abs() <= tol && best_dx.is_none_or(|b| d_left.abs() < b.0.abs()) {
                    best_dx = Some((d_left, Some(o.min_x() - gap * 0.5)));
                }
            }
            // Horizontal alignment snapping
            for (fx, ox, gx) in [
                (frame.min_x(), o.min_x(), o.min_x()),
                (frame.max_x(), o.max_x(), o.max_x()),
                (frame.center().x, o.center().x, o.center().x),
            ] {
                let d = ox - fx;
                if d.abs() <= tol && best_dx.is_none_or(|b| d.abs() < b.0.abs()) {
                    best_dx = Some((d, Some(gx)));
                }
            }

            // Vertical gap snapping when horizontally overlapping
            let h_overlap = (frame.max_x().min(o.max_x()) - frame.min_x().max(o.min_x())) > -tol;
            if h_overlap {
                let d_bottom = (o.max_y() + gap) - frame.min_y();
                if d_bottom.abs() <= tol && best_dy.is_none_or(|b| d_bottom.abs() < b.0.abs()) {
                    best_dy = Some((d_bottom, Some(o.max_y() + gap * 0.5)));
                }
                let d_top = (o.min_y() - gap) - frame.max_y();
                if d_top.abs() <= tol && best_dy.is_none_or(|b| d_top.abs() < b.0.abs()) {
                    best_dy = Some((d_top, Some(o.min_y() - gap * 0.5)));
                }
            }
            // Vertical alignment snapping
            for (fy, oy, gy) in [
                (frame.min_y(), o.min_y(), o.min_y()),
                (frame.max_y(), o.max_y(), o.max_y()),
                (frame.center().y, o.center().y, o.center().y),
            ] {
                let d = oy - fy;
                if d.abs() <= tol && best_dy.is_none_or(|b| d.abs() < b.0.abs()) {
                    best_dy = Some((d, Some(gy)));
                }
            }
        }

        let guide_x = best_dx.and_then(|(dx, gx)| {
            frame.x += dx;
            gx
        });
        let guide_y = best_dy.and_then(|(dy, gy)| {
            frame.y += dy;
            gy
        });

        CombineSnapResult {
            frame,
            guide_x,
            guide_y,
        }
    }
}

// =============================================================================
// Highlighter Text Snapping
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct AnnotateTextSnapSegment {
    pub start: Point,
    pub end: Point,
    pub height: f64,
}

impl AnnotateTextSnapSegment {
    pub fn stroke_width(&self) -> f64 {
        (self.height / 3.0).clamp(1.0, 28.0)
    }

    pub fn points(&self) -> Vec<Point> {
        vec![self.start, self.end]
    }
}

pub struct AnnotateTextSnapping;

impl AnnotateTextSnapping {
    pub const DEFAULT_HEIGHT_SCALE: f64 = 1.15;
    pub const MIN_DRAG_WIDTH: f64 = 12.0;
    pub const MIN_SEGMENT_WIDTH: f64 = 4.0;
    pub const REQUIRED_PATH_COVERAGE: f64 = 0.7;

    pub fn snap_segments(
        start: Point,
        current: Point,
        path: &[Point],
        lines: &[OcrLine],
        blocks: &[OcrTextBlock],
        tolerance: f64,
    ) -> Vec<AnnotateTextSnapSegment> {
        if lines.is_empty() {
            return Vec::new();
        }
        let sample_pts: Vec<Point> = if path.len() >= 2 {
            path.to_vec()
        } else {
            vec![start, current]
        };

        let mut sorted_lines: Vec<OcrLine> = lines.to_vec();
        sorted_lines.sort_by(|a, b| {
            a.bounds
                .center()
                .y
                .total_cmp(&b.bounds.center().y)
                .then_with(|| a.bounds.min_x().total_cmp(&b.bounds.min_x()))
        });

        let median_line_h = Self::median_height(&sorted_lines, blocks);
        let vertical_slack = tolerance.max(median_line_h * 0.6);

        let anchor_idx = match Self::nearest_line_index(start, &sorted_lines, vertical_slack) {
            Some(i) => i,
            None => return Vec::new(),
        };
        let focus_idx = match Self::nearest_line_index(current, &sorted_lines, vertical_slack) {
            Some(i) => i,
            None => anchor_idx,
        };

        let (lo, hi) = if anchor_idx <= focus_idx {
            (anchor_idx, focus_idx)
        } else {
            (focus_idx, anchor_idx)
        };
        let mut span_lines: Vec<&OcrLine> = Vec::new();
        span_lines.push(&sorted_lines[lo]);
        for candidate in &sorted_lines[(lo + 1)..=hi] {
            let prev = *span_lines.last().expect("non-empty");
            let x_overlap = prev.bounds.max_x().min(candidate.bounds.max_x())
                - prev.bounds.min_x().max(candidate.bounds.min_x());
            let gap = (candidate.bounds.min_y() - prev.bounds.max_y()).max(0.0);
            let max_h = prev.bounds.height.max(candidate.bounds.height).max(1.0);
            if x_overlap > -max_h && gap <= max_h * 1.5 {
                span_lines.push(candidate);
            }
        }

        // Check if drag/path is sufficiently aligned with selected text band
        let mut band = span_lines[0].bounds;
        for line in span_lines.iter().skip(1) {
            band = band.union(line.bounds);
        }
        let expanded_band = band.inset(-vertical_slack, -vertical_slack);
        let covered = sample_pts
            .iter()
            .filter(|&&p| expanded_band.contains_point(p))
            .count();
        if (covered as f64 / sample_pts.len().max(1) as f64) < Self::REQUIRED_PATH_COVERAGE {
            return Vec::new();
        }

        let drag_width = (current.x - start.x).abs();
        if span_lines.len() == 1 && drag_width < Self::MIN_DRAG_WIDTH {
            return Vec::new();
        }

        let scaled_h = (median_line_h * Self::DEFAULT_HEIGHT_SCALE).max(6.0);
        let word_snap_tol = tolerance.max(median_line_h * 0.75);

        let forward = (current.y > start.y + median_line_h * 0.4)
            || ((current.y - start.y).abs() <= median_line_h * 0.4 && current.x >= start.x);
        let (first_line_pt, last_line_pt) = if forward {
            (start, current)
        } else {
            (current, start)
        };

        let mut out = Vec::with_capacity(span_lines.len());
        let last_idx = span_lines.len() - 1;
        for (i, line) in span_lines.iter().enumerate() {
            let lb = line.bounds.standardized();
            let raw_start_x = if i == 0 {
                Self::snap_word_edge(first_line_pt.x, &line.words, lb, true, word_snap_tol)
            } else {
                lb.min_x()
            };
            let raw_end_x = if i == last_idx {
                Self::snap_word_edge(last_line_pt.x, &line.words, lb, false, word_snap_tol)
            } else {
                lb.max_x()
            };

            let x0 = raw_start_x.min(raw_end_x).clamp(lb.min_x(), lb.max_x());
            let x1 = raw_start_x.max(raw_end_x).clamp(lb.min_x(), lb.max_x());
            if x1 - x0 < Self::MIN_SEGMENT_WIDTH {
                continue;
            }
            let mid_y = lb.center().y;
            out.push(AnnotateTextSnapSegment {
                start: Point::new(x0, mid_y),
                end: Point::new(x1, mid_y),
                height: scaled_h,
            });
        }
        out
    }

    fn median_height(lines: &[OcrLine], blocks: &[OcrTextBlock]) -> f64 {
        let mut heights: Vec<f64> = if !lines.is_empty() {
            lines
                .iter()
                .map(|l| l.bounds.height)
                .filter(|&h| h > 0.0)
                .collect()
        } else {
            blocks
                .iter()
                .map(OcrTextBlock::row_height)
                .filter(|&h| h > 0.0)
                .collect()
        };
        if heights.is_empty() {
            return 16.0;
        }
        heights.sort_by(|a, b| a.total_cmp(b));
        heights[heights.len() / 2]
    }

    fn nearest_line_index(point: Point, lines: &[OcrLine], vertical_slack: f64) -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for (i, line) in lines.iter().enumerate() {
            let b = line.bounds.standardized();
            let dy = if point.y < b.min_y() {
                b.min_y() - point.y
            } else if point.y > b.max_y() {
                point.y - b.max_y()
            } else {
                0.0
            };
            if dy > vertical_slack {
                continue;
            }
            let dx = if point.x < b.min_x() {
                b.min_x() - point.x
            } else if point.x > b.max_x() {
                point.x - b.max_x()
            } else {
                0.0
            };
            let dist = dy * 2.0 + dx * 0.25 + (point.y - b.center().y).abs() * 0.1;
            if best.is_none_or(|(_, d)| dist < d) {
                best = Some((i, dist));
            }
        }
        best.map(|(i, _)| i)
    }

    fn snap_word_edge(
        x: f64,
        words: &[OcrWord],
        line_bounds: Rect,
        is_start: bool,
        tolerance: f64,
    ) -> f64 {
        let clamped = x.clamp(line_bounds.min_x(), line_bounds.max_x());
        let mut best_x = clamped;
        let mut best_dist = tolerance;
        for w in words {
            let wb = w.bounds.standardized();
            let edge = if is_start { wb.min_x() } else { wb.max_x() };
            let d = (edge - clamped).abs();
            if d <= best_dist {
                best_dist = d;
                best_x = edge;
            }
        }
        if (line_bounds.min_x() - clamped).abs() <= best_dist {
            best_x = line_bounds.min_x();
            best_dist = (line_bounds.min_x() - clamped).abs();
        }
        if (line_bounds.max_x() - clamped).abs() <= best_dist {
            best_x = line_bounds.max_x();
        }
        best_x
    }
}

// =============================================================================
// Sensitive Redaction Service (Text OCR + Visual Face/People)
// =============================================================================

#[derive(Debug, Clone)]
pub struct SensitiveRedactionReport {
    pub created_ids: Vec<Uuid>,
    pub region_count: usize,
    pub visual_region_count: usize,
}

pub struct AnnotateSensitiveRedactionService;

impl AnnotateSensitiveRedactionService {
    pub fn detect_regions(
        image: &RgbaImage,
        words: &[OcrWord],
        lines: &[OcrLine],
        categories: &[SensitiveCategory],
        models_dir: Option<&Path>,
    ) -> (Vec<Rect>, usize) {
        let mut rects = Vec::new();
        let text_regions = SensitiveDataDetector::detect_from_ocr(words, lines, categories);
        for r in text_regions {
            rects.push(r.rect.standardized());
        }

        let visual_targets: Vec<SensitiveCategory> = categories
            .iter()
            .copied()
            .filter(|c| matches!(c, SensitiveCategory::Faces | SensitiveCategory::People))
            .collect();
        let mut visual_count = 0usize;
        if !visual_targets.is_empty() {
            let dyn_img = DynamicImage::ImageRgba8(image.clone());
            let visual_regions =
                VisualRedactionDetector::detect_visual(&dyn_img, &visual_targets, models_dir);
            visual_count = visual_regions.len();
            for r in visual_regions {
                rects.push(r.rect.standardized());
            }
        }

        (rects, visual_count)
    }
}

// =============================================================================
// Auto Translate Style Sampler & Text Layout
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct TranslationSampledStyle {
    pub background_color: Color,
    pub ink_color: Color,
    pub cover_style: TranslationCoverStyle,
    pub is_bold: bool,
}

pub struct AnnotateTranslationStyleSampler;

impl AnnotateTranslationStyleSampler {
    pub const NOISY_BG_STD_DEV_THRESHOLD: f64 = 0.085;
    pub const MIN_INK_DISTANCE: f64 = 0.18;
    pub const MIN_WCAG_CONTRAST: f64 = 3.0;
    pub const BOLD_INK_COVERAGE_THRESHOLD: f64 = 0.34;

    pub fn sample(image: &RgbaImage, logical_size: Size, bounds: Rect) -> TranslationSampledStyle {
        let img_w = image.width();
        let img_h = image.height();
        if img_w == 0 || img_h == 0 || logical_size.width <= 0.0 || logical_size.height <= 0.0 {
            return TranslationSampledStyle {
                background_color: Color::WHITE,
                ink_color: Color::BLACK,
                cover_style: TranslationCoverStyle::Solid,
                is_bold: false,
            };
        }

        let sx = f64::from(img_w) / logical_size.width;
        let sy = f64::from(img_h) / logical_size.height;
        let b = bounds.standardized();
        let ix0 = (b.min_x() * sx).floor().clamp(0.0, f64::from(img_w - 1)) as i32;
        let ix1 = (b.max_x() * sx)
            .ceil()
            .clamp(f64::from(ix0 + 1), f64::from(img_w)) as i32;
        let iy0 = (b.min_y() * sy).floor().clamp(0.0, f64::from(img_h - 1)) as i32;
        let iy1 = (b.max_y() * sy)
            .ceil()
            .clamp(f64::from(iy0 + 1), f64::from(img_h)) as i32;

        let margin = ((b.height * sy * 0.25).round() as i32).clamp(2, 12);
        let rx0 = (ix0 - margin).max(0);
        let rx1 = (ix1 + margin).min(img_w as i32);
        let ry0 = (iy0 - margin).max(0);
        let ry1 = (iy1 + margin).min(img_h as i32);

        let mut ring_r = Vec::new();
        let mut ring_g = Vec::new();
        let mut ring_b = Vec::new();
        let mut inner_pixels = Vec::new();

        for y in ry0..ry1 {
            for x in rx0..rx1 {
                let px = image.get_pixel(x as u32, y as u32);
                let rgb = [
                    f64::from(px[0]) / 255.0,
                    f64::from(px[1]) / 255.0,
                    f64::from(px[2]) / 255.0,
                ];
                if x >= ix0 && x < ix1 && y >= iy0 && y < iy1 {
                    inner_pixels.push(rgb);
                } else {
                    ring_r.push(rgb[0]);
                    ring_g.push(rgb[1]);
                    ring_b.push(rgb[2]);
                }
            }
        }

        if ring_r.is_empty() {
            for &[r, g, b] in &inner_pixels {
                ring_r.push(r);
                ring_g.push(g);
                ring_b.push(b);
            }
        }

        let median = |vals: &mut Vec<f64>| -> f64 {
            if vals.is_empty() {
                return 1.0;
            }
            vals.sort_by(|a, b| a.total_cmp(b));
            vals[vals.len() / 2]
        };

        let bg_r = median(&mut ring_r);
        let bg_g = median(&mut ring_g);
        let bg_b = median(&mut ring_b);
        let bg = Color::rgba(bg_r, bg_g, bg_b, 1.0);

        let std_dev = |vals: &[f64], mean: f64| -> f64 {
            if vals.is_empty() {
                return 0.0;
            }
            let var = vals.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / vals.len() as f64;
            var.sqrt()
        };
        let ring_noise =
            (std_dev(&ring_r, bg_r) + std_dev(&ring_g, bg_g) + std_dev(&ring_b, bg_b)) / 3.0;
        let cover_style = if ring_noise > Self::NOISY_BG_STD_DEV_THRESHOLD {
            TranslationCoverStyle::Frosted
        } else {
            TranslationCoverStyle::Solid
        };

        // Ink pixels = inner pixels farthest from sampled background
        let mut with_dist: Vec<([f64; 3], f64)> = inner_pixels
            .iter()
            .map(|&rgb| {
                let d =
                    ((rgb[0] - bg_r).powi(2) + (rgb[1] - bg_g).powi(2) + (rgb[2] - bg_b).powi(2))
                        .sqrt();
                (rgb, d)
            })
            .collect();
        with_dist.sort_by(|a, b| b.1.total_cmp(&a.1));

        let ink_pixels: Vec<[f64; 3]> = with_dist
            .iter()
            .filter(|(_, d)| *d > Self::MIN_INK_DISTANCE)
            .map(|(rgb, _)| *rgb)
            .collect();
        let ink_coverage = if with_dist.is_empty() {
            0.0
        } else {
            ink_pixels.len() as f64 / with_dist.len() as f64
        };
        let is_bold = ink_coverage > Self::BOLD_INK_COVERAGE_THRESHOLD;

        let top_k = ((ink_pixels.len() as f64 * 0.50).ceil() as usize)
            .max(1)
            .min(ink_pixels.len().max(1));
        let mut ink_color = if !ink_pixels.is_empty() {
            let mut sr = 0.0;
            let mut sg = 0.0;
            let mut sb = 0.0;
            for &rgb in ink_pixels.iter().take(top_k) {
                sr += rgb[0];
                sg += rgb[1];
                sb += rgb[2];
            }
            let denom = top_k as f64;
            Color::rgba(sr / denom, sg / denom, sb / denom, 1.0)
        } else {
            Color::BLACK
        };

        if wcag_contrast(bg, ink_color) < Self::MIN_WCAG_CONTRAST {
            ink_color = if wcag_contrast(bg, Color::BLACK) >= wcag_contrast(bg, Color::WHITE) {
                Color::BLACK
            } else {
                Color::WHITE
            };
        }

        TranslationSampledStyle {
            background_color: bg,
            ink_color,
            cover_style,
            is_bold,
        }
    }
}

fn relative_luminance(c: Color) -> f64 {
    let lin = |v: f64| -> f64 {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.03928 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

fn wcag_contrast(a: Color, b: Color) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

pub struct AnnotateAutoTranslateLayout;

impl AnnotateAutoTranslateLayout {
    pub fn fit_font_size(
        text: &str,
        bounds: Rect,
        preferred_font_size: f64,
        allows_growth: bool,
    ) -> (f64, Rect) {
        TranslatedTextBlock::fit_text_layout(text, bounds, preferred_font_size, allows_growth)
    }

    pub fn build_block(
        source_image: &RgbaImage,
        logical_size: Size,
        ocr_block: &OcrTextBlock,
        translated_text: impl Into<String>,
        target_language: impl Into<String>,
        group_id: Uuid,
        base_props: &AnnotationProperties,
    ) -> (TranslatedTextBlock, Rect, AnnotationProperties) {
        let translated = translated_text.into();
        let target_lang = target_language.into();
        let bounds = ocr_block.bounds.standardized();
        let sampled = AnnotateTranslationStyleSampler::sample(source_image, logical_size, bounds);
        let row_h = ocr_block.row_height().max(10.0);
        let base_font = (row_h * TranslatedTextBlock::ROW_HEIGHT_TO_FONT_SIZE).clamp(
            TranslatedTextBlock::MIN_FONT_SIZE,
            TranslatedTextBlock::MAX_FONT_SIZE,
        );
        let (fitted_font, grown_bounds) =
            TranslatedTextBlock::fit_text_layout(&translated, bounds, base_font, true);

        let block = TranslatedTextBlock {
            source_text: ocr_block.text.clone(),
            translated_text: translated,
            source_language: None,
            target_language: target_lang,
            cover: sampled.cover_style,
            alignment: TranslationTextAlignment::Leading,
            is_bold: sampled.is_bold,
            is_font_size_manual: false,
            base_font_size: base_font,
            group_id,
        };
        let mut props = base_props.clone();
        props.fill_color = sampled.background_color;
        props.stroke_color = sampled.ink_color;
        props.font_size = fitted_font;
        (block, grown_bounds, props)
    }
}

// =============================================================================
// Complete AnnotateState
// =============================================================================

#[derive(Debug, Clone)]
pub struct AnnotateState {
    pub source_image: RgbaImage,
    pub original_source_image: Option<RgbaImage>,
    pub cutout_image: Option<RgbaImage>,
    pub has_subject_cutout: bool,
    pub source_logical_size: Size,

    pub editor_mode: EditorMode,
    pub selected_tool: AnnotationToolType,
    pub annotations: Vec<AnnotationItem>,
    pub embedded_images: HashMap<Uuid, RgbaImage>,

    pub selected_annotation_id: Option<Uuid>,
    pub selected_annotation_ids: HashSet<Uuid>,
    pub editing_text_id: Option<Uuid>,

    pub clipboard_annotations: Vec<AnnotationItem>,
    pub paste_count: usize,

    pub creation_context: AnnotationCreationContext,
    pub next_counter_value: i32,

    pub effects: CanvasEffects,
    pub mockup_preset: MockupPreset,
    pub mockup_transform: Option<MockupTransform>,
    pub image_adjustments: ImageAdjustments,

    pub is_crop_active: bool,
    pub crop_rect: Option<Rect>,
    pub crop_snap_to_edges: bool,
    pub crop_edge_profile: Option<CropEdgeProfile>,
    pub auto_expand_canvas: bool,
    pub crop_baseline_footprints: HashMap<Uuid, Rect>,

    pub is_combine_mode: bool,
    pub combine_gap: f64,
    pub is_translating: bool,
    pub excludes_translations_from_export: bool,

    pub undo_stack: Vec<UndoEntry>,
    pub redo_stack: Vec<UndoEntry>,
    pub zoom_scale: f64,
}

impl AnnotateState {
    pub fn new(source_image: RgbaImage) -> Self {
        let size = Size::new(
            f64::from(source_image.width()),
            f64::from(source_image.height()),
        );
        Self {
            source_image,
            original_source_image: None,
            cutout_image: None,
            has_subject_cutout: false,
            source_logical_size: size,
            editor_mode: EditorMode::Annotate,
            selected_tool: AnnotationToolType::Selection,
            annotations: Vec::new(),
            embedded_images: HashMap::new(),
            selected_annotation_id: None,
            selected_annotation_ids: HashSet::new(),
            editing_text_id: None,
            clipboard_annotations: Vec::new(),
            paste_count: 0,
            creation_context: AnnotationCreationContext {
                active_annotation_bounds: Rect::new(0.0, 0.0, size.width, size.height),
                ..AnnotationCreationContext::default()
            },
            next_counter_value: 1,
            effects: CanvasEffects::default(),
            mockup_preset: MockupPreset::Flat,
            mockup_transform: None,
            image_adjustments: ImageAdjustments::default(),
            is_crop_active: false,
            crop_rect: None,
            crop_snap_to_edges: true,
            crop_edge_profile: None,
            auto_expand_canvas: true,
            crop_baseline_footprints: HashMap::new(),
            is_combine_mode: false,
            combine_gap: 16.0,
            is_translating: false,
            excludes_translations_from_export: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            zoom_scale: 1.0,
        }
    }

    pub fn active_source_image(&self) -> &RgbaImage {
        if self.has_subject_cutout
            && let Some(ref cutout) = self.cutout_image
        {
            return cutout;
        }
        &self.source_image
    }

    pub fn displayed_source_image(&self) -> RgbaImage {
        let base = self.active_source_image();
        if self.image_adjustments.is_identity() {
            base.clone()
        } else {
            AnnotateImageAdjustmentRenderer::apply(base, &self.image_adjustments)
        }
    }

    pub fn source_image_bounds(&self) -> Rect {
        Rect::new(
            0.0,
            0.0,
            self.source_logical_size.width.max(1.0),
            self.source_logical_size.height.max(1.0),
        )
    }

    pub fn base_canvas_rect(&self) -> Rect {
        self.crop_rect
            .map(Rect::standardized)
            .unwrap_or_else(|| self.source_image_bounds())
    }

    pub fn canvas_footprint(item: &AnnotationItem) -> Rect {
        item.render_bounds().standardized()
    }

    pub fn capture_crop_baseline(&mut self) {
        self.crop_baseline_footprints.clear();
        for item in &self.annotations {
            self.crop_baseline_footprints
                .insert(item.id, Self::canvas_footprint(item));
        }
    }

    pub fn auto_expanded_canvas_rect(&self) -> Option<Rect> {
        if !self.auto_expand_canvas || self.is_crop_active || self.is_combine_mode {
            return None;
        }
        let base = self.base_canvas_rect();
        let mut expanded = base;
        for item in &self.annotations {
            let footprint = Self::canvas_footprint(item);
            let matches_baseline = self
                .crop_baseline_footprints
                .get(&item.id)
                .is_some_and(|b| rect_approx_eq(*b, footprint, 0.5));
            if !matches_baseline {
                expanded = expanded.union(footprint);
            }
        }
        if rect_approx_eq(expanded, base, 0.5) {
            None
        } else {
            Some(expanded)
        }
    }

    pub fn effective_content_bounds(&self) -> Rect {
        self.auto_expanded_canvas_rect()
            .unwrap_or_else(|| self.base_canvas_rect())
    }

    // =========================================================================
    // Undo / Redo Stack
    // =========================================================================

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn push_annotations_undo(&mut self) {
        self.undo_stack
            .push(UndoEntry::Annotations(self.annotations.clone()));
        self.redo_stack.clear();
    }

    pub fn push_image_transform_undo(&mut self) {
        self.undo_stack.push(UndoEntry::ImageTransform(Box::new(
            ImageTransformSnapshot {
                source_image: self.source_image.clone(),
                source_logical_size: self.source_logical_size,
                original_source_image: self.original_source_image.clone(),
                cutout_image: self.cutout_image.clone(),
                has_subject_cutout: self.has_subject_cutout,
                crop_rect: self.crop_rect,
                crop_baseline_footprints: self.crop_baseline_footprints.clone(),
                annotations: self.annotations.clone(),
                embedded_images: self.embedded_images.clone(),
                selected_annotation_id: self.selected_annotation_id,
                selected_annotation_ids: self.selected_annotation_ids.clone(),
            },
        )));
        self.redo_stack.clear();
    }

    pub fn push_image_adjustments_undo(&mut self, previous: ImageAdjustments) {
        self.undo_stack.push(UndoEntry::ImageAdjustments(previous));
        self.redo_stack.clear();
    }

    fn apply_undo_entry(&mut self, entry: UndoEntry) -> UndoEntry {
        match entry {
            UndoEntry::Annotations(saved) => {
                let current =
                    UndoEntry::Annotations(std::mem::replace(&mut self.annotations, saved));
                self.reconcile_selection_after_restore();
                current
            }
            UndoEntry::ImageTransform(snap) => {
                let snap = *snap;
                let reverse = UndoEntry::ImageTransform(Box::new(ImageTransformSnapshot {
                    source_image: std::mem::replace(&mut self.source_image, snap.source_image),
                    source_logical_size: std::mem::replace(
                        &mut self.source_logical_size,
                        snap.source_logical_size,
                    ),
                    original_source_image: std::mem::replace(
                        &mut self.original_source_image,
                        snap.original_source_image,
                    ),
                    cutout_image: std::mem::replace(&mut self.cutout_image, snap.cutout_image),
                    has_subject_cutout: std::mem::replace(
                        &mut self.has_subject_cutout,
                        snap.has_subject_cutout,
                    ),
                    crop_rect: std::mem::replace(&mut self.crop_rect, snap.crop_rect),
                    crop_baseline_footprints: std::mem::replace(
                        &mut self.crop_baseline_footprints,
                        snap.crop_baseline_footprints,
                    ),
                    annotations: std::mem::replace(&mut self.annotations, snap.annotations),
                    embedded_images: std::mem::replace(
                        &mut self.embedded_images,
                        snap.embedded_images,
                    ),
                    selected_annotation_id: std::mem::replace(
                        &mut self.selected_annotation_id,
                        snap.selected_annotation_id,
                    ),
                    selected_annotation_ids: std::mem::replace(
                        &mut self.selected_annotation_ids,
                        snap.selected_annotation_ids,
                    ),
                }));
                self.crop_edge_profile = None;
                self.creation_context.active_annotation_bounds = self.source_image_bounds();
                reverse
            }
            UndoEntry::ImageAdjustments(saved) => {
                UndoEntry::ImageAdjustments(std::mem::replace(&mut self.image_adjustments, saved))
            }
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo_stack.pop() else {
            return false;
        };
        let redo_entry = self.apply_undo_entry(entry);
        self.redo_stack.push(redo_entry);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo_stack.pop() else {
            return false;
        };
        let undo_entry = self.apply_undo_entry(entry);
        self.undo_stack.push(undo_entry);
        true
    }

    fn reconcile_selection_after_restore(&mut self) {
        let valid: HashSet<Uuid> = self.annotations.iter().map(|a| a.id).collect();
        self.selected_annotation_ids.retain(|id| valid.contains(id));
        if let Some(id) = self.selected_annotation_id
            && !valid.contains(&id)
        {
            self.selected_annotation_id = self.selected_annotation_ids.iter().next().copied();
        }
        if let Some(id) = self.editing_text_id
            && !valid.contains(&id)
        {
            self.editing_text_id = None;
        }
    }

    // =========================================================================
    // Creation, Selection, Hit-Testing, Clipboard, Duplicate & Arrange
    // =========================================================================

    pub fn add_annotation(&mut self, item: AnnotationItem) -> Uuid {
        self.push_annotations_undo();
        let id = item.id;
        if matches!(item.kind, AnnotationKind::Counter(v) if v >= self.next_counter_value)
            && let AnnotationKind::Counter(v) = item.kind
        {
            self.next_counter_value = v + 1;
        }
        self.annotations.push(item);
        self.select_single(Some(id));
        id
    }

    pub fn create_annotation_with_tool(
        &mut self,
        tool: AnnotationToolType,
        start: Point,
        end: Point,
        path: &[Point],
    ) -> Option<Uuid> {
        self.creation_context.active_annotation_bounds = self.effective_content_bounds();
        self.creation_context.counter_value = self.next_counter_value;
        let item = AnnotationFactory::create(tool, start, end, path, &self.creation_context)?;
        Some(self.add_annotation(item))
    }

    pub fn select_single(&mut self, id: Option<Uuid>) {
        self.selected_annotation_id = id;
        self.selected_annotation_ids.clear();
        if let Some(id) = id {
            self.selected_annotation_ids.insert(id);
        }
    }

    pub fn toggle_selection(&mut self, id: Uuid) {
        if self.selected_annotation_ids.contains(&id) {
            self.selected_annotation_ids.remove(&id);
            if self.selected_annotation_id == Some(id) {
                self.selected_annotation_id = self.selected_annotation_ids.iter().next().copied();
            }
        } else {
            self.selected_annotation_ids.insert(id);
            self.selected_annotation_id = Some(id);
        }
    }

    pub fn select_all(&mut self) {
        self.selected_annotation_ids = self.annotations.iter().map(|a| a.id).collect();
        self.selected_annotation_id = self.annotations.last().map(|a| a.id);
    }

    pub fn deselect_all(&mut self) {
        self.selected_annotation_id = None;
        self.selected_annotation_ids.clear();
        self.editing_text_id = None;
    }

    pub fn delete_selected(&mut self) -> usize {
        if self.selected_annotation_ids.is_empty() {
            return 0;
        }
        self.push_annotations_undo();
        let before = self.annotations.len();
        let selected = &self.selected_annotation_ids;
        self.annotations.retain(|a| !selected.contains(&a.id));
        for a_id in selected {
            self.crop_baseline_footprints.remove(a_id);
        }
        let removed = before.saturating_sub(self.annotations.len());
        self.deselect_all();
        removed
    }

    pub fn hit_test_annotation(&self, point: Point, base_tolerance: f64) -> Option<Uuid> {
        let ordered = AnnotationItem::render_ordered(&self.annotations);
        for item in ordered.iter().rev() {
            if item.contains_point(point, base_tolerance) {
                return Some(item.id);
            }
        }
        None
    }

    /// Edge-click selection while a drawing tool is active: matches thin border/outline
    /// bands while letting clicks inside open shapes pass through unless an opaque
    /// `FilledRectangle` / `Blur` / `EmbeddedImage` item occludes lower layers.
    pub fn hit_test_annotation_edge(&self, point: Point, base_tolerance: f64) -> Option<Uuid> {
        let ordered = AnnotationItem::render_ordered(&self.annotations);
        for item in ordered.iter().rev() {
            if item.edge_band_contains(point, base_tolerance) {
                return Some(item.id);
            }
            if item.occludes_items_below(point, base_tolerance) {
                return None;
            }
        }
        None
    }

    pub fn move_annotation(&mut self, id: Uuid, dx: f64, dy: f64) -> bool {
        let Some(idx) = self.annotations.iter().position(|a| a.id == id) else {
            return false;
        };
        self.push_annotations_undo();
        let moved = self.annotations[idx].translated_by(dx, dy);
        self.annotations[idx] = moved;
        true
    }

    pub fn resize_annotation(&mut self, id: Uuid, new_bounds: Rect) -> bool {
        let Some(idx) = self.annotations.iter().position(|a| a.id == id) else {
            return false;
        };
        self.push_annotations_undo();
        let resized = self.annotations[idx].applying_resize_bounds(new_bounds);
        self.annotations[idx] = resized;
        true
    }

    pub fn copy_selected_annotations(&mut self) -> usize {
        let selected = &self.selected_annotation_ids;
        self.clipboard_annotations = self
            .annotations
            .iter()
            .filter(|a| selected.contains(&a.id))
            .cloned()
            .collect();
        self.paste_count = 0;
        self.clipboard_annotations.len()
    }

    pub fn paste_from_clipboard(&mut self, canvas_mouse_location: Option<Point>) -> usize {
        if self.clipboard_annotations.is_empty() {
            return 0;
        }
        self.push_annotations_undo();
        self.paste_count += 1;

        let mut union_bounds: Option<Rect> = None;
        for item in &self.clipboard_annotations {
            let b = item.selection_bounds();
            union_bounds = Some(match union_bounds {
                None => b,
                Some(u) => u.union(b),
            });
        }
        let group_bounds = union_bounds.unwrap_or(Rect::ZERO);
        let cascade = (self.paste_count.saturating_sub(1)) as f64;
        let (dx, dy) = if let Some(mouse) = canvas_mouse_location {
            let mut desired_x =
                mouse.x - group_bounds.center().x + ANNOTATION_DUPLICATION_OFFSET.0 * cascade;
            let mut desired_y =
                mouse.y - group_bounds.center().y + ANNOTATION_DUPLICATION_OFFSET.1 * cascade;
            let canvas = self.effective_content_bounds();
            let target_rect = Rect::new(
                group_bounds.x + desired_x,
                group_bounds.y + desired_y,
                group_bounds.width,
                group_bounds.height,
            )
            .clamped_inside(canvas);
            desired_x = target_rect.x - group_bounds.x;
            desired_y = target_rect.y - group_bounds.y;
            (desired_x, desired_y)
        } else {
            (
                ANNOTATION_DUPLICATION_OFFSET.0 * (self.paste_count as f64),
                ANNOTATION_DUPLICATION_OFFSET.1 * (self.paste_count as f64),
            )
        };

        let mut new_ids = Vec::with_capacity(self.clipboard_annotations.len());
        let clones = self.clipboard_annotations.clone();
        for item in clones {
            let mut dup = item.duplicated_by(dx, dy);
            if let AnnotationKind::EmbeddedImage(old_asset_id) = dup.kind
                && let Some(bmp) = self.embedded_images.get(&old_asset_id).cloned()
            {
                let new_asset_id = Uuid::new_v4();
                self.embedded_images.insert(new_asset_id, bmp);
                dup.kind = AnnotationKind::EmbeddedImage(new_asset_id);
            }
            new_ids.push(dup.id);
            self.annotations.push(dup);
        }

        self.selected_annotation_ids = new_ids.iter().copied().collect();
        self.selected_annotation_id = new_ids.last().copied();
        new_ids.len()
    }

    pub fn duplicate_selected_annotations(&mut self) -> usize {
        if self.selected_annotation_ids.is_empty() {
            return 0;
        }
        self.push_annotations_undo();
        let selected = self.selected_annotation_ids.clone();
        let sources: Vec<AnnotationItem> = self
            .annotations
            .iter()
            .filter(|a| selected.contains(&a.id))
            .cloned()
            .collect();
        if sources.is_empty() {
            return 0;
        }
        let mut new_ids = Vec::with_capacity(sources.len());
        for item in sources {
            let mut dup = item.duplicated_by(
                ANNOTATION_DUPLICATION_OFFSET.0,
                ANNOTATION_DUPLICATION_OFFSET.1,
            );
            if let AnnotationKind::EmbeddedImage(old_asset_id) = dup.kind
                && let Some(bmp) = self.embedded_images.get(&old_asset_id).cloned()
            {
                let new_asset_id = Uuid::new_v4();
                self.embedded_images.insert(new_asset_id, bmp);
                dup.kind = AnnotationKind::EmbeddedImage(new_asset_id);
            }
            new_ids.push(dup.id);
            self.annotations.push(dup);
        }
        self.selected_annotation_ids = new_ids.iter().copied().collect();
        self.selected_annotation_id = new_ids.last().copied();
        new_ids.len()
    }

    pub fn arrange_selection(&mut self, action: AnnotationArrangeAction) -> bool {
        if self.selected_annotation_ids.is_empty() || self.annotations.len() < 2 {
            return false;
        }

        // Partition into tier 0 (EmbeddedImage), tier 1 (Blur), tier 2 (Markup)
        let mut tiers: [Vec<AnnotationItem>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for item in &self.annotations {
            let idx = usize::from(item.render_tier().min(2));
            tiers[idx].push(item.clone());
        }

        let selected = &self.selected_annotation_ids;
        let mut any_changed = false;

        for tier in &mut tiers {
            let has_sel = tier.iter().any(|i| selected.contains(&i.id));
            let has_unsel = tier.iter().any(|i| !selected.contains(&i.id));
            if !has_sel || !has_unsel {
                continue;
            }
            let before_ids: Vec<Uuid> = tier.iter().map(|i| i.id).collect();
            match action {
                AnnotationArrangeAction::BringToFront => {
                    let mut unsel = Vec::new();
                    let mut sel = Vec::new();
                    for item in tier.drain(..) {
                        if selected.contains(&item.id) {
                            sel.push(item);
                        } else {
                            unsel.push(item);
                        }
                    }
                    tier.extend(unsel);
                    tier.extend(sel);
                }
                AnnotationArrangeAction::SendToBack => {
                    let mut sel = Vec::new();
                    let mut unsel = Vec::new();
                    for item in tier.drain(..) {
                        if selected.contains(&item.id) {
                            sel.push(item);
                        } else {
                            unsel.push(item);
                        }
                    }
                    tier.extend(sel);
                    tier.extend(unsel);
                }
                AnnotationArrangeAction::BringForward => {
                    for idx in (0..tier.len()).rev() {
                        if !selected.contains(&tier[idx].id) {
                            continue;
                        }
                        let moving_rect = tier[idx].render_bounds();
                        if let Some(target_idx) = ((idx + 1)..tier.len()).find(|&j| {
                            !selected.contains(&tier[j].id)
                                && tier[j].render_bounds().intersection(moving_rect).is_some()
                        }) {
                            let item = tier.remove(idx);
                            tier.insert(target_idx, item);
                        }
                    }
                }
                AnnotationArrangeAction::SendBackward => {
                    for idx in 0..tier.len() {
                        if !selected.contains(&tier[idx].id) {
                            continue;
                        }
                        let moving_rect = tier[idx].render_bounds();
                        if let Some(target_idx) = (0..idx).rev().find(|&j| {
                            !selected.contains(&tier[j].id)
                                && tier[j].render_bounds().intersection(moving_rect).is_some()
                        }) {
                            let item = tier.remove(idx);
                            tier.insert(target_idx, item);
                        }
                    }
                }
            }
            let after_ids: Vec<Uuid> = tier.iter().map(|i| i.id).collect();
            if before_ids != after_ids {
                any_changed = true;
            }
        }

        if !any_changed {
            return false;
        }
        self.push_annotations_undo();
        self.annotations = tiers.into_iter().flatten().collect();
        true
    }

    // =========================================================================
    // Crop, Auto-Crop, CutOut, Rotate & Flip
    // =========================================================================

    pub fn refresh_crop_edge_profile(&mut self) -> Option<&CropEdgeProfile> {
        let img = self.displayed_source_image();
        self.crop_edge_profile = CropContentAnalyzer::edge_profile(
            &img,
            self.source_logical_size,
            CropContentAnalyzer::DEFAULT_MAX_ANALYSIS_DIMENSION,
        );
        self.crop_edge_profile.as_ref()
    }

    pub fn snap_crop_edge(&self, position: f64, is_horizontal_edge: bool, tolerance: f64) -> f64 {
        if !self.crop_snap_to_edges {
            return position;
        }
        let Some(ref profile) = self.crop_edge_profile else {
            return position;
        };
        if is_horizontal_edge {
            CropContentAnalyzer::snap_edge(
                position,
                &profile.horizontal,
                0.0,
                self.source_logical_size.height,
                tolerance,
            )
        } else {
            CropContentAnalyzer::snap_edge(
                position,
                &profile.vertical,
                0.0,
                self.source_logical_size.width,
                tolerance,
            )
        }
    }

    pub fn apply_crop(&mut self, rect: Rect) -> bool {
        let clamped = rect
            .standardized()
            .intersection(self.source_image_bounds())
            .filter(|r| r.width >= 1.0 && r.height >= 1.0);
        let Some(clamped) = clamped else {
            return false;
        };
        self.push_image_transform_undo();
        self.crop_rect = if rect_approx_eq(clamped, self.source_image_bounds(), 0.5) {
            None
        } else {
            Some(clamped)
        };
        self.is_crop_active = false;
        self.capture_crop_baseline();
        true
    }

    pub fn clear_crop(&mut self) -> bool {
        if self.crop_rect.is_none() {
            return false;
        }
        self.push_image_transform_undo();
        self.crop_rect = None;
        self.is_crop_active = false;
        self.capture_crop_baseline();
        true
    }

    pub fn auto_crop_to_content(&mut self) -> Option<Rect> {
        let current_rect = self.base_canvas_rect();
        self.refresh_crop_edge_profile();
        let profile = self.crop_edge_profile.as_ref()?;
        let cropped = CropContentAnalyzer::content_bounds(
            current_rect,
            profile,
            CropContentAnalyzer::DEFAULT_MIN_CONTENT_SIZE,
        )?;
        self.apply_crop(cropped);
        Some(cropped)
    }

    pub fn apply_cutout(
        &mut self,
        drag_or_strip: Rect,
        orientation: CutOutOrientation,
        mode: CutOutMode,
    ) -> bool {
        let raw_strip = match AnnotateCutOutTransform::full_crossing_strip(
            drag_or_strip,
            self.source_logical_size,
            orientation,
        ) {
            Some(s) => s,
            None => return false,
        };
        let aligned_strip = AnnotateCutOutTransform::pixel_aligned_strip(
            raw_strip,
            self.source_image.width(),
            self.source_image.height(),
            self.source_logical_size,
            orientation,
        )
        .unwrap_or(raw_strip);

        let Some(new_source) = AnnotateCutOutTransform::apply_to_image(
            &self.source_image,
            aligned_strip,
            self.source_logical_size,
            orientation,
            mode,
        ) else {
            return false;
        };

        let old_logical = self.source_logical_size;
        let sx = old_logical.width / f64::from(self.source_image.width().max(1));
        let sy = old_logical.height / f64::from(self.source_image.height().max(1));
        let new_logical = Size::new(
            f64::from(new_source.width()) * sx,
            f64::from(new_source.height()) * sy,
        );

        self.push_image_transform_undo();

        self.source_image = new_source;
        if let Some(ref orig) = self.original_source_image {
            self.original_source_image = AnnotateCutOutTransform::apply_to_image(
                orig,
                aligned_strip,
                old_logical,
                orientation,
                mode,
            );
        }
        if let Some(ref cutout) = self.cutout_image {
            self.cutout_image = AnnotateCutOutTransform::apply_to_image(
                cutout,
                aligned_strip,
                old_logical,
                orientation,
                mode,
            );
        }

        // Preserve baseline status for items that were matching before cutout
        let previously_baselined: HashSet<Uuid> = self
            .annotations
            .iter()
            .filter(|item| {
                self.crop_baseline_footprints
                    .get(&item.id)
                    .is_some_and(|b| rect_approx_eq(*b, Self::canvas_footprint(item), 0.5))
            })
            .map(|i| i.id)
            .collect();

        self.annotations = self
            .annotations
            .iter()
            .map(|a| {
                AnnotateCutOutTransform::transform_annotation(a, aligned_strip, orientation, mode)
            })
            .collect();

        if let Some(crop) = self.crop_rect {
            self.crop_rect = AnnotateCutOutTransform::transform_crop_rect(
                crop,
                aligned_strip,
                new_logical,
                orientation,
                mode,
            );
        }

        self.source_logical_size = new_logical;
        self.creation_context.active_annotation_bounds = self.source_image_bounds();
        self.crop_edge_profile = None;
        self.crop_baseline_footprints.clear();
        for item in &self.annotations {
            if previously_baselined.contains(&item.id) {
                self.crop_baseline_footprints
                    .insert(item.id, Self::canvas_footprint(item));
            }
        }
        true
    }

    pub fn rotate_image_90(&mut self, dir: ImageRotationDirection) {
        self.push_image_transform_undo();
        let old_size = self.source_logical_size;
        let new_size = Size::new(old_size.height, old_size.width);

        self.source_image = AnnotateImageRotation::rotate_rgba_90(&self.source_image, dir);
        if let Some(ref orig) = self.original_source_image {
            self.original_source_image = Some(AnnotateImageRotation::rotate_rgba_90(orig, dir));
        }
        if let Some(ref cutout) = self.cutout_image {
            self.cutout_image = Some(AnnotateImageRotation::rotate_rgba_90(cutout, dir));
        }
        for bmp in self.embedded_images.values_mut() {
            *bmp = AnnotateImageRotation::rotate_rgba_90(bmp, dir);
        }

        let previously_baselined: HashSet<Uuid> = self
            .annotations
            .iter()
            .filter(|item| {
                self.crop_baseline_footprints
                    .get(&item.id)
                    .is_some_and(|b| rect_approx_eq(*b, Self::canvas_footprint(item), 0.5))
            })
            .map(|i| i.id)
            .collect();

        self.annotations = self
            .annotations
            .iter()
            .map(|a| AnnotateImageRotation::rotate_annotation(a, old_size, dir))
            .collect();

        if let Some(crop) = self.crop_rect {
            let rotated = AnnotateImageRotation::rotated_rect(crop, old_size, dir);
            self.crop_rect =
                rotated.intersection(Rect::new(0.0, 0.0, new_size.width, new_size.height));
        }

        self.source_logical_size = new_size;
        self.creation_context.active_annotation_bounds = self.source_image_bounds();
        self.crop_edge_profile = None;
        self.crop_baseline_footprints.clear();
        for item in &self.annotations {
            if previously_baselined.contains(&item.id) {
                self.crop_baseline_footprints
                    .insert(item.id, Self::canvas_footprint(item));
            }
        }
    }

    pub fn flip_image(&mut self, axis: ImageFlipAxis) {
        self.push_image_transform_undo();
        let size = self.source_logical_size;

        self.source_image = AnnotateImageRotation::flip_rgba(&self.source_image, axis);
        if let Some(ref orig) = self.original_source_image {
            self.original_source_image = Some(AnnotateImageRotation::flip_rgba(orig, axis));
        }
        if let Some(ref cutout) = self.cutout_image {
            self.cutout_image = Some(AnnotateImageRotation::flip_rgba(cutout, axis));
        }
        for bmp in self.embedded_images.values_mut() {
            *bmp = AnnotateImageRotation::flip_rgba(bmp, axis);
        }

        let previously_baselined: HashSet<Uuid> = self
            .annotations
            .iter()
            .filter(|item| {
                self.crop_baseline_footprints
                    .get(&item.id)
                    .is_some_and(|b| rect_approx_eq(*b, Self::canvas_footprint(item), 0.5))
            })
            .map(|i| i.id)
            .collect();

        self.annotations = self
            .annotations
            .iter()
            .map(|a| AnnotateImageRotation::flip_annotation(a, size, axis))
            .collect();

        if let Some(crop) = self.crop_rect {
            self.crop_rect = Some(AnnotateImageRotation::flipped_rect(crop, size, axis));
        }

        self.crop_edge_profile = None;
        self.crop_baseline_footprints.clear();
        for item in &self.annotations {
            if previously_baselined.contains(&item.id) {
                self.crop_baseline_footprints
                    .insert(item.id, Self::canvas_footprint(item));
            }
        }
    }

    // =========================================================================
    // Image Adjustments & Foreground Subject Cutout
    // =========================================================================

    pub fn set_image_adjustments(&mut self, adjustments: ImageAdjustments) {
        self.image_adjustments = adjustments.clamped();
    }

    pub fn commit_image_adjustments(&mut self, new_adjustments: ImageAdjustments) {
        let prev = self.image_adjustments;
        let clamped = new_adjustments.clamped();
        if prev != clamped {
            self.push_image_adjustments_undo(prev);
            self.image_adjustments = clamped;
        }
    }

    pub fn extract_subject_cutout(
        &mut self,
        models_dir: Option<&Path>,
    ) -> Result<ForegroundAutoCropDecision> {
        let base = self
            .original_source_image
            .clone()
            .unwrap_or_else(|| self.source_image.clone());
        let dyn_img = DynamicImage::ImageRgba8(base.clone());
        let result = ForegroundCutoutService::extract_foreground(&dyn_img, models_dir)?;

        self.push_image_transform_undo();
        if self.original_source_image.is_none() {
            self.original_source_image = Some(base);
        }
        self.cutout_image = Some(result.image);
        self.has_subject_cutout = true;
        Ok(result.auto_crop)
    }

    pub fn set_subject_cutout_enabled(&mut self, enabled: bool) -> bool {
        if enabled && self.cutout_image.is_none() {
            return false;
        }
        self.has_subject_cutout = enabled;
        true
    }

    // =========================================================================
    // Measure, Highlighter Snap, Redact & Translate Helpers
    // =========================================================================

    pub fn measure_span_at(
        &mut self,
        origin: Point,
        axis: MeasureAxis,
        tolerance: u8,
        unit: MeasureUnit,
    ) -> Result<Uuid> {
        let img = self.displayed_source_image();
        let w = f64::from(img.width().max(1));
        let h = f64::from(img.height().max(1));
        let sx = w / self.source_logical_size.width.max(1.0);
        let sy = h / self.source_logical_size.height.max(1.0);

        let raster = MeasureRaster::from_rgba_image(img)?;
        let px_origin = MeasurePixel::new(
            (origin.x * sx).round() as i32,
            (origin.y * sy).round() as i32,
        );
        let span = MeasureEdgeScanner::span(&raster, px_origin, axis, i32::from(tolerance));
        let min_x = f64::from(span.left) / sx;
        let max_x = f64::from(span.right + 1) / sx;
        let min_y = f64::from(span.top) / sy;
        let max_y = f64::from(span.bottom + 1) / sy;

        let bounds = MeasureGeometry::span_bounds(axis, origin, min_x, max_x, min_y, max_y);
        let geom = MeasureGeometry::span(bounds, axis, origin, Size::new(sx, sy), unit);
        let item = AnnotationItem::new(
            AnnotationKind::Measurement(geom),
            bounds,
            self.creation_context.properties.clone(),
        );
        Ok(self.add_annotation(item))
    }

    pub fn apply_highlighter_text_snap(
        &mut self,
        start: Point,
        current: Point,
        path: &[Point],
        lines: &[OcrLine],
        blocks: &[OcrTextBlock],
        tolerance: f64,
    ) -> Vec<Uuid> {
        let segments =
            AnnotateTextSnapping::snap_segments(start, current, path, lines, blocks, tolerance);
        if segments.is_empty() {
            return Vec::new();
        }
        self.push_annotations_undo();
        let mut created = Vec::with_capacity(segments.len());
        for seg in segments {
            let mut props = self.creation_context.properties.clone();
            props.stroke_width = seg.stroke_width();
            props.opacity = props.opacity.min(0.45);
            let pts = seg.points();
            let bounds = Rect::from_points(seg.start, seg.end);
            let item = AnnotationItem::new(AnnotationKind::Highlight(pts), bounds, props);
            created.push(item.id);
            self.annotations.push(item);
        }
        self.selected_annotation_ids = created.iter().copied().collect();
        self.selected_annotation_id = created.last().copied();
        created
    }

    pub fn apply_sensitive_redaction(
        &mut self,
        words: &[OcrWord],
        lines: &[OcrLine],
        categories: &[SensitiveCategory],
        blur_type: BlurType,
        models_dir: Option<&Path>,
    ) -> SensitiveRedactionReport {
        let img = self.displayed_source_image();
        let (rects, visual_region_count) = AnnotateSensitiveRedactionService::detect_regions(
            &img, words, lines, categories, models_dir,
        );
        if rects.is_empty() {
            return SensitiveRedactionReport {
                created_ids: Vec::new(),
                region_count: 0,
                visual_region_count,
            };
        }

        // Convert pixel rects to logical point space if needed
        let sx = self.source_logical_size.width / f64::from(img.width().max(1));
        let sy = self.source_logical_size.height / f64::from(img.height().max(1));

        self.push_annotations_undo();
        let mut created_ids = Vec::with_capacity(rects.len());
        for r in &rects {
            let logical = Rect::new(r.x * sx, r.y * sy, r.width * sx, r.height * sy);
            let mut props = self.creation_context.properties.clone();
            props.stroke_width = 16.0;
            let item = AnnotationItem::new(AnnotationKind::Blur(blur_type), logical, props);
            created_ids.push(item.id);
            self.annotations.push(item);
        }
        if let Some(&last) = created_ids.last() {
            self.selected_annotation_ids = created_ids.iter().copied().collect();
            self.selected_annotation_id = Some(last);
        }

        SensitiveRedactionReport {
            created_ids,
            region_count: rects.len(),
            visual_region_count,
        }
    }

    pub fn apply_translated_blocks(
        &mut self,
        entries: &[(OcrTextBlock, String)],
        target_language: &str,
        font_name: Option<String>,
    ) -> Vec<Uuid> {
        if entries.is_empty() {
            return Vec::new();
        }
        let img = self.displayed_source_image();
        let group_id = Uuid::new_v4();
        let mut base_props = self.creation_context.properties.clone();
        if let Some(fname) = font_name {
            base_props.font_name = fname;
        }
        self.push_annotations_undo();
        let mut created = Vec::with_capacity(entries.len());
        for (block, translated) in entries {
            let (t_block, grown_bounds, props) = AnnotateAutoTranslateLayout::build_block(
                &img,
                self.source_logical_size,
                block,
                translated,
                target_language,
                group_id,
                &base_props,
            );
            let item =
                AnnotationItem::new(AnnotationKind::Translation(t_block), grown_bounds, props);
            created.push(item.id);
            self.annotations.push(item);
        }
        if let Some(&last) = created.last() {
            self.selected_annotation_ids = created.iter().copied().collect();
            self.selected_annotation_id = Some(last);
        }
        created
    }

    // =========================================================================
    // Combine Mode Helpers
    // =========================================================================

    pub fn add_embedded_image_at(
        &mut self,
        image: RgbaImage,
        bounds: Rect,
        anchor: Option<(Uuid, CombineDropEdge)>,
    ) -> Uuid {
        self.push_image_transform_undo();
        let asset_id = Uuid::new_v4();
        let resolved_bounds = if let Some((anchor_id, edge)) = anchor {
            let mut occupied = vec![self.base_canvas_rect()];
            let mut anchor_rect = self.base_canvas_rect();
            for item in &self.annotations {
                if let AnnotationKind::EmbeddedImage(_) = item.kind {
                    if item.id == anchor_id {
                        anchor_rect = item.bounds;
                    }
                    occupied.push(item.bounds);
                }
            }
            CombineImagesLayout::beside_bounds(
                Size::new(f64::from(image.width()), f64::from(image.height())),
                edge,
                anchor_rect,
                self.combine_gap,
                &occupied,
            )
        } else {
            bounds.standardized()
        };

        self.embedded_images.insert(asset_id, image);
        let item = AnnotationItem::new(
            AnnotationKind::EmbeddedImage(asset_id),
            resolved_bounds,
            self.creation_context.properties.clone(),
        );
        let id = item.id;
        self.annotations.push(item);
        self.select_single(Some(id));
        id
    }

    pub fn add_stamp(&mut self, stamp: StampAnnotation, bounds: Rect, opacity: f64) -> Uuid {
        let mut props = self.creation_context.properties.clone();
        props.opacity = AnnotationProperties::clamped_opacity(opacity);
        let item = AnnotationItem::new(AnnotationKind::Stamp(stamp), bounds.standardized(), props);
        self.add_annotation(item)
    }

    pub fn add_embedded_image_item_metadata(
        &self,
        asset_id: Uuid,
        bounds: Rect,
    ) -> Option<EmbeddedImageItem> {
        let img = self.embedded_images.get(&asset_id)?;
        let mut png_bytes = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut cursor, image::ImageFormat::Png)
            .ok()?;
        Some(EmbeddedImageItem {
            id: Uuid::new_v4(),
            asset_id,
            bounds,
            image_data: png_bytes,
        })
    }

    // =========================================================================
    // Snapshot & Final Export
    // =========================================================================

    pub fn make_render_snapshot(&self, editor_mode: EditorMode) -> AnnotateRenderSnapshot {
        let visible_annotations = if self.excludes_translations_from_export {
            self.annotations
                .iter()
                .filter(|a| !matches!(a.kind, AnnotationKind::Translation(_)))
                .cloned()
                .collect()
        } else {
            self.annotations.clone()
        };

        let mockup = match editor_mode {
            EditorMode::Mockup => self
                .mockup_transform
                .or_else(|| Some(self.mockup_preset.to_transform(self.effects.shadow))),
            EditorMode::Annotate | EditorMode::Preview => None,
        };

        AnnotateRenderSnapshot {
            source_image: self.displayed_source_image(),
            source_logical_size: self.source_logical_size,
            editor_mode,
            is_combine_mode: self.is_combine_mode,
            effective_content_bounds: self.effective_content_bounds(),
            crop_rect: self.crop_rect,
            annotations: visible_annotations,
            embedded_images: self.embedded_images.clone(),
            effects: self.effects.clone(),
            mockup,
        }
    }

    pub fn export_final_image(&self, editor_mode: EditorMode) -> Result<RgbaImage> {
        let snapshot = self.make_render_snapshot(editor_mode);
        AnnotateExporter::render_final_image(&snapshot)
    }
}

fn rect_approx_eq(a: Rect, b: Rect, tol: f64) -> bool {
    (a.x - b.x).abs() <= tol
        && (a.y - b.y).abs() <= tol
        && (a.width - b.width).abs() <= tol
        && (a.height - b.height).abs() <= tol
}
