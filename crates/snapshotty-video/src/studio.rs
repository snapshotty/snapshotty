use std::collections::HashMap;
use std::f64::consts::{PI, TAU};
use std::io::Write;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use image::{Rgba, RgbaImage};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use snapshotty_annotate::background::{
    cairo_rounded_rect_path, cairo_surface_to_rgba, rgba_to_cairo_surface,
};
use snapshotty_core::{Color, Point, Rect, Size, SnapshottyPaths};
use snapshotty_db::{
    MouseSample, MouseSampleInterpolator, RecordedClick, RecordedClickButton, RecordedClickPhase,
    RecordedCursorChange, RecordingCameraSource, RecordingCursorCapture, RecordingMetadata,
    RecordingMetadataStore, RecordingSidecarKind,
};
use uuid::Uuid;

use crate::timeline::{TimelinePlacement, TimelineSequenceMap};
use crate::zoom_autofocus::{
    AutoFocusCameraSample, VideoEditorAutoFocusEngine, ZoomCalculator, ZoomSegment,
};

fn default_true() -> bool {
    true
}

// =============================================================================
// 1. SpeedSegment
// =============================================================================

/// A playback-speed (timelapse / slow-motion) segment authored on the structural timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedSegment {
    pub id: Uuid,
    /// Start position in structural timeline seconds.
    pub start_time: f64,
    /// Segment length in structural timeline seconds (`>= 0.5`).
    pub duration: f64,
    /// Playback multiplier (`0.25..=8.0`).
    pub rate: f64,
    #[serde(default = "default_true")]
    pub is_enabled: bool,
}

impl SpeedSegment {
    pub const PRESETS: [f64; 6] = [0.25, 0.5, 1.0, 2.0, 4.0, 8.0];
    pub const MIN_RATE: f64 = 0.25;
    pub const MAX_RATE: f64 = 8.0;
    pub const DEFAULT_RATE: f64 = 2.0;
    pub const MIN_DURATION: f64 = 0.5;
    pub const DEFAULT_DURATION: f64 = 3.0;

    pub fn new(start_time: f64, duration: f64, rate: f64) -> Self {
        Self {
            id: Uuid::new_v4(),
            start_time: start_time.max(0.0),
            duration: duration.max(Self::MIN_DURATION),
            rate: Self::clamp_rate(rate),
            is_enabled: true,
        }
    }

    pub fn centered(at_time: f64, duration: f64, rate: f64) -> Self {
        let dur = duration.max(Self::MIN_DURATION);
        Self::new((at_time - dur * 0.5).max(0.0), dur, rate)
    }

    pub fn clamp_rate(rate: f64) -> f64 {
        if !rate.is_finite() {
            return 1.0;
        }
        rate.clamp(Self::MIN_RATE, Self::MAX_RATE)
    }

    pub fn end_time(&self) -> f64 {
        self.start_time + self.duration
    }

    pub fn contains(&self, time: f64) -> bool {
        time >= self.start_time && time < self.end_time()
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start_time < other.end_time() && self.end_time() > other.start_time
    }

    pub fn clamped_to(&self, video_duration: f64) -> Self {
        let mut copy = self.clone();
        let max_start = (video_duration - Self::MIN_DURATION).max(0.0);
        copy.start_time = self.start_time.clamp(0.0, max_start);
        copy.duration = self
            .duration
            .min((video_duration - copy.start_time).max(Self::MIN_DURATION))
            .max(Self::MIN_DURATION);
        copy
    }
}

// =============================================================================
// 2. Motion Blur Settings & Velocity / Shutter Engine
// =============================================================================

fn default_shutter_strength() -> f64 {
    VideoEditorMotionBlurSettings::DEFAULT_SHUTTER_STRENGTH
}

/// Shutter-angle motion blur configuration for camera zooms/pans and Studio cursor flicks.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorMotionBlurSettings {
    #[serde(default = "default_true")]
    pub is_enabled: bool,
    #[serde(default = "default_shutter_strength")]
    pub shutter_strength: f64,
    #[serde(default = "default_true")]
    pub cursor_blur_enabled: bool,
}

impl Default for VideoEditorMotionBlurSettings {
    fn default() -> Self {
        Self {
            is_enabled: true,
            shutter_strength: Self::DEFAULT_SHUTTER_STRENGTH,
            cursor_blur_enabled: true,
        }
    }
}

impl VideoEditorMotionBlurSettings {
    pub const STRENGTH_RANGE: RangeInclusive<f64> = 0.0..=1.0;
    pub const DEFAULT_SHUTTER_STRENGTH: f64 = 0.65;

    pub fn new(is_enabled: bool, shutter_strength: f64, cursor_blur_enabled: bool) -> Self {
        Self {
            is_enabled,
            shutter_strength: Self::clamp_strength(shutter_strength),
            cursor_blur_enabled,
        }
    }

    pub fn disabled() -> Self {
        Self {
            is_enabled: false,
            shutter_strength: 0.0,
            cursor_blur_enabled: false,
        }
    }

    pub fn clamp_strength(value: f64) -> f64 {
        if !value.is_finite() {
            return 0.0;
        }
        value.clamp(*Self::STRENGTH_RANGE.start(), *Self::STRENGTH_RANGE.end())
    }

    pub fn effective_camera_strength(&self) -> f64 {
        if self.is_enabled {
            Self::clamp_strength(self.shutter_strength)
        } else {
            0.0
        }
    }

    pub fn effective_cursor_strength(&self) -> f64 {
        if self.is_enabled && self.cursor_blur_enabled {
            Self::clamp_strength(self.shutter_strength)
        } else {
            0.0
        }
    }

    pub fn has_active_blur(&self) -> bool {
        self.effective_camera_strength() > 0.001 || self.effective_cursor_strength() > 0.001
    }
}

/// Normalized top-left UV viewport sample inside the camera shutter exposure window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShutterTap {
    pub uv_min_x: f32,
    pub uv_min_y: f32,
    pub uv_span_x: f32,
    pub uv_span_y: f32,
    pub weight: f32,
}

/// Complete physical shutter integration plan for one rendered frame.
#[derive(Debug, Clone, PartialEq)]
pub struct ShutterPlan {
    pub taps: Vec<ShutterTap>,
    pub max_corner_travel_px: f64,
    pub pan_velocity_px: Point,
    pub pan_angle_radians: f64,
    pub zoom_delta_ratio: f64,
    pub zoom_center_normalized: Point,
}

impl Default for ShutterPlan {
    fn default() -> Self {
        Self::inactive()
    }
}

impl ShutterPlan {
    pub fn inactive() -> Self {
        Self {
            taps: Vec::new(),
            max_corner_travel_px: 0.0,
            pan_velocity_px: Point::ZERO,
            pan_angle_radians: 0.0,
            zoom_delta_ratio: 0.0,
            zoom_center_normalized: Point::new(0.5, 0.5),
        }
    }

    pub fn is_active(&self) -> bool {
        self.taps.len() > 1 && self.max_corner_travel_px >= 0.9
    }
}

/// One sample offset `(dx, dy, weight)` in a 1D directional velocity blur kernel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirectionalBlurTap {
    pub dx: f64,
    pub dy: f64,
    pub weight: f64,
}

/// Instantaneous cursor velocity motion-blur vector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorMotionVector {
    pub radius_px: f64,
    pub angle_radians: f64,
}

/// Physical shutter-angle and directional velocity blur engine for camera zooms/pans and cursor flicks.
pub struct MotionBlurEngine;

impl MotionBlurEngine {
    pub const MIN_CORNER_TRAVEL_PX: f64 = 1.8;
    pub const CURSOR_DEAD_ZONE_PX: f64 = 2.2;
    pub const REFERENCE_DIMENSION: f64 = 1080.0;
    pub const MAX_SHUTTER_TAPS: usize = 21;

    /// Samples the continuous camera trajectory across `[time - shutter_half, time + shutter_half]`
    /// to build raised-cosine weighted UV viewports.
    pub fn shutter_plan(
        time: f64,
        frame_duration: f64,
        frame_size: Size,
        segments: &[ZoomSegment],
        auto_focus_paths: &HashMap<Uuid, Vec<AutoFocusCameraSample>>,
        transition_duration: f64,
        settings: &VideoEditorMotionBlurSettings,
    ) -> ShutterPlan {
        let strength = settings.effective_camera_strength();
        if strength <= 0.001
            || frame_size.width <= 1.0
            || frame_size.height <= 1.0
            || segments.is_empty()
        {
            return ShutterPlan::inactive();
        }

        let dt = frame_duration.clamp(1.0 / 120.0, 1.0 / 15.0);
        let shutter_half = dt * (0.25 + 0.65 * strength);
        let t_prev = (time - shutter_half).max(0.0);
        let t_next = time + shutter_half;

        let prev_state = VideoEditorAutoFocusEngine::resolved_camera_state(
            t_prev,
            segments,
            auto_focus_paths,
            transition_duration,
        );
        let now_state = VideoEditorAutoFocusEngine::resolved_camera_state(
            time,
            segments,
            auto_focus_paths,
            transition_duration,
        );
        let next_state = VideoEditorAutoFocusEngine::resolved_camera_state(
            t_next,
            segments,
            auto_focus_paths,
            transition_duration,
        );

        if prev_state.zoom_level <= 1.0001
            && now_state.zoom_level <= 1.0001
            && next_state.zoom_level <= 1.0001
        {
            return ShutterPlan::inactive();
        }

        let crop_prev = ZoomCalculator::crop_rect_for_camera(
            prev_state.center,
            prev_state.zoom_level,
            frame_size,
        );
        let crop_now = ZoomCalculator::crop_rect_for_camera(
            now_state.center,
            now_state.zoom_level,
            frame_size,
        );
        let crop_next = ZoomCalculator::crop_rect_for_camera(
            next_state.center,
            next_state.zoom_level,
            frame_size,
        );

        let eff_zoom = now_state.zoom_level.max(1.0);
        let d_left = (crop_next.min_x() - crop_prev.min_x()).abs() * eff_zoom;
        let d_right = (crop_next.max_x() - crop_prev.max_x()).abs() * eff_zoom;
        let d_top = (crop_next.min_y() - crop_prev.min_y()).abs() * eff_zoom;
        let d_bottom = (crop_next.max_y() - crop_prev.max_y()).abs() * eff_zoom;

        let max_corner_travel = d_left
            .hypot(d_top)
            .max(d_right.hypot(d_bottom))
            .max(d_left.hypot(d_bottom))
            .max(d_right.hypot(d_top));

        let dx_center = (crop_next.center().x - crop_prev.center().x) * eff_zoom;
        let dy_center = (crop_next.center().y - crop_prev.center().y) * eff_zoom;
        let pan_angle = dy_center.atan2(dx_center);
        let zoom_ratio =
            (next_state.zoom_level - prev_state.zoom_level).abs() / now_state.zoom_level.max(1.0);

        let focus_src_x = now_state.center.x * frame_size.width;
        let focus_src_y = now_state.center.y * frame_size.height;
        let norm_focus_x =
            ((focus_src_x - crop_now.min_x()) / crop_now.width.max(1.0)).clamp(0.0, 1.0);
        let norm_focus_y =
            ((focus_src_y - crop_now.min_y()) / crop_now.height.max(1.0)).clamp(0.0, 1.0);

        let res_scale =
            (frame_size.width.min(frame_size.height) / Self::REFERENCE_DIMENSION).max(0.5);
        if max_corner_travel < Self::MIN_CORNER_TRAVEL_PX * res_scale {
            return ShutterPlan {
                taps: Vec::new(),
                max_corner_travel_px: max_corner_travel,
                pan_velocity_px: Point::new(dx_center, dy_center),
                pan_angle_radians: pan_angle,
                zoom_delta_ratio: zoom_ratio,
                zoom_center_normalized: Point::new(norm_focus_x, norm_focus_y),
            };
        }

        let raw_taps = ((max_corner_travel / (1.8 * res_scale)).ceil() as usize) | 1;
        let tap_count = raw_taps.clamp(7, Self::MAX_SHUTTER_TAPS);

        let mut weights = Vec::with_capacity(tap_count);
        let mut weight_sum = 0.0f32;
        for i in 0..tap_count {
            let u = (i as f64) / ((tap_count - 1) as f64) - 0.5;
            let w = (0.35 + 0.65 * (PI * u).cos()) as f32;
            weights.push(w);
            weight_sum += w;
        }

        let inv_w = 1.0 / frame_size.width.max(1.0);
        let inv_h = 1.0 / frame_size.height.max(1.0);
        let mut taps = Vec::with_capacity(tap_count);

        for (i, &w) in weights.iter().enumerate() {
            let u = (i as f64) / ((tap_count - 1) as f64) - 0.5;
            let sample_time = (time + u * 2.0 * shutter_half).max(0.0);
            let st = VideoEditorAutoFocusEngine::resolved_camera_state(
                sample_time,
                segments,
                auto_focus_paths,
                transition_duration,
            );
            let crop = ZoomCalculator::crop_rect_for_camera(st.center, st.zoom_level, frame_size);
            taps.push(ShutterTap {
                uv_min_x: (crop.min_x() * inv_w) as f32,
                uv_min_y: (crop.min_y() * inv_h) as f32,
                uv_span_x: (crop.width * inv_w) as f32,
                uv_span_y: (crop.height * inv_h) as f32,
                weight: w / weight_sum.max(0.0001),
            });
        }

        ShutterPlan {
            taps,
            max_corner_travel_px: max_corner_travel,
            pan_velocity_px: Point::new(dx_center, dy_center),
            pan_angle_radians: pan_angle,
            zoom_delta_ratio: zoom_ratio,
            zoom_center_normalized: Point::new(norm_focus_x, norm_focus_y),
        }
    }

    /// Renders a zoomed frame with multi-tap raised-cosine shutter-angle UV integration.
    pub fn render_zoomed_with_shutter_blur(
        source: &RgbaImage,
        output_size: (u32, u32),
        plan: &ShutterPlan,
    ) -> RgbaImage {
        let (out_w, out_h) = (output_size.0.max(1), output_size.1.max(1));
        if !plan.is_active() || source.width() == 0 || source.height() == 0 {
            return image::imageops::resize(
                source,
                out_w,
                out_h,
                image::imageops::FilterType::Triangle,
            );
        }

        let src_w = source.width() as i32;
        let src_h = source.height() as i32;
        let src_wf = source.width() as f32;
        let src_hf = source.height() as f32;
        let out_wf = out_w as f32;
        let out_hf = out_h as f32;
        let src_raw = source.as_raw();
        let mut out_raw = vec![0u8; (out_w * out_h * 4) as usize];

        let n = plan.taps.len();
        let max_idx = (n - 1) as f32;

        // Rows are independent: render them in parallel (the multi-tap blur is the slowest step of
        // an export). Each pixel is computed exactly as in the sequential version.
        out_raw
            .par_chunks_mut((out_w * 4) as usize)
            .enumerate()
            .for_each(|(oy, row)| {
                let oy = oy as u32;
                let gy = oy as f32 + 0.5;
                let uv_out_y = gy / out_hf;
                for ox in 0..out_w {
                    let gx = ox as f32 + 0.5;
                    let uv_out_x = gx / out_wf;

                    // Jimenez interleaved gradient noise to decorrelate tap banding
                    let ign = if n > 2 {
                        let dot = gx * 0.067_110_56 + gy * 0.005_837_15;
                        (52.982_918 * dot.fract()).fract() - 0.5
                    } else {
                        0.0
                    };

                    let mut ar = 0.0f32;
                    let mut ag = 0.0f32;
                    let mut ab = 0.0f32;
                    let mut aa = 0.0f32;
                    let mut w_sum = 0.0f32;

                    for i in 0..n {
                        let f = ((i as f32) + ign).clamp(0.0, max_idx);
                        let i0 = (f.floor() as usize).min(n - 1);
                        let i1 = (i0 + 1).min(n - 1);
                        let frac = f - (i0 as f32);

                        let t0 = plan.taps[i0];
                        let t1 = plan.taps[i1];
                        let rx = t0.uv_min_x + (t1.uv_min_x - t0.uv_min_x) * frac;
                        let ry = t0.uv_min_y + (t1.uv_min_y - t0.uv_min_y) * frac;
                        let rw = t0.uv_span_x + (t1.uv_span_x - t0.uv_span_x) * frac;
                        let rh = t0.uv_span_y + (t1.uv_span_y - t0.uv_span_y) * frac;
                        let w = t0.weight + (t1.weight - t0.weight) * frac;

                        let u_px = (rx + uv_out_x * rw) * src_wf - 0.5;
                        let v_px = (ry + uv_out_y * rh) * src_hf - 0.5;

                        let sample = sample_bilinear_raw(src_raw, src_w, src_h, u_px, v_px);
                        ar += sample[0] * w;
                        ag += sample[1] * w;
                        ab += sample[2] * w;
                        aa += sample[3] * w;
                        w_sum += w;
                    }

                    let dst_idx = (ox * 4) as usize;
                    let inv_w_sum = 1.0 / w_sum.max(0.0001);
                    let alpha = (aa * inv_w_sum).clamp(0.0, 1.0);
                    if alpha > 1e-4 {
                        row[dst_idx] =
                            (((ar * inv_w_sum) / alpha).clamp(0.0, 1.0) * 255.0).round() as u8;
                        row[dst_idx + 1] =
                            (((ag * inv_w_sum) / alpha).clamp(0.0, 1.0) * 255.0).round() as u8;
                        row[dst_idx + 2] =
                            (((ab * inv_w_sum) / alpha).clamp(0.0, 1.0) * 255.0).round() as u8;
                        row[dst_idx + 3] = (alpha * 255.0).round() as u8;
                    }
                }
            });

        RgbaImage::from_raw(out_w, out_h, out_raw).unwrap_or_else(|| source.clone())
    }

    /// Builds a normalized 1D raised-cosine directional velocity blur kernel along `velocity_px`
    /// (displacement per frame in pixels) scaled by `strength` (`0.0..=1.0`).
    pub fn directional_velocity_kernel(
        velocity_px: Point,
        strength: f64,
    ) -> Vec<DirectionalBlurTap> {
        let clamped_strength = strength.clamp(0.0, 1.0);
        let speed = velocity_px.x.hypot(velocity_px.y);
        let span = speed * (0.30 + 0.60 * clamped_strength);
        if clamped_strength <= 0.001 || span < 1.5 {
            return vec![DirectionalBlurTap {
                dx: 0.0,
                dy: 0.0,
                weight: 1.0,
            }];
        }

        let capped_span = span.min(48.0);
        let scale = capped_span / speed.max(1e-6);
        let vx = velocity_px.x * scale;
        let vy = velocity_px.y * scale;
        let count = (((capped_span / 1.75).ceil() as usize) | 1).clamp(5, 25);

        let mut taps = Vec::with_capacity(count);
        let mut sum = 0.0;
        for i in 0..count {
            let u = (i as f64) / ((count - 1) as f64) - 0.5;
            let w = 0.35 + 0.65 * (PI * u).cos();
            taps.push(DirectionalBlurTap {
                dx: vx * u,
                dy: vy * u,
                weight: w,
            });
            sum += w;
        }
        for tap in &mut taps {
            tap.weight /= sum.max(1e-6);
        }
        taps
    }

    /// Applies directional velocity blur to `src` using [`Self::directional_velocity_kernel`].
    pub fn apply_directional_velocity_blur(
        src: &RgbaImage,
        velocity_px: Point,
        strength: f64,
    ) -> RgbaImage {
        let taps = Self::directional_velocity_kernel(velocity_px, strength);
        if taps.len() <= 1 || src.width() == 0 || src.height() == 0 {
            return src.clone();
        }

        let w = src.width();
        let h = src.height();
        let iw = w as i32;
        let ih = h as i32;
        let raw = src.as_raw();
        let mut out = vec![0u8; (w * h * 4) as usize];

        for y in 0..h {
            for x in 0..w {
                let mut ar = 0.0f32;
                let mut ag = 0.0f32;
                let mut ab = 0.0f32;
                let mut aa = 0.0f32;
                for tap in &taps {
                    let sx = (x as f32) + (tap.dx as f32);
                    let sy = (y as f32) + (tap.dy as f32);
                    let s = sample_bilinear_raw(raw, iw, ih, sx, sy);
                    let tw = tap.weight as f32;
                    ar += s[0] * tw;
                    ag += s[1] * tw;
                    ab += s[2] * tw;
                    aa += s[3] * tw;
                }
                let idx = ((y * w + x) * 4) as usize;
                let a = aa.clamp(0.0, 1.0);
                if a > 1e-4 {
                    out[idx] = ((ar / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    out[idx + 1] = ((ag / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    out[idx + 2] = ((ab / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    out[idx + 3] = (a * 255.0).round() as u8;
                }
            }
        }

        RgbaImage::from_raw(w, h, out).unwrap_or_else(|| src.clone())
    }

    pub fn cursor_motion_vector(
        velocity_norm_per_sec: Point,
        frame_duration: f64,
        frame_size: Size,
        settings: &VideoEditorMotionBlurSettings,
    ) -> Option<CursorMotionVector> {
        let strength = settings.effective_cursor_strength();
        if strength <= 0.001 || frame_size.width <= 1.0 || frame_size.height <= 1.0 {
            return None;
        }
        let dt = frame_duration.clamp(1.0 / 120.0, 1.0 / 15.0);
        let dx_px = velocity_norm_per_sec.x * frame_size.width * dt;
        let dy_px = velocity_norm_per_sec.y * frame_size.height * dt;
        let speed_px = dx_px.hypot(dy_px);

        let res_scale =
            (frame_size.width.min(frame_size.height) / Self::REFERENCE_DIMENSION).max(0.5);
        let threshold = Self::CURSOR_DEAD_ZONE_PX * res_scale;
        if speed_px <= threshold {
            return None;
        }

        let raw_radius = (speed_px - threshold) * strength * 0.42;
        let max_radius = 15.0 * res_scale;
        let radius = max_radius * (raw_radius / max_radius).tanh();
        if radius <= 0.35 {
            return None;
        }

        Some(CursorMotionVector {
            radius_px: radius,
            angle_radians: dy_px.atan2(dx_px),
        })
    }

    /// Sub-frame positions and raised-cosine weights along the cursor's curved path.
    pub fn cursor_shutter_taps(
        source_time: f64,
        frame_duration: f64,
        frame_size: Size,
        resolver: &VideoEditorCursorResolver,
        settings: &VideoEditorMotionBlurSettings,
    ) -> Vec<(Point, f64)> {
        let strength = settings.effective_cursor_strength();
        if strength <= 0.001 || frame_size.width <= 1.0 || frame_size.height <= 1.0 {
            return Vec::new();
        }

        let dt = frame_duration.clamp(1.0 / 120.0, 1.0 / 15.0);
        let shutter_half = dt * (0.22 + 0.56 * strength);
        let t0 = (source_time - shutter_half).max(0.0);
        let t1 = source_time + shutter_half;

        let (Some(f0), Some(f1)) = (resolver.resolve(t0), resolver.resolve(t1)) else {
            return Vec::new();
        };
        if f0.opacity <= 0.0 || f1.opacity <= 0.0 {
            return Vec::new();
        }

        let travel_px = ((f1.position.x - f0.position.x) * frame_size.width)
            .hypot((f1.position.y - f0.position.y) * frame_size.height);
        let res_scale =
            (frame_size.width.min(frame_size.height) / Self::REFERENCE_DIMENSION).max(0.5);
        if travel_px < Self::CURSOR_DEAD_ZONE_PX * res_scale {
            return Vec::new();
        }

        let count = (((travel_px / (2.5 * res_scale)).ceil() as usize) | 1).clamp(5, 13);
        let mut raw = Vec::with_capacity(count);
        let mut sum = 0.0;

        for i in 0..count {
            let u = (i as f64) / ((count - 1) as f64) - 0.5;
            let sample_t = (source_time + u * 2.0 * shutter_half).max(0.0);
            if let Some(frame) = resolver.resolve(sample_t)
                && frame.opacity > 0.0
            {
                let w = 0.35 + 0.65 * (PI * u).cos();
                raw.push((frame.position, w));
                sum += w;
            }
        }

        if raw.len() < 2 || sum <= 0.0001 {
            return Vec::new();
        }
        raw.into_iter().map(|(p, w)| (p, w / sum)).collect()
    }
}

fn sample_bilinear_raw(raw: &[u8], w: i32, h: i32, u: f32, v: f32) -> [f32; 4] {
    let x0 = u.floor() as i32;
    let y0 = v.floor() as i32;
    let fx = u - (x0 as f32);
    let fy = v - (y0 as f32);

    let fetch = |x: i32, y: i32| -> [f32; 4] {
        let cx = x.clamp(0, w - 1) as usize;
        let cy = y.clamp(0, h - 1) as usize;
        let idx = (cy * (w as usize) + cx) * 4;
        let a = f32::from(raw[idx + 3]) / 255.0;
        [
            (f32::from(raw[idx]) / 255.0) * a,
            (f32::from(raw[idx + 1]) / 255.0) * a,
            (f32::from(raw[idx + 2]) / 255.0) * a,
            a,
        ]
    };

    let c00 = fetch(x0, y0);
    let c10 = fetch(x0 + 1, y0);
    let c01 = fetch(x0, y0 + 1);
    let c11 = fetch(x0 + 1, y0 + 1);

    let mut out = [0.0f32; 4];
    for i in 0..4 {
        let top = c00[i] * (1.0 - fx) + c10[i] * fx;
        let bot = c01[i] * (1.0 - fx) + c11[i] * fx;
        out[i] = top * (1.0 - fy) + bot * fy;
    }
    out
}

// =============================================================================
// 3. Output -> Primary Source Time Mapping
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
struct PrimarySequenceSpan {
    start: f64,
    end: f64,
    source_start: f64,
}

/// Maps output composition time -> recording source time of the primary asset
/// (returning `None` while an inserted external file clip is playing).
#[derive(Debug, Clone)]
pub struct VideoEditorSourceTimeMapping {
    sequence_map: Option<TimelineSequenceMap>,
    spans: Option<Vec<PrimarySequenceSpan>>,
}

impl VideoEditorSourceTimeMapping {
    pub fn identity() -> Self {
        Self {
            sequence_map: None,
            spans: None,
        }
    }

    pub fn new(
        sequence_map: TimelineSequenceMap,
        playback_placements: &[TimelinePlacement],
    ) -> Self {
        let spans = playback_placements
            .iter()
            .filter(|p| p.clip.is_primary())
            .map(|p| PrimarySequenceSpan {
                start: p.start,
                end: p.end,
                source_start: p.source_axis_start,
            })
            .collect();
        Self {
            sequence_map: Some(sequence_map),
            spans: Some(spans),
        }
    }

    pub fn source_time(&self, output_time: f64) -> Option<f64> {
        let Some(spans) = &self.spans else {
            return Some(output_time);
        };
        let seq_time = self
            .sequence_map
            .as_ref()
            .map_or(output_time, |m| m.to_sequence(output_time));
        let span = spans
            .iter()
            .find(|s| seq_time >= s.start - 0.0001 && seq_time < s.end + 0.0001)?;
        Some(span.source_start + (seq_time - span.start).clamp(0.0, span.end - span.start))
    }
}

// =============================================================================
// 4. Studio Cursor Settings, Resolver, Cairo Layer, and Click Sound Synthesizer
// =============================================================================

/// Click visual highlight style for Studio cursor overlays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CursorClickEffect {
    None,
    #[default]
    Ripple,
    #[serde(alias = "ring")]
    HeldRing,
}

fn default_cursor_size() -> f64 {
    1.0
}

fn default_cursor_smoothing() -> f64 {
    0.5
}

fn default_idle_delay() -> f64 {
    1.5
}

fn default_click_color() -> Color {
    Color::rgba(0.2, 0.55, 1.0, 0.6)
}

fn default_click_volume() -> f64 {
    0.6
}

/// Editable Studio cursor settings (`show`, `size`, `smoothing`, `hide_when_idle`, `click_effect`, `click_sound`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorCursorSettings {
    #[serde(default = "default_true", alias = "isVisible")]
    pub show: bool,
    #[serde(default = "default_cursor_size", alias = "scale")]
    pub size: f64,
    #[serde(default = "default_cursor_smoothing")]
    pub smoothing: f64,
    #[serde(default)]
    pub hide_when_idle: bool,
    #[serde(default = "default_idle_delay")]
    pub idle_delay: f64,
    #[serde(default)]
    pub always_use_arrow: bool,
    #[serde(default)]
    pub click_effect: CursorClickEffect,
    #[serde(default = "default_click_color")]
    pub click_color: Color,
    #[serde(default)]
    pub click_sound: bool,
    #[serde(default = "default_click_volume", alias = "clickSoundVolume")]
    pub click_volume: f64,
}

impl Default for VideoEditorCursorSettings {
    fn default() -> Self {
        Self {
            show: true,
            size: 1.0,
            smoothing: 0.5,
            hide_when_idle: false,
            idle_delay: 1.5,
            always_use_arrow: false,
            click_effect: CursorClickEffect::Ripple,
            click_color: default_click_color(),
            click_sound: false,
            click_volume: 0.6,
        }
    }
}

impl VideoEditorCursorSettings {
    pub const SIZE_RANGE: RangeInclusive<f64> = 0.5..=3.0;
    pub const SMOOTHING_RANGE: RangeInclusive<f64> = 0.0..=1.0;
    pub const IDLE_DELAY_RANGE: RangeInclusive<f64> = 0.5..=5.0;
    pub const IDLE_FADE_DURATION: f64 = 0.2;

    pub fn clamped(&self) -> Self {
        Self {
            show: self.show,
            size: self
                .size
                .clamp(*Self::SIZE_RANGE.start(), *Self::SIZE_RANGE.end()),
            smoothing: self
                .smoothing
                .clamp(*Self::SMOOTHING_RANGE.start(), *Self::SMOOTHING_RANGE.end()),
            hide_when_idle: self.hide_when_idle,
            idle_delay: self.idle_delay.clamp(
                *Self::IDLE_DELAY_RANGE.start(),
                *Self::IDLE_DELAY_RANGE.end(),
            ),
            always_use_arrow: self.always_use_arrow,
            click_effect: self.click_effect,
            click_color: self.click_color,
            click_sound: self.click_sound,
            click_volume: self.click_volume.clamp(0.0, 2.0),
        }
    }

    pub fn recorded(click_effect: CursorClickEffect, click_color: Color) -> Self {
        Self {
            smoothing: 0.0,
            click_effect,
            click_color,
            ..Self::default()
        }
    }
}

/// One active ripple pulse emitted on mouse-down.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPulse {
    pub point: Point,
    pub progress: f64,
}

/// Resolved Studio cursor state at a given recording source timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCursorFrame {
    pub position: Point,
    pub image_id: Option<i32>,
    pub opacity: f64,
    pub pulses: Vec<CursorPulse>,
    pub held: Vec<Point>,
    pub velocity: Point,
}

/// Pure Studio cursor resolver with zero-lag forward-backward exponential smoothing (`tau <= 120ms`),
/// appearance stabilization, idle fade (`0.2s`), and click ripple/held-ring tracking.
#[derive(Debug, Clone)]
pub struct VideoEditorCursorResolver {
    pub settings: VideoEditorCursorSettings,
    pub capture: RecordingCursorCapture,
    pub samples: Vec<MouseSample>,
    raw_samples: Vec<MouseSample>,
    activity_times: Vec<f64>,
}

impl VideoEditorCursorResolver {
    pub const PULSE_DURATION: f64 = 0.45;
    pub const MAX_SMOOTHING_TAU: f64 = 0.12;
    pub const MINIMUM_APPEARANCE_DWELL: f64 = 0.1;
    const MOVEMENT_EPSILON: f64 = 0.0005;

    pub fn from_metadata(
        metadata: &RecordingMetadata,
        settings: VideoEditorCursorSettings,
    ) -> Self {
        let canonical = metadata.canonicalized_for_current_version();
        let capture = canonical.cursor_capture.unwrap_or_default();
        Self::new(canonical.mouse_samples, capture, settings)
    }

    pub fn new(
        mut raw_samples: Vec<MouseSample>,
        mut capture: RecordingCursorCapture,
        settings: VideoEditorCursorSettings,
    ) -> Self {
        let clamped_settings = settings.clamped();
        raw_samples.sort_by(|a, b| a.time.total_cmp(&b.time));
        capture.appearance = Self::stabilized_appearance(&capture.appearance);
        capture.clicks.sort_by(|a, b| a.time.total_cmp(&b.time));

        let smoothed = Self::smooth(
            &raw_samples,
            clamped_settings.smoothing * Self::MAX_SMOOTHING_TAU,
        );

        let mut activity = Vec::new();
        for pair in raw_samples.windows(2) {
            let a = pair[0];
            let b = pair[1];
            if (a.normalized_x - b.normalized_x).abs() > Self::MOVEMENT_EPSILON
                || (a.normalized_y - b.normalized_y).abs() > Self::MOVEMENT_EPSILON
            {
                activity.push(b.time);
            }
        }
        if let Some(first) = raw_samples.first() {
            activity.push(first.time);
        }
        activity.extend(capture.clicks.iter().map(|c| c.time));
        activity.sort_by(|a, b| a.total_cmp(b));

        Self {
            settings: clamped_settings,
            capture,
            samples: smoothed,
            raw_samples,
            activity_times: activity,
        }
    }

    pub fn updating_settings(&self, new_settings: VideoEditorCursorSettings) -> Self {
        let clamped = new_settings.clamped();
        let smoothed = if (clamped.smoothing - self.settings.smoothing).abs() <= 1e-9 {
            self.samples.clone()
        } else {
            Self::smooth(
                &self.raw_samples,
                clamped.smoothing * Self::MAX_SMOOTHING_TAU,
            )
        };
        Self {
            settings: clamped,
            capture: self.capture.clone(),
            samples: smoothed,
            raw_samples: self.raw_samples.clone(),
            activity_times: self.activity_times.clone(),
        }
    }

    /// Drops brief cursor-shape flickers shorter than `MINIMUM_APPEARANCE_DWELL` (`0.1s`),
    /// always keeping explicit hidden states.
    pub fn stabilized_appearance(appearance: &[RecordedCursorChange]) -> Vec<RecordedCursorChange> {
        if appearance.len() <= 1 {
            return appearance.to_vec();
        }
        let mut out: Vec<RecordedCursorChange> = Vec::with_capacity(appearance.len());
        for (i, change) in appearance.iter().enumerate() {
            let dwell = if i + 1 == appearance.len() {
                f64::INFINITY
            } else {
                appearance[i + 1].time - change.time
            };
            if !change.is_hidden && dwell < Self::MINIMUM_APPEARANCE_DWELL && !out.is_empty() {
                continue;
            }
            if let Some(last) = out.last()
                && last.image_id == change.image_id
                && last.is_hidden == change.is_hidden
            {
                continue;
            }
            out.push(change.clone());
        }
        out
    }

    /// Zero-lag bidirectional exponential filter (forward pass then backward pass, `tau <= 120ms`).
    pub fn smooth(samples: &[MouseSample], tau: f64) -> Vec<MouseSample> {
        if tau <= 0.0001 || samples.len() <= 2 {
            return samples.to_vec();
        }
        let mut result = samples.to_vec();
        let alpha = |dt: f64| -> f64 { 1.0 - (-dt.max(0.0) / tau).exp() };

        for i in 1..result.len() {
            let a = alpha(result[i].time - result[i - 1].time);
            result[i].normalized_x = result[i - 1].normalized_x
                + a * (result[i].normalized_x - result[i - 1].normalized_x);
            result[i].normalized_y = result[i - 1].normalized_y
                + a * (result[i].normalized_y - result[i - 1].normalized_y);
        }

        for i in (0..result.len() - 1).rev() {
            let a = alpha(result[i + 1].time - result[i].time);
            result[i].normalized_x = result[i + 1].normalized_x
                + a * (result[i].normalized_x - result[i + 1].normalized_x);
            result[i].normalized_y = result[i + 1].normalized_y
                + a * (result[i].normalized_y - result[i + 1].normalized_y);
        }

        result
    }

    pub fn idle_opacity(&self, time: f64) -> f64 {
        if !self.settings.hide_when_idle || self.activity_times.is_empty() {
            return 1.0;
        }
        if self.activity_times[0] > time {
            return 1.0;
        }
        let mut low = 0usize;
        let mut high = self.activity_times.len() - 1;
        while low < high {
            let mid = (low + high).div_ceil(2);
            if self.activity_times[mid] <= time {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let idle_for = time - self.activity_times[low] - self.settings.idle_delay;
        if idle_for <= 0.0 {
            1.0
        } else {
            (1.0 - idle_for / VideoEditorCursorSettings::IDLE_FADE_DURATION).clamp(0.0, 1.0)
        }
    }

    pub fn resolve(&self, source_time: f64) -> Option<ResolvedCursorFrame> {
        if !self.settings.show {
            return None;
        }
        let sample = MouseSampleInterpolator::sample(source_time, &self.samples)?;

        let mut pulses = Vec::new();
        let mut held = Vec::new();

        if self.settings.click_effect != CursorClickEffect::None {
            let mut open_downs: Vec<(RecordedClickButton, &RecordedClick)> = Vec::new();
            for click in &self.capture.clicks {
                if click.time > source_time {
                    break;
                }
                match click.phase {
                    RecordedClickPhase::Down => {
                        if let Some(slot) = open_downs.iter_mut().find(|(b, _)| *b == click.button)
                        {
                            slot.1 = click;
                        } else {
                            open_downs.push((click.button, click));
                        }
                        let age = source_time - click.time;
                        if self.settings.click_effect == CursorClickEffect::Ripple
                            && (0.0..Self::PULSE_DURATION).contains(&age)
                        {
                            let pos = MouseSampleInterpolator::sample(click.time, &self.samples)
                                .map_or_else(|| click.normalized_point(), |s| s.normalized_point());
                            pulses.push(CursorPulse {
                                point: pos,
                                progress: age / Self::PULSE_DURATION,
                            });
                        }
                    }
                    RecordedClickPhase::Up => {
                        open_downs.retain(|(b, _)| *b != click.button);
                    }
                }
            }
            if self.settings.click_effect == CursorClickEffect::HeldRing {
                open_downs.sort_by(|a, b| a.1.time.total_cmp(&b.1.time));
                for _ in open_downs {
                    held.push(sample.normalized_point());
                }
            }
        }

        let change = self.capture.appearance_at(source_time);
        let is_hidden = change.is_some_and(|c| c.is_hidden) || !sample.is_inside_capture;
        let opacity = if is_hidden {
            0.0
        } else {
            self.idle_opacity(source_time)
        };
        let image_id = if self.settings.always_use_arrow {
            None
        } else {
            change.and_then(|c| c.image_id)
        };

        if opacity <= 0.0 && pulses.is_empty() && held.is_empty() {
            return None;
        }

        let velocity = if opacity > 0.0 {
            self.velocity_at(source_time)
        } else {
            Point::ZERO
        };

        Some(ResolvedCursorFrame {
            position: sample.normalized_point(),
            image_id,
            opacity,
            pulses,
            held,
            velocity,
        })
    }

    fn velocity_at(&self, time: f64) -> Point {
        if self.samples.len() < 2 {
            return Point::ZERO;
        }
        let half_window = 0.008;
        let t0 = (time - half_window).max(self.samples[0].time);
        let t1 = (time + half_window).min(self.samples[self.samples.len() - 1].time);
        let dt = t1 - t0;
        if dt <= 0.0005 {
            return Point::ZERO;
        }
        let (Some(a), Some(b)) = (
            MouseSampleInterpolator::sample(t0, &self.samples),
            MouseSampleInterpolator::sample(t1, &self.samples),
        ) else {
            return Point::ZERO;
        };
        if !a.is_inside_capture || !b.is_inside_capture {
            return Point::ZERO;
        }
        Point::new(
            (b.normalized_x - a.normalized_x) / dt,
            (b.normalized_y - a.normalized_y) / dt,
        )
    }
}

/// Rasterized cursor sprite + logical hotspot/size in points.
#[derive(Debug, Clone)]
pub struct CursorSprite {
    pub image: RgbaImage,
    pub hotspot: Point,
    pub point_size: Size,
}

impl CursorSprite {
    /// Synthesizes a clean high-DPI standard pointer arrow sprite with white outline and dark fill.
    pub fn default_arrow() -> Result<Self> {
        let px_w = 48;
        let px_h = 48;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, px_w, px_h)
            .map_err(|e| anyhow::anyhow!("arrow surface failed: {e}"))?;
        {
            let cr = cairo::Context::new(&surf)
                .map_err(|e| anyhow::anyhow!("arrow context failed: {e}"))?;
            cr.scale(2.0, 2.0);
            // Classic pointer silhouette inside 24x24 pt box, hotspot at (2, 2)
            cr.move_to(2.0, 2.0);
            cr.line_to(2.0, 19.0);
            cr.line_to(6.6, 14.8);
            cr.line_to(9.8, 21.5);
            cr.line_to(12.4, 20.2);
            cr.line_to(9.2, 13.6);
            cr.line_to(15.2, 13.6);
            cr.close_path();

            cr.set_source_rgba(1.0, 1.0, 1.0, 0.98);
            cr.set_line_width(2.2);
            cr.set_line_join(cairo::LineJoin::Round);
            cr.stroke_preserve()?;

            cr.set_source_rgba(0.08, 0.08, 0.10, 1.0);
            cr.fill()?;
        }
        let rgba = cairo_surface_to_rgba(&mut surf)?;
        Ok(Self {
            image: rgba,
            hotspot: Point::new(2.0, 2.0),
            point_size: Size::new(24.0, 24.0),
        })
    }
}

/// Cairo source-space Studio cursor compositor (cursor sprite, click ripples, held rings, motion blur).
#[derive(Debug, Clone)]
pub struct CursorLayer {
    pub resolver: VideoEditorCursorResolver,
    pub mapping: VideoEditorSourceTimeMapping,
    pub capture_size: Size,
    pub sprites: HashMap<i32, CursorSprite>,
    pub arrow: CursorSprite,
    pub motion_blur: VideoEditorMotionBlurSettings,
}

impl CursorLayer {
    pub const RIPPLE_DIAMETER_PT: f64 = 50.0;
    pub const HOLD_DIAMETER_PT: f64 = 36.0;
    pub const RING_WIDTH_PT: f64 = 2.0;

    pub fn from_metadata(
        metadata: &RecordingMetadata,
        settings: VideoEditorCursorSettings,
        mapping: VideoEditorSourceTimeMapping,
        motion_blur: VideoEditorMotionBlurSettings,
        paths: Option<&SnapshottyPaths>,
    ) -> Result<Self> {
        let mut sprites = HashMap::new();
        if let Some(capture) = &metadata.cursor_capture
            && let Some(folder) = &capture.images_folder_name
            && let Some(snapshotty_paths) = paths
            && let Some(dir) = RecordingMetadataStore::sidecar_path(
                folder,
                RecordingSidecarKind::CursorImages,
                snapshotty_paths,
            )
        {
            for img_meta in &capture.images {
                let candidate = dir.join(&img_meta.file_name);
                if let Ok(dyn_img) = image::open(&candidate) {
                    sprites.insert(
                        img_meta.id,
                        CursorSprite {
                            image: dyn_img.to_rgba8(),
                            hotspot: img_meta.hotspot,
                            point_size: if img_meta.point_size.width > 0.0
                                && img_meta.point_size.height > 0.0
                            {
                                img_meta.point_size
                            } else {
                                Size::new(24.0, 24.0)
                            },
                        },
                    );
                }
            }
        }

        let capture_size =
            if metadata.capture_size.width > 0.0 && metadata.capture_size.height > 0.0 {
                metadata.capture_size
            } else {
                Size::new(1920.0, 1080.0)
            };

        Ok(Self {
            resolver: VideoEditorCursorResolver::from_metadata(metadata, settings),
            mapping,
            capture_size,
            sprites,
            arrow: CursorSprite::default_arrow()?,
            motion_blur,
        })
    }

    pub fn is_active(&self) -> bool {
        self.resolver.settings.show
            && !self.resolver.samples.is_empty()
            && self.capture_size.width > 0.0
            && self.capture_size.height > 0.0
    }

    pub fn draw_at_output_time(
        &self,
        cr: &cairo::Context,
        output_time: f64,
        frame_size: Size,
        frame_duration: f64,
    ) -> Result<()> {
        let Some(source_time) = self.mapping.source_time(output_time) else {
            return Ok(());
        };
        self.draw_at_source_time(cr, source_time, frame_size, frame_duration)
    }

    pub fn draw_at_source_time(
        &self,
        cr: &cairo::Context,
        source_time: f64,
        frame_size: Size,
        frame_duration: f64,
    ) -> Result<()> {
        let Some(frame) = self.resolver.resolve(source_time) else {
            return Ok(());
        };
        if frame_size.width <= 1.0 || frame_size.height <= 1.0 {
            return Ok(());
        }

        let pixels_per_point = frame_size.width / self.capture_size.width.max(1.0);
        let click_col = self.resolver.settings.click_color;

        // 1. Draw click ripples
        for pulse in &frame.pulses {
            let radius =
                (0.2 + 0.8 * pulse.progress) * (Self::RIPPLE_DIAMETER_PT * 0.5) * pixels_per_point;
            let alpha = (click_col.a * (1.0 - pulse.progress)).clamp(0.0, 1.0);
            Self::draw_ring(
                cr,
                pulse.point,
                radius,
                alpha,
                click_col,
                frame_size,
                pixels_per_point,
            )?;
        }

        // 2. Draw held-button rings
        for held_pt in &frame.held {
            let radius = (Self::HOLD_DIAMETER_PT * 0.5) * pixels_per_point;
            Self::draw_ring(
                cr,
                *held_pt,
                radius,
                click_col.a,
                click_col,
                frame_size,
                pixels_per_point,
            )?;
        }

        if frame.opacity <= 0.0 {
            return Ok(());
        }

        let sprite = frame
            .image_id
            .and_then(|id| self.sprites.get(&id))
            .unwrap_or(&self.arrow);
        if sprite.image.width() == 0 || sprite.image.height() == 0 {
            return Ok(());
        }

        let surf = rgba_to_cairo_surface(&sprite.image)?;
        let scale = self.resolver.settings.size * pixels_per_point;
        let draw_w = (sprite.point_size.width * scale).max(1.0);
        let draw_h = (sprite.point_size.height * scale).max(1.0);
        let sx = draw_w / f64::from(sprite.image.width());
        let sy = draw_h / f64::from(sprite.image.height());

        let paint_sprite = |norm_pos: Point, alpha: f64| -> Result<()> {
            if alpha <= 0.001 {
                return Ok(());
            }
            let px = norm_pos.x * frame_size.width - sprite.hotspot.x * scale;
            let py = norm_pos.y * frame_size.height - sprite.hotspot.y * scale;
            cr.save()?;
            cr.translate(px, py);
            cr.scale(sx, sy);
            cr.set_source_surface(&surf, 0.0, 0.0)?;
            cr.paint_with_alpha(alpha.clamp(0.0, 1.0))?;
            cr.restore()?;
            Ok(())
        };

        let taps = MotionBlurEngine::cursor_shutter_taps(
            source_time,
            frame_duration,
            frame_size,
            &self.resolver,
            &self.motion_blur,
        );
        if taps.len() >= 2 {
            for (pos, weight) in taps {
                paint_sprite(pos, weight * frame.opacity)?;
            }
        } else {
            paint_sprite(frame.position, frame.opacity)?;
        }

        Ok(())
    }

    pub fn render_onto_rgba(
        &self,
        frame: &RgbaImage,
        output_time: f64,
        frame_duration: f64,
    ) -> Result<RgbaImage> {
        let mut surf = rgba_to_cairo_surface(frame)?;
        {
            let cr = cairo::Context::new(&surf)
                .map_err(|e| anyhow::anyhow!("cursor cairo context failed: {e}"))?;
            self.draw_at_output_time(
                &cr,
                output_time,
                Size::new(f64::from(frame.width()), f64::from(frame.height())),
                frame_duration,
            )?;
        }
        cairo_surface_to_rgba(&mut surf)
    }

    fn draw_ring(
        cr: &cairo::Context,
        norm_pt: Point,
        radius: f64,
        alpha: f64,
        color: Color,
        frame_size: Size,
        pixels_per_point: f64,
    ) -> Result<()> {
        if alpha <= 0.001 || radius <= 0.5 {
            return Ok(());
        }
        let cx = norm_pt.x * frame_size.width;
        let cy = norm_pt.y * frame_size.height;
        let line_w = (Self::RING_WIDTH_PT * pixels_per_point).max(1.0);
        cr.save()?;
        cr.set_source_rgba(color.r, color.g, color.b, alpha.clamp(0.0, 1.0));
        cr.set_line_width(line_w);
        cr.arc(cx, cy, (radius - line_w * 0.5).max(0.5), 0.0, TAU);
        cr.stroke()?;
        cr.restore()?;
        Ok(())
    }
}

/// Synthesizes mono 48kHz PCM WAV click audio lanes (merging clicks `< 60ms` apart).
pub struct ClickSoundSynthesizer;

impl ClickSoundSynthesizer {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const MINIMUM_SPACING: f64 = 0.06;

    /// Generates a single 30ms filtered-noise transient + 2200Hz decaying tone click.
    pub fn single_click_samples() -> Vec<f32> {
        let sr = Self::SAMPLE_RATE as f32;
        let count = (Self::SAMPLE_RATE as usize * 3) / 100; // 30ms = 1440 samples
        let mut seed: u32 = 0x1234_5678;
        let mut previous: f32 = 0.0;
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            let t = (idx as f32) / sr;
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed as i32 as f32) / (i32::MAX as f32);
            previous += 0.35 * (noise - previous);
            let transient = previous * (-t / 0.0035).exp();
            let tone = (2.0 * std::f32::consts::PI * 2_200.0 * t).sin() * (-t / 0.007).exp() * 0.5;
            out.push((transient + tone) * 0.8);
        }
        out
    }

    /// Maps mouse-down clicks in primary clips onto output time and merges clicks `< 60ms` apart.
    pub fn output_times(
        clicks: &[RecordedClick],
        playback_placements: &[TimelinePlacement],
        sequence_map: &TimelineSequenceMap,
    ) -> Vec<f64> {
        let mut times = Vec::new();
        for click in clicks {
            if click.phase != RecordedClickPhase::Down {
                continue;
            }
            for placement in playback_placements {
                if placement.clip.is_primary()
                    && click.time >= placement.source_axis_start
                    && click.time < placement.source_axis_end
                {
                    let seq_t = placement.sequence_time_at_source(click.time);
                    times.push(sequence_map.to_output(seq_t));
                }
            }
        }
        times.sort_by(|a, b| a.total_cmp(b));
        Self::merge_close_times(&times)
    }

    pub fn merge_close_times(sorted_times: &[f64]) -> Vec<f64> {
        let mut merged: Vec<f64> = Vec::with_capacity(sorted_times.len());
        for &t in sorted_times {
            if merged
                .last()
                .is_none_or(|&prev| t - prev >= Self::MINIMUM_SPACING)
            {
                merged.push(t);
            }
        }
        merged
    }

    pub fn synthesize_mono_samples(times: &[f64], duration: f64, volume: f64) -> Vec<f32> {
        let total_frames = ((duration.max(0.01)) * f64::from(Self::SAMPLE_RATE)).round() as usize;
        let mut lane = vec![0.0f32; total_frames.max(1)];
        let vol = (volume.clamp(0.0, 2.0)) as f32;
        if vol <= 0.0 || times.is_empty() {
            return lane;
        }
        let click = Self::single_click_samples();
        for &time in times {
            if time < 0.0 {
                continue;
            }
            let start = (time * f64::from(Self::SAMPLE_RATE)).round() as usize;
            for (offset, &sample) in click.iter().enumerate() {
                let idx = start + offset;
                if idx >= lane.len() {
                    break;
                }
                lane[idx] = (lane[idx] + sample * vol).clamp(-1.0, 1.0);
            }
        }
        lane
    }

    /// Encodes a mono 48kHz 16-bit PCM RIFF WAV byte buffer.
    pub fn encode_wav_bytes(times: &[f64], duration: f64, volume: f64) -> Vec<u8> {
        let samples = Self::synthesize_mono_samples(times, duration, volume);
        encode_pcm_s16le_wav_mono(&samples, Self::SAMPLE_RATE)
    }

    pub fn write_wav_lane(times: &[f64], duration: f64, volume: f64, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let wav = Self::encode_wav_bytes(times, duration, volume);
        std::fs::write(path, wav)
            .with_context(|| format!("failed to write click WAV lane to {}", path.display()))
    }
}

pub(crate) fn encode_pcm_s16le_wav_mono(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_bytes_len = (samples.len() * 2) as u32;
    let riff_len = 36u32.saturating_add(data_bytes_len);
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // 1 channel
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes_len.to_le_bytes());
    for &s in samples {
        let i = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&i.to_le_bytes());
    }
    out
}

// =============================================================================
// 5. Studio Camera Settings, Hidden Ranges, and Cairo Layer
// =============================================================================

/// Mask shape for the Studio webcam overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CameraShape {
    #[default]
    Rectangle,
    Square,
    Circle,
}

impl CameraShape {
    pub fn from_raw(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "square" => Self::Square,
            "circle" => Self::Circle,
            _ => Self::Rectangle,
        }
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Rectangle => "rectangle",
            Self::Square => "square",
            Self::Circle => "circle",
        }
    }

    pub fn base_point_corner_radius(self, size: Size) -> f64 {
        match self {
            Self::Rectangle => 18.0,
            Self::Square => 24.0,
            Self::Circle => size.width.min(size.height) * 0.5,
        }
    }
}

/// Source-time interval during which the Studio camera overlay fades out and stays hidden.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraHiddenRange {
    pub id: Uuid,
    pub start: f64,
    pub end: f64,
}

impl CameraHiddenRange {
    pub const MIN_DURATION: f64 = 0.2;
    pub const DEFAULT_DURATION: f64 = 2.0;

    pub fn new(start: f64, end: f64) -> Self {
        let s = start.max(0.0);
        let e = end.max(s + Self::MIN_DURATION);
        Self {
            id: Uuid::new_v4(),
            start: s,
            end: e,
        }
    }
}

fn default_camera_size_fraction() -> f64 {
    VideoEditorCameraSettings::DEFAULT_SIZE_FRACTION
}

fn default_camera_center() -> Point {
    Point::new(0.85, 0.82)
}

/// Editable Studio camera layer configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorCameraSettings {
    #[serde(default = "default_true", alias = "isVisible")]
    pub show: bool,
    #[serde(default)]
    pub shape: CameraShape,
    #[serde(default = "default_camera_size_fraction", alias = "size")]
    pub size_fraction: f64,
    #[serde(default = "default_camera_center")]
    pub center: Point,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Point>,
    #[serde(default, alias = "isMirrored")]
    pub mirror: bool,
    #[serde(default)]
    pub hidden_ranges: Vec<CameraHiddenRange>,
}

impl Default for VideoEditorCameraSettings {
    fn default() -> Self {
        Self {
            show: true,
            shape: CameraShape::Rectangle,
            size_fraction: Self::DEFAULT_SIZE_FRACTION,
            center: default_camera_center(),
            anchor: None,
            mirror: false,
            hidden_ranges: Vec::new(),
        }
    }
}

impl VideoEditorCameraSettings {
    pub const SIZE_RANGE: RangeInclusive<f64> = 0.08..=0.60;
    pub const DEFAULT_SIZE_FRACTION: f64 = 0.22;
    pub const HIDE_FADE_DURATION: f64 = 0.2;
    pub const SNAP_THRESHOLD_PT: f64 = 32.0;
    pub const DEFAULT_EDGE_INSET_PT: f64 = 24.0;
    pub const DEFAULT_EDGE_INSET_FRACTION: f64 = 24.0 / 1440.0;

    pub const ANCHORS: [Point; 9] = [
        Point { x: 0.0, y: 0.0 },
        Point { x: 0.5, y: 0.0 },
        Point { x: 1.0, y: 0.0 },
        Point { x: 0.0, y: 0.5 },
        Point { x: 0.5, y: 0.5 },
        Point { x: 1.0, y: 0.5 },
        Point { x: 0.0, y: 1.0 },
        Point { x: 0.5, y: 1.0 },
        Point { x: 1.0, y: 1.0 },
    ];

    pub fn from_recorded(source: &RecordingCameraSource) -> Self {
        let mut settings = Self {
            shape: CameraShape::from_raw(&source.shape),
            mirror: source.is_mirrored,
            ..Self::default()
        };
        if source.normalized_frame.width > 0.0 {
            settings.size_fraction = source
                .normalized_frame
                .width
                .clamp(*Self::SIZE_RANGE.start(), *Self::SIZE_RANGE.end());
            settings.center = source.normalized_frame.center().clamped_unit();
        }
        settings
    }

    pub fn clamped(&self) -> Self {
        let mut ranges = self.hidden_ranges.clone();
        ranges.sort_by(|a, b| a.start.total_cmp(&b.start));
        Self {
            show: self.show,
            shape: self.shape,
            size_fraction: self
                .size_fraction
                .clamp(*Self::SIZE_RANGE.start(), *Self::SIZE_RANGE.end()),
            center: self.center.clamped_unit(),
            anchor: self.anchor,
            mirror: self.mirror,
            hidden_ranges: ranges,
        }
    }

    /// Visibility factor `0.0..=1.0` at recording source time `time`, with `0.2s` linear edge fade
    /// on both sides of every [`CameraHiddenRange`].
    pub fn visibility_at_source(&self, time: f64) -> f64 {
        let mut result = 1.0_f64;
        for range in &self.hidden_ranges {
            if time >= range.start && time < range.end {
                return 0.0;
            }
            let distance = if time < range.start {
                range.start - time
            } else {
                time - range.end
            };
            result = result.min(distance / Self::HIDE_FADE_DURATION);
        }
        result.clamp(0.0, 1.0)
    }

    /// Inserts `range`, merging overlapping or touching hidden stretches and sorting by start.
    pub fn adding_hidden_range(&self, range: CameraHiddenRange) -> Self {
        let mut copy = self.clone();
        let mut merged = range;
        copy.hidden_ranges.retain(|other| {
            if other.start <= merged.end && other.end >= merged.start {
                merged.start = merged.start.min(other.start);
                merged.end = merged.end.max(other.end);
                false
            } else {
                true
            }
        });
        copy.hidden_ranges.push(merged);
        copy.hidden_ranges
            .sort_by(|a, b| a.start.total_cmp(&b.start));
        copy
    }

    /// Computes camera target rectangle inside `video_rect` (top-left coordinates).
    pub fn rect_in_video(&self, video_rect: Rect, aspect: f64, edge_inset_fraction: f64) -> Rect {
        let size_frac = self
            .size_fraction
            .clamp(*Self::SIZE_RANGE.start(), *Self::SIZE_RANGE.end());
        let width = size_frac * video_rect.width;
        let height = match self.shape {
            CameraShape::Rectangle => width / aspect.max(0.1),
            CameraShape::Square | CameraShape::Circle => width,
        };

        if let Some(anchor) = self.anchor {
            let inset = edge_inset_fraction.max(0.0) * video_rect.width;
            let inset_x = inset.min(((video_rect.width - width) * 0.5).max(0.0));
            let inset_y = inset.min(((video_rect.height - height) * 0.5).max(0.0));
            let x = video_rect.min_x()
                + inset_x
                + anchor.x * (video_rect.width - 2.0 * inset_x - width).max(0.0);
            let y = video_rect.min_y()
                + inset_y
                + anchor.y * (video_rect.height - 2.0 * inset_y - height).max(0.0);
            return Rect::new(x, y, width, height);
        }

        let half_w = (width * 0.5).min(video_rect.width * 0.5);
        let half_h = (height * 0.5).min(video_rect.height * 0.5);
        let cx = (video_rect.min_x() + self.center.x * video_rect.width)
            .clamp(video_rect.min_x() + half_w, video_rect.max_x() - half_w);
        let cy = (video_rect.min_y() + self.center.y * video_rect.height)
            .clamp(video_rect.min_y() + half_h, video_rect.max_y() - half_h);
        Rect::new(cx - width * 0.5, cy - height * 0.5, width, height)
    }

    pub fn corner_radius_for_rect(&self, rect: Rect, reference_point_width: f64) -> f64 {
        if self.shape == CameraShape::Circle {
            return rect.width.min(rect.height) * 0.5;
        }
        let reference = if reference_point_width > 0.0 {
            reference_point_width
        } else {
            280.0
        };
        let pt_radius = self
            .shape
            .base_point_corner_radius(Size::new(reference, reference));
        (pt_radius * rect.width / reference).min(rect.width.min(rect.height) * 0.5)
    }

    /// Computes dragged `(center, snapped_anchor)` with 9-anchor 32pt Chebyshev snapping,
    /// keeping the entire camera overlay inside `video_size`.
    pub fn dragged_placement(
        start_center: Point,
        translation: Point,
        video_size: Size,
        camera_size: Size,
        edge_inset_fraction: f64,
        threshold_pt: f64,
    ) -> (Point, Option<Point>) {
        if video_size.width <= 0.0 || video_size.height <= 0.0 {
            return (start_center, None);
        }

        let half_x = (camera_size.width * 0.5 / video_size.width).min(0.5);
        let half_y = (camera_size.height * 0.5 / video_size.height).min(0.5);
        let proposed = Point::new(
            (start_center.x + translation.x / video_size.width).clamp(half_x, 1.0 - half_x),
            (start_center.y + translation.y / video_size.height).clamp(half_y, 1.0 - half_y),
        );

        let inset = edge_inset_fraction.max(0.0) * video_size.width;
        let inset_x = inset.min(((video_size.width - camera_size.width) * 0.5).max(0.0));
        let inset_y = inset.min(((video_size.height - camera_size.height) * 0.5).max(0.0));

        let mut best: Option<(Point, Point, f64)> = None;
        for anchor in Self::ANCHORS {
            let target = Point::new(
                (inset_x
                    + camera_size.width * 0.5
                    + anchor.x * (video_size.width - 2.0 * inset_x - camera_size.width).max(0.0))
                    / video_size.width,
                (inset_y
                    + camera_size.height * 0.5
                    + anchor.y * (video_size.height - 2.0 * inset_y - camera_size.height).max(0.0))
                    / video_size.height,
            );
            let dist = ((target.x - proposed.x).abs() * video_size.width)
                .max((target.y - proposed.y).abs() * video_size.height);
            if dist <= threshold_pt && best.is_none_or(|(_, _, b_dist)| dist < b_dist) {
                best = Some((anchor, target, dist));
            }
        }

        if let Some((anchor, snapped_center, _)) = best {
            (snapped_center, Some(anchor))
        } else {
            (proposed, None)
        }
    }

    pub fn overlay_aspect(source: &RecordingCameraSource) -> f64 {
        if source.point_size.height > 0.0 && source.point_size.width > 0.0 {
            source.point_size.width / source.point_size.height
        } else if source.natural_size.height > 0.0 && source.natural_size.width > 0.0 {
            source.natural_size.width / source.natural_size.height
        } else {
            16.0 / 9.0
        }
    }

    pub fn edge_inset_fraction(source: &RecordingCameraSource) -> f64 {
        if source.normalized_frame.width > 0.0 && source.point_size.width > 0.0 {
            let rec_w = source.point_size.width / source.normalized_frame.width;
            (Self::DEFAULT_EDGE_INSET_PT / rec_w).clamp(0.0, 0.1)
        } else {
            Self::DEFAULT_EDGE_INSET_FRACTION
        }
    }

    pub fn is_in_recorded_gap(source: &RecordingCameraSource, source_time: f64) -> bool {
        source
            .gaps
            .iter()
            .any(|g| source_time >= g.start && source_time < g.end)
    }
}

/// Cairo canvas-space Studio webcam compositor.
#[derive(Debug, Clone)]
pub struct CameraLayer {
    pub settings: VideoEditorCameraSettings,
    pub source: RecordingCameraSource,
    pub mapping: VideoEditorSourceTimeMapping,
}

impl CameraLayer {
    pub fn new(
        settings: VideoEditorCameraSettings,
        source: RecordingCameraSource,
        mapping: VideoEditorSourceTimeMapping,
    ) -> Self {
        Self {
            settings,
            source,
            mapping,
        }
    }

    pub fn is_active(&self) -> bool {
        self.settings.show
    }

    pub fn target_rect(&self, video_rect: Rect) -> Rect {
        self.settings.rect_in_video(
            video_rect,
            VideoEditorCameraSettings::overlay_aspect(&self.source),
            VideoEditorCameraSettings::edge_inset_fraction(&self.source),
        )
    }

    pub fn draw_at_output_time(
        &self,
        cr: &cairo::Context,
        camera_frame: &RgbaImage,
        output_time: f64,
        video_rect: Rect,
    ) -> Result<()> {
        if !self.settings.show {
            return Ok(());
        }
        let Some(source_time) = self.mapping.source_time(output_time) else {
            return Ok(());
        };
        self.draw_at_source_time(cr, camera_frame, source_time, video_rect)
    }

    pub fn draw_at_source_time(
        &self,
        cr: &cairo::Context,
        camera_frame: &RgbaImage,
        source_time: f64,
        video_rect: Rect,
    ) -> Result<()> {
        if !self.settings.show
            || VideoEditorCameraSettings::is_in_recorded_gap(&self.source, source_time)
        {
            return Ok(());
        }
        let opacity = self.settings.visibility_at_source(source_time);
        if opacity <= 0.001 || camera_frame.width() == 0 || camera_frame.height() == 0 {
            return Ok(());
        }

        let target = self.target_rect(video_rect);
        if target.width <= 1.0 || target.height <= 1.0 {
            return Ok(());
        }
        let radius = self
            .settings
            .corner_radius_for_rect(target, self.source.point_size.width);

        Self::draw_camera_rgba(
            cr,
            camera_frame,
            target,
            radius,
            self.settings.mirror,
            opacity,
        )
    }

    pub fn draw_camera_rgba(
        cr: &cairo::Context,
        camera_frame: &RgbaImage,
        target: Rect,
        corner_radius: f64,
        mirror: bool,
        opacity: f64,
    ) -> Result<()> {
        let cam_w = f64::from(camera_frame.width().max(1));
        let cam_h = f64::from(camera_frame.height().max(1));
        let scale = (target.width / cam_w).max(target.height / cam_h);
        let scaled_w = cam_w * scale;
        let scaled_h = cam_h * scale;

        let surf = rgba_to_cairo_surface(camera_frame)?;
        cr.save()?;
        cairo_rounded_rect_path(cr, target, corner_radius);
        cr.clip();

        let cx = target.center().x;
        let cy = target.center().y;
        cr.translate(cx, cy);
        if mirror {
            cr.scale(-scale, scale);
        } else {
            cr.scale(scale, scale);
        }
        cr.translate(-cam_w * 0.5, -cam_h * 0.5);
        let _ = (scaled_w, scaled_h);
        cr.set_source_surface(&surf, 0.0, 0.0)?;
        cr.paint_with_alpha(opacity.clamp(0.0, 1.0))?;
        cr.restore()?;
        Ok(())
    }
}

// =============================================================================
// 6. Captions, Transcript Service, Pango/Cairo Renderer, and Subtitle Writer
// =============================================================================

/// Word-level timestamp produced by a speech recognition engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptWord {
    pub start: f64,
    pub duration: f64,
    pub text: String,
}

impl TranscriptWord {
    pub fn end(&self) -> f64 {
        self.start + self.duration.max(0.0)
    }
}

/// One caption cue stored in recording source time of the primary asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptionSegment {
    pub id: Uuid,
    pub start_source: f64,
    pub end_source: f64,
    pub text: String,
}

impl CaptionSegment {
    pub fn new(start_source: f64, end_source: f64, text: impl Into<String>) -> Self {
        let s = start_source.max(0.0);
        let e = end_source.max(s);
        Self {
            id: Uuid::new_v4(),
            start_source: s,
            end_source: e,
            text: text.into(),
        }
    }

    pub fn duration(&self) -> f64 {
        (self.end_source - self.start_source).max(0.0)
    }
}

/// Vertical anchor for burned-in video captions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CaptionPosition {
    Top,
    #[default]
    Bottom,
}

fn default_caption_text_size() -> f64 {
    0.045
}

fn default_caption_color() -> Color {
    Color::WHITE
}

fn default_caption_bg_opacity() -> f64 {
    0.6
}

fn default_caption_margin() -> f64 {
    0.06
}

fn default_max_chars_per_line() -> usize {
    42
}

fn default_max_lines() -> usize {
    2
}

/// Style and layout settings for burned-in and exported video captions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorCaptionSettings {
    #[serde(default = "default_true", alias = "isEnabled")]
    pub show_on_video: bool,
    #[serde(default, alias = "languageIdentifier")]
    pub language: Option<String>,
    #[serde(default = "default_caption_text_size", alias = "fontSize")]
    pub text_size_fraction: f64,
    #[serde(default = "default_true", alias = "isBold")]
    pub bold: bool,
    #[serde(default = "default_caption_color")]
    pub text_color: Color,
    /// Opacity of the dark pill behind caption text (`< 0.20` draws a dark text outline instead).
    #[serde(default = "default_caption_bg_opacity")]
    pub background_opacity: f64,
    #[serde(default)]
    pub position: CaptionPosition,
    #[serde(default = "default_caption_margin")]
    pub margin: f64,
    #[serde(default = "default_true", alias = "hideDuringFastSpeed")]
    pub hide_when_fast: bool,
    #[serde(default = "default_max_chars_per_line")]
    pub max_chars_per_line: usize,
    #[serde(default = "default_max_lines")]
    pub max_lines: usize,
}

impl Default for VideoEditorCaptionSettings {
    fn default() -> Self {
        Self {
            show_on_video: true,
            language: None,
            text_size_fraction: 0.045,
            bold: true,
            text_color: Color::WHITE,
            background_opacity: 0.6,
            position: CaptionPosition::Bottom,
            margin: 0.06,
            hide_when_fast: true,
            max_chars_per_line: 42,
            max_lines: 2,
        }
    }
}

impl VideoEditorCaptionSettings {
    pub const TEXT_SIZE_RANGE: RangeInclusive<f64> = 0.025..=0.10;
    pub const MARGIN_RANGE: RangeInclusive<f64> = 0.0..=0.25;
    pub const OUTLINE_OPACITY_THRESHOLD: f64 = 0.20;
    pub const FAST_SPEED_THRESHOLD: f64 = 2.0;

    pub fn uses_text_outline(&self) -> bool {
        self.background_opacity < Self::OUTLINE_OPACITY_THRESHOLD
    }
}

/// Complete caption model (source-time segments + style settings).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorCaptions {
    #[serde(default)]
    pub segments: Vec<CaptionSegment>,
    #[serde(default)]
    pub settings: VideoEditorCaptionSettings,
}

impl VideoEditorCaptions {
    pub fn new(segments: Vec<CaptionSegment>, settings: VideoEditorCaptionSettings) -> Self {
        let mut copy = segments;
        copy.sort_by(|a, b| a.start_source.total_cmp(&b.start_source));
        Self {
            segments: copy,
            settings,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

/// Greedy line-breaker & word-to-caption segmenter supporting Latin words and CJK characters.
pub struct CaptionLineBreaker;

impl CaptionLineBreaker {
    pub fn is_cjk(ch: char) -> bool {
        matches!(
            ch as u32,
            0x3040..=0x30FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
                | 0xF900..=0xFAFF
                | 0xFF66..=0xFF9F
                | 0x20000..=0x2FA1F
        )
    }

    pub fn join_parts(parts: &[&str]) -> String {
        let mut result = String::new();
        for part in parts {
            if let (Some(last), Some(first)) = (result.chars().last(), part.chars().next())
                && !Self::is_cjk(last)
                && !Self::is_cjk(first)
            {
                result.push(' ');
            }
            result.push_str(part);
        }
        result
    }

    pub fn lines(text: &str, max_chars_per_line: usize) -> Vec<String> {
        let limit = max_chars_per_line.max(1);
        let mut out = Vec::new();
        let mut current = String::new();

        for token in Self::tokens(text) {
            let candidate = if current.is_empty() {
                token.clone()
            } else {
                Self::join_parts(&[&current, &token])
            };
            if candidate.chars().count() > limit && !current.is_empty() {
                out.push(current);
                current = token;
            } else {
                current = candidate;
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
        out
    }

    /// Wraps text into at most `max_lines` lines of `max_chars_per_line` characters,
    /// truncating overflow with an ellipsis if an explicit manual caption exceeds the box.
    pub fn constrained_lines(
        text: &str,
        max_chars_per_line: usize,
        max_lines: usize,
    ) -> Vec<String> {
        let max_l = max_lines.max(1);
        let raw_lines: Vec<String> = text
            .trim()
            .lines()
            .flat_map(|line| Self::lines(line, max_chars_per_line))
            .collect();
        if raw_lines.len() <= max_l {
            return raw_lines;
        }
        let mut kept = raw_lines[..max_l].to_vec();
        if let Some(last) = kept.last_mut() {
            let mut chars: Vec<char> = last.chars().collect();
            if chars.len() >= max_chars_per_line.max(1) {
                chars.truncate(max_chars_per_line.saturating_sub(1).max(1));
            }
            last.clear();
            last.extend(chars);
            last.push('…');
        }
        kept
    }

    fn tokens(text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        for word in text.split_whitespace() {
            let mut latin = String::new();
            for ch in word.chars() {
                if Self::is_cjk(ch) {
                    if !latin.is_empty() {
                        tokens.push(std::mem::take(&mut latin));
                    }
                    tokens.push(ch.to_string());
                } else {
                    latin.push(ch);
                }
            }
            if !latin.is_empty() {
                tokens.push(latin);
            }
        }
        tokens
    }

    /// Groups timed [`TranscriptWord`]s into `42 chars x 2 lines` [`CaptionSegment`]s.
    pub fn segment_words(
        words: &[TranscriptWord],
        max_chars_per_line: usize,
        max_lines: usize,
    ) -> Vec<CaptionSegment> {
        let max_chars = (max_chars_per_line.max(1)) * (max_lines.max(1));
        let min_duration = 1.0_f64;
        let max_duration = 6.0_f64;
        let pause_break = 0.6_f64;

        let mut cleaned: Vec<TranscriptWord> = words
            .iter()
            .filter_map(|w| {
                let t = w.text.trim();
                (!t.is_empty()).then(|| TranscriptWord {
                    start: w.start,
                    duration: w.duration.max(0.0),
                    text: t.to_string(),
                })
            })
            .collect();
        cleaned.sort_by(|a, b| a.start.total_cmp(&b.start));

        let mut split_words = Vec::new();
        for w in cleaned {
            let chars: Vec<char> = w.text.chars().collect();
            if chars.len() <= max_chars {
                split_words.push(w);
            } else {
                let mut offset = 0.0;
                for chunk in chars.chunks(max_chars) {
                    let piece: String = chunk.iter().collect();
                    let share = w.duration * (chunk.len() as f64) / (chars.len() as f64);
                    split_words.push(TranscriptWord {
                        start: w.start + offset,
                        duration: share,
                        text: piece,
                    });
                    offset += share;
                }
            }
        }

        let mut segments: Vec<CaptionSegment> = Vec::new();
        let mut current: Vec<TranscriptWord> = Vec::new();

        let flush = |buf: &mut Vec<TranscriptWord>, out: &mut Vec<CaptionSegment>| {
            if let (Some(first), Some(last)) = (buf.first(), buf.last()) {
                let refs: Vec<&str> = buf.iter().map(|w| w.text.as_str()).collect();
                out.push(CaptionSegment::new(
                    first.start,
                    last.end().max(first.start),
                    Self::join_parts(&refs),
                ));
            }
            buf.clear();
        };

        for word in split_words {
            if let (Some(first), Some(last)) = (current.first(), current.last()) {
                let mut refs: Vec<&str> = current.iter().map(|w| w.text.as_str()).collect();
                let current_joined = Self::join_parts(&refs);
                refs.push(&word.text);
                let next_joined = Self::join_parts(&refs);

                let ends_sentence = last
                    .text
                    .chars()
                    .last()
                    .is_some_and(|c| ".?!。？！…".contains(c))
                    && last.end() - first.start >= min_duration;
                let ends_clause = last
                    .text
                    .chars()
                    .last()
                    .is_some_and(|c| ",;:，、；：".contains(c))
                    && current_joined.chars().count() >= max_chars_per_line;

                if word.start - last.end() > pause_break
                    || next_joined.chars().count() > max_chars
                    || word.end() - first.start > max_duration
                    || ends_sentence
                    || ends_clause
                {
                    flush(&mut current, &mut segments);
                }
            }
            current.push(word);
        }
        flush(&mut current, &mut segments);

        for i in 0..segments.len() {
            let next_start = segments
                .get(i + 1)
                .map_or(f64::INFINITY, |next| next.start_source);
            let wanted = (segments[i].start_source + min_duration).min(next_start);
            if segments[i].end_source < wanted {
                segments[i].end_source = wanted;
            }
        }
        segments
    }
}

/// Output-time subtitle cue for SRT and WebVTT export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubtitleCue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// Indexed caption lookup in source time and output-time cue mapper across cuts & speeds.
#[derive(Debug, Clone)]
pub struct VideoEditorCaptionResolver {
    pub segments: Vec<CaptionSegment>,
    pub settings: VideoEditorCaptionSettings,
    visible: Vec<CaptionSegment>,
    max_end_through: Vec<f64>,
}

impl VideoEditorCaptionResolver {
    pub fn new(captions: &VideoEditorCaptions) -> Self {
        let mut segments = captions.segments.clone();
        segments.sort_by(|a, b| a.start_source.total_cmp(&b.start_source));
        let visible: Vec<CaptionSegment> = segments
            .iter()
            .filter(|s| !s.text.trim().is_empty())
            .cloned()
            .collect();
        let mut running = f64::NEG_INFINITY;
        let max_end_through = visible
            .iter()
            .map(|s| {
                running = running.max(s.end_source);
                running
            })
            .collect();
        Self {
            segments,
            settings: captions.settings.clone(),
            visible,
            max_end_through,
        }
    }

    pub fn segment_at_source(&self, source_time: f64, rate: f64) -> Option<&CaptionSegment> {
        if !self.settings.show_on_video {
            return None;
        }
        if self.settings.hide_when_fast && rate > VideoEditorCaptionSettings::FAST_SPEED_THRESHOLD {
            return None;
        }

        let mut low = 0usize;
        let mut high = self.visible.len();
        while low < high {
            let mid = (low + high) / 2;
            if self.visible[mid].start_source <= source_time {
                low = mid + 1;
            } else {
                high = mid;
            }
        }

        let mut idx = low;
        while idx > 0 {
            idx -= 1;
            if self.max_end_through[idx] <= source_time {
                break;
            }
            let cand = &self.visible[idx];
            if source_time < cand.end_source {
                return Some(cand);
            }
        }
        None
    }

    /// Projects source-time captions onto output time across cuts, reordered clips, and speed spans:
    /// cut footage is dropped, bisected captions split into separate cues, and back-to-back
    /// pieces with identical text merge seamlessly.
    pub fn output_cues(
        segments: &[CaptionSegment],
        playback_placements: &[TimelinePlacement],
        sequence_map: &TimelineSequenceMap,
    ) -> Vec<SubtitleCue> {
        let mut sorted_segs = segments.to_vec();
        sorted_segs.sort_by(|a, b| a.start_source.total_cmp(&b.start_source));

        // Iterate placements in timeline order so back-to-back pieces meet in output order!
        let mut raw_cues: Vec<SubtitleCue> = Vec::new();
        for placement in playback_placements {
            if !placement.clip.is_primary() {
                continue;
            }
            for seg in &sorted_segs {
                if seg.text.trim().is_empty() {
                    continue;
                }
                let start = seg.start_source.max(placement.source_axis_start);
                let end = seg.end_source.min(placement.source_axis_end);
                if end - start <= 0.01 {
                    continue;
                }
                let out_start = sequence_map.to_output(placement.sequence_time_at_source(start));
                let out_end = sequence_map.to_output(placement.sequence_time_at_source(end));
                if out_end - out_start <= 0.01 {
                    continue;
                }
                raw_cues.push(SubtitleCue {
                    start: out_start,
                    end: out_end,
                    text: seg.text.clone(),
                });
            }
        }

        raw_cues.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged: Vec<SubtitleCue> = Vec::with_capacity(raw_cues.len());
        for cue in raw_cues {
            if let Some(last) = merged.last_mut()
                && last.text == cue.text
                && (cue.start - last.end).abs() < 0.005
            {
                last.end = last.end.max(cue.end);
            } else {
                merged.push(cue);
            }
        }
        merged
    }
}

/// Discovered local CLI transcription backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptCliEngine {
    WhisperCli,
    Whisper,
    FasterWhisper,
    VoskTranscriber,
}

impl TranscriptCliEngine {
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::WhisperCli => "whisper-cli",
            Self::Whisper => "whisper",
            Self::FasterWhisper => "faster-whisper",
            Self::VoskTranscriber => "vosk-transcriber",
        }
    }
}

/// Probes installed speech-to-text CLIs (`whisper-cli`, `whisper`, `faster-whisper`,
/// `vosk-transcriber`) and falls back to deterministic offline PCM audio-energy speech
/// segmentation when no ASR model/CLI is available.
pub struct VideoEditorTranscriptService;

impl VideoEditorTranscriptService {
    pub const SAMPLE_RATE: u32 = 16_000;

    /// Checks `PATH` for an installed local transcription CLI.
    pub fn available_cli_engine() -> Option<(TranscriptCliEngine, PathBuf)> {
        let candidates = [
            TranscriptCliEngine::WhisperCli,
            TranscriptCliEngine::Whisper,
            TranscriptCliEngine::FasterWhisper,
            TranscriptCliEngine::VoskTranscriber,
        ];
        let path_var = std::env::var_os("PATH")?;
        for engine in candidates {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(engine.binary_name());
                if candidate.is_file() {
                    return Some((engine, candidate));
                }
            }
        }
        None
    }

    /// Transcribes `media_path` into source-time [`CaptionSegment`]s.
    pub fn transcribe_media(
        media_path: &Path,
        settings: &VideoEditorCaptionSettings,
    ) -> Result<Vec<CaptionSegment>> {
        let wav_temp = tempfile::Builder::new()
            .prefix("snapshotty_transcript_")
            .suffix(".wav")
            .tempfile()
            .context("failed to create temp WAV for transcription")?;
        Self::extract_mono_16k_wav(media_path, wav_temp.path())?;

        if let Some((engine, bin_path)) = Self::available_cli_engine()
            && let Ok(segs) = Self::run_cli_engine(engine, &bin_path, wav_temp.path(), settings)
            && !segs.is_empty()
        {
            return Ok(segs);
        }

        let pcm = Self::read_pcm_s16le_wav(wav_temp.path())?;
        Ok(Self::fallback_energy_segments(&pcm, Self::SAMPLE_RATE))
    }

    /// Offline RMS audio-energy speech-activity detector producing timed [`CaptionSegment`]s.
    pub fn fallback_energy_segments(samples: &[i16], sample_rate: u32) -> Vec<CaptionSegment> {
        let spans = Self::detect_speech_spans_from_pcm(samples, sample_rate);
        spans
            .into_iter()
            .enumerate()
            .map(|(idx, (start, end))| {
                CaptionSegment::new(start, end, format!("Speech segment {}", idx + 1))
            })
            .collect()
    }

    /// Detects active speech/audio intervals `(start_sec, end_sec)` from 16-bit mono PCM.
    pub fn detect_speech_spans_from_pcm(samples: &[i16], sample_rate: u32) -> Vec<(f64, f64)> {
        let sr = sample_rate.max(1) as usize;
        let win_len = (sr / 20).max(1); // 50ms window
        if samples.len() < win_len {
            return Vec::new();
        }

        let rms_values: Vec<f64> = samples
            .chunks(win_len)
            .map(|chunk| {
                let sum_sq: f64 = chunk
                    .iter()
                    .map(|&s| {
                        let v = f64::from(s) / 32768.0;
                        v * v
                    })
                    .sum();
                (sum_sq / (chunk.len() as f64)).sqrt()
            })
            .collect();

        let mut sorted_rms = rms_values.clone();
        sorted_rms.sort_by(|a, b| a.total_cmp(b));
        let noise_floor = sorted_rms[sorted_rms.len() / 5];
        let peak = sorted_rms.last().copied().unwrap_or(0.0);
        if peak < 0.008 {
            return Vec::new();
        }
        let threshold = (noise_floor * 2.5 + 0.012).min(peak * 0.45).max(0.01);
        let win_sec = (win_len as f64) / (sr as f64);

        let mut raw_spans: Vec<(f64, f64)> = Vec::new();
        let mut active_start: Option<f64> = None;
        for (i, &rms) in rms_values.iter().enumerate() {
            let t = (i as f64) * win_sec;
            if rms >= threshold {
                if active_start.is_none() {
                    active_start = Some(t);
                }
            } else if let Some(s) = active_start.take() {
                raw_spans.push((s, t));
            }
        }
        if let Some(s) = active_start {
            raw_spans.push((s, (samples.len() as f64) / (sr as f64)));
        }

        // Merge short intra-sentence pauses (< 0.35s) and drop clicks/blips (< 0.15s)
        let mut merged: Vec<(f64, f64)> = Vec::new();
        for (s, e) in raw_spans {
            if let Some(last) = merged.last_mut()
                && s - last.1 <= 0.35
            {
                last.1 = e;
            } else {
                merged.push((s, e));
            }
        }

        let mut bounded = Vec::new();
        for (mut s, e) in merged {
            if e - s < 0.15 {
                continue;
            }
            while e - s > 6.0 {
                bounded.push((s, s + 6.0));
                s += 6.0;
            }
            if e - s >= 0.15 {
                bounded.push((s, e));
            }
        }
        bounded
    }

    fn extract_mono_16k_wav(input_media: &Path, out_wav: &Path) -> Result<()> {
        let ffmpeg = if Path::new("/usr/bin/ffmpeg").is_file() {
            "/usr/bin/ffmpeg"
        } else {
            "ffmpeg"
        };
        let output = Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(input_media)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le"])
            .arg(out_wav)
            .output()
            .context("failed to execute ffmpeg for transcript audio extraction")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("media has no decodable audio track: {}", stderr.trim());
        }
        Ok(())
    }

    fn read_pcm_s16le_wav(wav_path: &Path) -> Result<Vec<i16>> {
        let bytes = std::fs::read(wav_path)?;
        if bytes.len() < 44 {
            return Ok(Vec::new());
        }
        // Scan RIFF chunks to find `data`
        let mut pos = 12usize;
        while pos + 8 <= bytes.len() {
            let tag = &bytes[pos..pos + 4];
            let chunk_len = u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]) as usize;
            let data_start = pos + 8;
            if tag == b"data" {
                let end = (data_start + chunk_len).min(bytes.len());
                let pcm_bytes = &bytes[data_start..end];
                return Ok(pcm_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes)
                    .collect());
            }
            pos = data_start.saturating_add(chunk_len + (chunk_len % 2));
        }
        Ok(Vec::new())
    }

    fn run_cli_engine(
        engine: TranscriptCliEngine,
        bin_path: &Path,
        wav_path: &Path,
        settings: &VideoEditorCaptionSettings,
    ) -> Result<Vec<CaptionSegment>> {
        let out_dir = tempfile::tempdir()?;
        let srt_out = out_dir.path().join("out.srt");
        let status = match engine {
            TranscriptCliEngine::VoskTranscriber => {
                let mut cmd = Command::new(bin_path);
                cmd.arg("-i")
                    .arg(wav_path)
                    .arg("-t")
                    .arg("srt")
                    .arg("-o")
                    .arg(&srt_out);
                if let Some(lang) = &settings.language
                    && !lang.is_empty()
                {
                    cmd.arg("-l").arg(lang);
                }
                cmd.output()?
            }
            TranscriptCliEngine::WhisperCli => {
                let prefix = out_dir.path().join("out");
                let mut cmd = Command::new(bin_path);
                cmd.arg("-f")
                    .arg(wav_path)
                    .arg("-osrt")
                    .arg("-of")
                    .arg(&prefix);
                if let Some(lang) = &settings.language
                    && !lang.is_empty()
                {
                    cmd.arg("-l").arg(lang);
                }
                cmd.output()?
            }
            TranscriptCliEngine::Whisper | TranscriptCliEngine::FasterWhisper => {
                let mut cmd = Command::new(bin_path);
                cmd.arg(wav_path)
                    .arg("--output_format")
                    .arg("srt")
                    .arg("--output_dir")
                    .arg(out_dir.path());
                if let Some(lang) = &settings.language
                    && !lang.is_empty()
                {
                    cmd.arg("--language").arg(lang);
                }
                cmd.output()?
            }
        };

        if !status.status.success() {
            anyhow::bail!("CLI transcriber exited with non-zero status");
        }

        // Locate any generated .srt file inside `out_dir`
        for entry in std::fs::read_dir(out_dir.path())? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("srt") {
                let content = std::fs::read_to_string(&p)?;
                let parsed = SubtitleWriter::parse_srt_segments(&content);
                if !parsed.is_empty() {
                    return Ok(parsed);
                }
            }
        }
        anyhow::bail!("no SRT cues produced by CLI engine")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CaptionCacheKey {
    text: String,
    video_w: u32,
    video_h: u32,
    size_milli: u32,
    bold: bool,
    color_rgba: (u8, u8, u8, u8),
    bg_opacity_milli: u32,
    max_chars: usize,
    max_lines: usize,
}

/// Pango/Cairo renderer for `42 chars x 2 lines` captions, supporting rounded pill backgrounds
/// (`background_opacity >= 0.20`) and crisp stroked text outlines (`background_opacity < 0.20`).
#[derive(Debug, Default)]
pub struct CaptionRenderer {
    cache: HashMap<CaptionCacheKey, RgbaImage>,
}

impl CaptionRenderer {
    pub const REFERENCE_HEIGHT: f64 = 1080.0;
    pub const MAX_WIDTH_FRACTION: f64 = 0.92;

    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    /// Renders a caption box bitmap sized proportionally to `video_size` (`42 chars x 2 lines`).
    pub fn render_caption_box(
        &mut self,
        text: &str,
        settings: &VideoEditorCaptionSettings,
        video_size: Size,
    ) -> Result<Option<RgbaImage>> {
        let trimmed = text.trim();
        if trimmed.is_empty() || video_size.width <= 2.0 || video_size.height <= 2.0 {
            return Ok(None);
        }

        let lines = CaptionLineBreaker::constrained_lines(
            trimmed,
            settings.max_chars_per_line,
            settings.max_lines,
        );
        if lines.is_empty() {
            return Ok(None);
        }

        let key = CaptionCacheKey {
            text: lines.join("\n"),
            video_w: video_size.width.round() as u32,
            video_h: video_size.height.round() as u32,
            size_milli: (settings.text_size_fraction * 1000.0).round() as u32,
            bold: settings.bold,
            color_rgba: settings.text_color.to_u8(),
            bg_opacity_milli: (settings.background_opacity.clamp(0.0, 1.0) * 1000.0).round() as u32,
            max_chars: settings.max_chars_per_line,
            max_lines: settings.max_lines,
        };
        if let Some(cached) = self.cache.get(&key) {
            return Ok(Some(cached.clone()));
        }

        let joined = lines.join("\n");
        let mut font_px = (settings.text_size_fraction * video_size.height).max(8.0);
        let pad_x = |f: f64| f * 0.55;
        let pad_y = |f: f64| f * 0.30;
        let max_text_w =
            (video_size.width * Self::MAX_WIDTH_FRACTION - 2.0 * pad_x(font_px)).max(16.0);

        // Measure with Pango on a 1x1 probe surface first
        let probe = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1)
            .map_err(|e| anyhow::anyhow!("caption probe surface failed: {e}"))?;
        let probe_cr = cairo::Context::new(&probe)
            .map_err(|e| anyhow::anyhow!("caption probe context failed: {e}"))?;
        let probe_layout = pangocairo::functions::create_layout(&probe_cr);
        Self::configure_pango_layout(&probe_layout, &joined, font_px, settings.bold);
        let (mut text_w, mut text_h) = probe_layout.pixel_size();

        if f64::from(text_w) > max_text_w && text_w > 0 {
            font_px = (font_px * max_text_w / f64::from(text_w)).max(6.0);
            Self::configure_pango_layout(&probe_layout, &joined, font_px, settings.bold);
            (text_w, text_h) = probe_layout.pixel_size();
        }

        let px = pad_x(font_px);
        let py = pad_y(font_px);
        let box_w = (f64::from(text_w) + 2.0 * px).ceil().max(4.0) as i32;
        let box_h = (f64::from(text_h) + 2.0 * py).ceil().max(4.0) as i32;

        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, box_w, box_h)
            .map_err(|e| anyhow::anyhow!("caption surface failed: {e}"))?;
        {
            let cr = cairo::Context::new(&surf)
                .map_err(|e| anyhow::anyhow!("caption context failed: {e}"))?;
            let box_rect = Rect::new(0.0, 0.0, f64::from(box_w), f64::from(box_h));

            let bg_alpha = settings.background_opacity.clamp(0.0, 1.0);
            if bg_alpha > 0.001 && !settings.uses_text_outline() {
                let radius = (font_px * 0.35).min(box_rect.height * 0.5);
                cairo_rounded_rect_path(&cr, box_rect, radius);
                cr.set_source_rgba(0.0, 0.0, 0.0, bg_alpha);
                cr.fill()?;
            } else if bg_alpha > 0.001 {
                // Subtle pill tint if 0 < bg_opacity < 0.20 alongside outline
                let radius = (font_px * 0.35).min(box_rect.height * 0.5);
                cairo_rounded_rect_path(&cr, box_rect, radius);
                cr.set_source_rgba(0.0, 0.0, 0.0, bg_alpha);
                cr.fill()?;
            }

            let layout = pangocairo::functions::create_layout(&cr);
            Self::configure_pango_layout(&layout, &joined, font_px, settings.bold);
            let (lw, lh) = layout.pixel_size();
            let tx = (f64::from(box_w) - f64::from(lw)) * 0.5;
            let ty = (f64::from(box_h) - f64::from(lh)) * 0.5;

            if settings.uses_text_outline() {
                cr.save()?;
                cr.move_to(tx, ty);
                pangocairo::functions::layout_path(&cr, &layout);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.92);
                cr.set_line_width((font_px * 0.16).max(2.2));
                cr.set_line_join(cairo::LineJoin::Round);
                cr.set_line_cap(cairo::LineCap::Round);
                cr.stroke()?;
                cr.restore()?;
            }

            let tc = settings.text_color;
            cr.save()?;
            cr.set_source_rgba(tc.r, tc.g, tc.b, tc.a);
            cr.move_to(tx, ty);
            pangocairo::functions::show_layout(&cr, &layout);
            cr.restore()?;
        }

        let rendered = cairo_surface_to_rgba(&mut surf)?;
        if self.cache.len() >= 64 {
            self.cache.clear();
        }
        self.cache.insert(key, rendered.clone());
        Ok(Some(rendered))
    }

    pub fn box_frame_in_video(
        caption_box_size: Size,
        video_rect: Rect,
        settings: &VideoEditorCaptionSettings,
    ) -> Rect {
        let margin_px = settings.margin.clamp(0.0, 0.45) * video_rect.height;
        let y = match settings.position {
            CaptionPosition::Top => video_rect.min_y() + margin_px,
            CaptionPosition::Bottom => video_rect.max_y() - margin_px - caption_box_size.height,
        };
        let x = video_rect.center().x - caption_box_size.width * 0.5;
        Rect::new(x, y, caption_box_size.width, caption_box_size.height)
    }

    pub fn draw_caption_onto_cairo(
        &mut self,
        cr: &cairo::Context,
        text: &str,
        settings: &VideoEditorCaptionSettings,
        video_rect: Rect,
    ) -> Result<()> {
        let Some(box_rgba) = self.render_caption_box(text, settings, video_rect.size())? else {
            return Ok(());
        };
        let frame = Self::box_frame_in_video(
            Size::new(f64::from(box_rgba.width()), f64::from(box_rgba.height())),
            video_rect,
            settings,
        );
        let surf = rgba_to_cairo_surface(&box_rgba)?;
        cr.save()?;
        cr.set_source_surface(&surf, frame.x.round(), frame.y.round())?;
        cr.paint()?;
        cr.restore()?;
        Ok(())
    }

    fn configure_pango_layout(layout: &pango::Layout, text: &str, font_px: f64, bold: bool) {
        let family = if bold { "Sans Bold" } else { "Sans" };
        let mut desc = pango::FontDescription::from_string(family);
        desc.set_absolute_size(font_px * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_alignment(pango::Alignment::Center);
        layout.set_text(text);
    }
}

/// Formats and writes `.srt` and `.vtt` subtitle files mapped onto the output timeline.
pub struct SubtitleWriter;

impl SubtitleWriter {
    pub fn cues_from_source(segments: &[CaptionSegment]) -> Vec<SubtitleCue> {
        segments
            .iter()
            .map(|s| SubtitleCue {
                start: s.start_source,
                end: s.end_source,
                text: s.text.clone(),
            })
            .collect()
    }

    pub fn srt(cues: &[SubtitleCue], max_chars_per_line: usize) -> String {
        let usable = Self::usable(cues);
        if usable.is_empty() {
            return String::new();
        }
        let blocks: Vec<String> = usable
            .into_iter()
            .enumerate()
            .map(|(i, cue)| {
                format!(
                    "{}\n{} --> {}\n{}",
                    i + 1,
                    Self::timestamp(cue.start, ","),
                    Self::timestamp(cue.end, ","),
                    Self::format_text(&cue.text, max_chars_per_line, false)
                )
            })
            .collect();
        format!("{}\n", blocks.join("\n\n"))
    }

    pub fn vtt(cues: &[SubtitleCue], max_chars_per_line: usize) -> String {
        let usable = Self::usable(cues);
        if usable.is_empty() {
            return "WEBVTT\n\n".to_string();
        }
        let blocks: Vec<String> = usable
            .into_iter()
            .map(|cue| {
                format!(
                    "{} --> {}\n{}",
                    Self::timestamp(cue.start, "."),
                    Self::timestamp(cue.end, "."),
                    Self::format_text(&cue.text, max_chars_per_line, true)
                )
            })
            .collect();
        format!("WEBVTT\n\n{}\n", blocks.join("\n\n"))
    }

    pub fn write_srt(cues: &[SubtitleCue], max_chars_per_line: usize, path: &Path) -> Result<()> {
        let mut f = std::fs::File::create(path)?;
        f.write_all(Self::srt(cues, max_chars_per_line).as_bytes())?;
        Ok(())
    }

    pub fn write_vtt(cues: &[SubtitleCue], max_chars_per_line: usize, path: &Path) -> Result<()> {
        let mut f = std::fs::File::create(path)?;
        f.write_all(Self::vtt(cues, max_chars_per_line).as_bytes())?;
        Ok(())
    }

    pub fn timestamp(seconds: f64, ms_separator: &str) -> String {
        let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
        let hours = total_ms / 3_600_000;
        let minutes = (total_ms / 60_000) % 60;
        let secs = (total_ms / 1_000) % 60;
        let millis = total_ms % 1_000;
        format!("{hours:02}:{minutes:02}:{secs:02}{ms_separator}{millis:03}")
    }

    pub fn parse_srt_segments(srt_text: &str) -> Vec<CaptionSegment> {
        let mut out = Vec::new();
        for block in srt_text.replace("\r\n", "\n").split("\n\n") {
            let lines: Vec<&str> = block
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if lines.len() < 2 {
                continue;
            }
            let arrow_idx = lines.iter().position(|l| l.contains("-->"));
            let Some(ts_line_idx) = arrow_idx else {
                continue;
            };
            let parts: Vec<&str> = lines[ts_line_idx].split("-->").collect();
            if parts.len() != 2 {
                continue;
            }
            let (Some(start), Some(end)) = (
                Self::parse_timestamp(parts[0].trim()),
                Self::parse_timestamp(parts[1].trim()),
            ) else {
                continue;
            };
            let text = lines[ts_line_idx + 1..].join(" ");
            if !text.is_empty() && end > start {
                out.push(CaptionSegment::new(start, end, text));
            }
        }
        out
    }

    fn parse_timestamp(raw: &str) -> Option<f64> {
        let normalized = raw.split_whitespace().next()?.replace(',', ".");
        let parts: Vec<&str> = normalized.split(':').collect();
        match parts.len() {
            3 => {
                let h: f64 = parts[0].parse().ok()?;
                let m: f64 = parts[1].parse().ok()?;
                let s: f64 = parts[2].parse().ok()?;
                Some(h * 3600.0 + m * 60.0 + s)
            }
            2 => {
                let m: f64 = parts[0].parse().ok()?;
                let s: f64 = parts[1].parse().ok()?;
                Some(m * 60.0 + s)
            }
            _ => None,
        }
    }

    fn usable(cues: &[SubtitleCue]) -> Vec<SubtitleCue> {
        let mut filtered: Vec<SubtitleCue> = cues
            .iter()
            .filter(|c| !c.text.trim().is_empty() && c.end > c.start)
            .cloned()
            .collect();
        filtered.sort_by(|a, b| a.start.total_cmp(&b.start));
        filtered
    }

    fn format_text(text: &str, max_chars_per_line: usize, escape_vtt: bool) -> String {
        let lines: Vec<String> = text
            .lines()
            .flat_map(|line| CaptionLineBreaker::lines(line, max_chars_per_line))
            .collect();
        let joined = lines.join("\n");
        if escape_vtt {
            joined.replace('&', "&amp;").replace('<', "&lt;")
        } else {
            joined
        }
    }
}

/// Helper pixel accessor used in tests to verify rendered overlay alpha/colors.
pub fn count_non_transparent_pixels(img: &RgbaImage) -> usize {
    img.pixels().filter(|px| px[3] > 0).count()
}

pub fn make_solid_rgba(width: u32, height: u32, color: Color) -> RgbaImage {
    let (r, g, b, a) = color.to_u8();
    RgbaImage::from_pixel(width, height, Rgba([r, g, b, a]))
}
