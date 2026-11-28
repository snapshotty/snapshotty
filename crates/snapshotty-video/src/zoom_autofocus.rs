use std::collections::HashMap;
use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};
use snapshotty_core::{Point, Rect, Size};
use snapshotty_db::{MouseSample, RecordingCoordinateSpace, RecordingMetadata};
use uuid::Uuid;

use crate::timeline::{TimelinePlacement, TimelineSequenceMap};

/// Zoom framing mode on the video timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ZoomType {
    /// Follows recorded cursor path within the segment's range.
    Auto,
    /// User-defined static camera framing.
    #[default]
    Manual,
}

/// Follow-Mouse (Smart Camera) configuration for [`ZoomSegment`]s in [`ZoomType::Auto`] mode.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoFocusSettings {
    #[serde(default)]
    pub is_enabled: bool,
    #[serde(default = "default_zoom_level")]
    pub zoom_level: f64,
    #[serde(default = "default_follow_speed")]
    pub follow_speed: f64,
    #[serde(default = "default_focus_margin")]
    pub focus_margin: f64,
}

fn default_zoom_level() -> f64 {
    AutoFocusSettings::DEFAULT_ZOOM_LEVEL
}

fn default_follow_speed() -> f64 {
    AutoFocusSettings::DEFAULT_FOLLOW_SPEED
}

fn default_focus_margin() -> f64 {
    AutoFocusSettings::DEFAULT_FOCUS_MARGIN
}

impl Default for AutoFocusSettings {
    fn default() -> Self {
        Self {
            is_enabled: false,
            zoom_level: Self::DEFAULT_ZOOM_LEVEL,
            follow_speed: Self::DEFAULT_FOLLOW_SPEED,
            focus_margin: Self::DEFAULT_FOCUS_MARGIN,
        }
    }
}

impl AutoFocusSettings {
    pub const ZOOM_RANGE: RangeInclusive<f64> = 1.0..=4.0;
    pub const FOLLOW_SPEED_RANGE: RangeInclusive<f64> = 0.2..=1.0;
    pub const FOCUS_MARGIN_RANGE: RangeInclusive<f64> = 0.2..=0.9;
    pub const DEFAULT_ZOOM_LEVEL: f64 = 2.0;
    pub const DEFAULT_FOLLOW_SPEED: f64 = 0.55;
    pub const DEFAULT_FOCUS_MARGIN: f64 = 0.45;

    pub fn new(is_enabled: bool, zoom_level: f64, follow_speed: f64, focus_margin: f64) -> Self {
        Self {
            is_enabled,
            zoom_level: Self::clamp_zoom_level(zoom_level),
            follow_speed: Self::clamp_follow_speed(follow_speed),
            focus_margin: Self::clamp_focus_margin(focus_margin),
        }
    }

    pub fn clamp_zoom_level(value: f64) -> f64 {
        value.clamp(*Self::ZOOM_RANGE.start(), *Self::ZOOM_RANGE.end())
    }

    pub fn clamp_follow_speed(value: f64) -> f64 {
        value.clamp(
            *Self::FOLLOW_SPEED_RANGE.start(),
            *Self::FOLLOW_SPEED_RANGE.end(),
        )
    }

    pub fn clamp_focus_margin(value: f64) -> f64 {
        value.clamp(
            *Self::FOCUS_MARGIN_RANGE.start(),
            *Self::FOCUS_MARGIN_RANGE.end(),
        )
    }
}

fn default_zoom_multiplier() -> f64 {
    1.0
}

fn is_unit_multiplier(v: &f64) -> bool {
    (*v - 1.0).abs() <= 0.0001
}

/// Reconstructed or Smart Auto-Zoom camera keyframe sample.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoFocusCameraSample {
    pub time: f64,
    pub center: Point,
    #[serde(
        default = "default_zoom_multiplier",
        skip_serializing_if = "is_unit_multiplier"
    )]
    pub zoom_multiplier: f64,
}

impl AutoFocusCameraSample {
    pub fn new(time: f64, center: Point) -> Self {
        Self {
            time,
            center,
            zoom_multiplier: 1.0,
        }
    }

    pub fn with_multiplier(time: f64, center: Point, zoom_multiplier: f64) -> Self {
        Self {
            time,
            center,
            zoom_multiplier,
        }
    }
}

/// Resolved camera zoom level and normalized top-left center at a single instant.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorCameraState {
    pub zoom_level: f64,
    pub center: Point,
}

impl Default for VideoEditorCameraState {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl VideoEditorCameraState {
    pub const IDENTITY: Self = Self {
        zoom_level: 1.0,
        center: Point { x: 0.5, y: 0.5 },
    };
}

fn default_true() -> bool {
    true
}

/// A zoom effect segment authored on the structural timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZoomSegment {
    pub id: Uuid,
    /// Start position in structural timeline seconds.
    pub start_time: f64,
    /// Duration in seconds (`0.5..=30.0`).
    pub duration: f64,
    /// Target magnification (`1.0..=4.0`).
    pub zoom_level: f64,
    /// Normalized `0..=1` top-left focus center for manual zoom.
    pub zoom_center: Point,
    pub zoom_type: ZoomType,
    #[serde(default)]
    pub auto_focus_settings: AutoFocusSettings,
    #[serde(default = "default_true")]
    pub is_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_keyframes: Option<Vec<AutoFocusCameraSample>>,
}

impl ZoomSegment {
    pub const DEFAULT_DURATION: f64 = 2.0;
    pub const DEFAULT_ZOOM_LEVEL: f64 = 2.0;
    pub const MIN_DURATION: f64 = 0.5;
    pub const MAX_DURATION: f64 = 30.0;
    pub const MIN_ZOOM_LEVEL: f64 = 1.0;
    pub const MAX_ZOOM_LEVEL: f64 = 4.0;

    pub fn new(
        start_time: f64,
        duration: f64,
        zoom_level: f64,
        zoom_center: Point,
        zoom_type: ZoomType,
    ) -> Self {
        let clamped_zoom = zoom_level.clamp(Self::MIN_ZOOM_LEVEL, Self::MAX_ZOOM_LEVEL);
        Self {
            id: Uuid::new_v4(),
            start_time: start_time.max(0.0),
            duration: duration.clamp(Self::MIN_DURATION, Self::MAX_DURATION),
            zoom_level: clamped_zoom,
            zoom_center: zoom_center.clamped_unit(),
            zoom_type,
            auto_focus_settings: AutoFocusSettings::new(
                zoom_type == ZoomType::Auto,
                clamped_zoom,
                AutoFocusSettings::DEFAULT_FOLLOW_SPEED,
                AutoFocusSettings::DEFAULT_FOCUS_MARGIN,
            ),
            is_enabled: true,
            smart_keyframes: None,
        }
    }

    pub fn centered(
        at_time: f64,
        duration: f64,
        zoom_level: f64,
        zoom_center: Point,
        zoom_type: ZoomType,
    ) -> Self {
        let dur = duration.clamp(Self::MIN_DURATION, Self::MAX_DURATION);
        Self::new(
            (at_time - dur * 0.5).max(0.0),
            dur,
            zoom_level,
            zoom_center,
            zoom_type,
        )
    }

    pub fn with_auto_focus(mut self, follow_speed: f64, focus_margin: f64) -> Self {
        self.auto_focus_settings = AutoFocusSettings::new(
            self.zoom_type == ZoomType::Auto,
            self.zoom_level,
            follow_speed,
            focus_margin,
        );
        self
    }

    pub fn end_time(&self) -> f64 {
        self.start_time + self.duration
    }

    pub fn is_auto_mode(&self) -> bool {
        self.zoom_type == ZoomType::Auto
    }

    pub fn is_smart_auto_zoom(&self) -> bool {
        self.zoom_type == ZoomType::Auto
            && self
                .smart_keyframes
                .as_ref()
                .is_some_and(|kf| !kf.is_empty())
    }

    pub fn contains(&self, time: f64) -> bool {
        time >= self.start_time && time < self.end_time()
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start_time < other.end_time() && self.end_time() > other.start_time
    }

    pub fn clamped_to(&self, video_duration: f64) -> Self {
        let mut cloned = self.clone();
        let max_start = (video_duration - Self::MIN_DURATION).max(0.0);
        cloned.start_time = self.start_time.clamp(0.0, max_start);
        cloned.duration = self
            .duration
            .min((video_duration - cloned.start_time).max(Self::MIN_DURATION))
            .clamp(Self::MIN_DURATION, Self::MAX_DURATION);
        cloned
    }
}

/// Output of [`ZoomCalculator::interpolate_zoom`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomInterpolation {
    pub level: f64,
    pub center: Point,
    pub progress: f64,
}

/// Per-frame zoom transition curves, optical zoom interpolation, and top-left camera crop rects.
pub struct ZoomCalculator;

impl ZoomCalculator {
    pub const TRANSITION_DURATION_RANGE: RangeInclusive<f64> = 0.15..=0.75;
    pub const DEFAULT_TRANSITION_DURATION: f64 = 0.40;
    pub const MAX_SEGMENT_EDGE_FRACTION: f64 = 0.45;
    pub const NEUTRAL_CENTER: Point = Point { x: 0.5, y: 0.5 };

    /// Cubic ease-in-out curve on `[0, 1]`.
    pub fn ease_in_out_cubic(t: f64) -> f64 {
        let x = t.clamp(0.0, 1.0);
        if x < 0.5 {
            4.0 * x * x * x
        } else {
            1.0 - (-2.0 * x + 2.0).powi(3) * 0.5
        }
    }

    /// C²-continuous quintic smootherstep on `[0, 1]`.
    pub fn smootherstep(t: f64) -> f64 {
        let x = t.clamp(0.0, 1.0);
        x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
    }

    /// Clamps user-configured transition duration to `0.15..=0.75`.
    pub fn clamp_transition_duration(duration: f64) -> f64 {
        duration.clamp(
            *Self::TRANSITION_DURATION_RANGE.start(),
            *Self::TRANSITION_DURATION_RANGE.end(),
        )
    }

    /// Effective per-edge transition duration (`0.15..=0.75`, capped at 45% of `segment_duration`).
    pub fn transition_duration(requested_duration: f64, segment_duration: f64) -> f64 {
        let clamped = Self::clamp_transition_duration(requested_duration);
        let max_edge = (segment_duration.max(0.0)) * Self::MAX_SEGMENT_EDGE_FRACTION;
        clamped.min(max_edge)
    }

    /// Interpolates zoom optically in reciprocal viewport-span space (`1 / zoom`) so corner
    /// trajectories move in straight screen-space rays without hyperbolic wobble.
    pub fn optical_zoom_level(target_zoom: f64, progress: f64) -> f64 {
        let p = progress.clamp(0.0, 1.0);
        if target_zoom <= 1.0 || p <= 0.0 {
            return 1.0;
        }
        if p >= 1.0 {
            return target_zoom;
        }
        let target_span = 1.0 / target_zoom;
        let current_span = 1.0 + (target_span - 1.0) * p;
        1.0 / current_span.max(0.0001)
    }

    pub fn interpolate_center(start: Point, end: Point, progress: f64) -> Point {
        let t = progress.clamp(0.0, 1.0);
        Point::new(
            start.x + (end.x - start.x) * t,
            start.y + (end.y - start.y) * t,
        )
    }

    /// Computes instantaneous `(level, center, progress)` for `segment` at `current_time`.
    pub fn interpolate_zoom(
        segment: &ZoomSegment,
        current_time: f64,
        transition_duration: f64,
    ) -> ZoomInterpolation {
        if !segment.is_enabled {
            return ZoomInterpolation {
                level: 1.0,
                center: Self::NEUTRAL_CENTER,
                progress: 0.0,
            };
        }

        let time_in_segment = current_time - segment.start_time;
        if time_in_segment < 0.0 || time_in_segment >= segment.duration {
            return ZoomInterpolation {
                level: 1.0,
                center: segment.zoom_center,
                progress: 0.0,
            };
        }

        let edge = Self::transition_duration(transition_duration, segment.duration).max(0.0001);
        let zoom_in_end = edge.min(segment.duration);
        let zoom_out_start = (segment.duration - edge).clamp(zoom_in_end, segment.duration);

        let progress = if time_in_segment < zoom_in_end {
            Self::ease_in_out_cubic(time_in_segment / zoom_in_end)
        } else if time_in_segment > zoom_out_start {
            let out_span = (segment.duration - zoom_out_start).max(0.0001);
            1.0 - Self::ease_in_out_cubic((time_in_segment - zoom_out_start) / out_span)
        } else {
            1.0
        };

        let level = Self::optical_zoom_level(segment.zoom_level, progress);
        ZoomInterpolation {
            level,
            center: segment.zoom_center,
            progress,
        }
    }

    /// Computes the top-left origin crop rectangle inside `frame_size` for `center` (`0..=1`
    /// top-left normalized) and `zoom_level`.
    pub fn crop_rect_for_camera(center: Point, zoom_level: f64, frame_size: Size) -> Rect {
        if zoom_level <= 1.0001 || frame_size.width <= 0.0 || frame_size.height <= 0.0 {
            return Rect::new(
                0.0,
                0.0,
                frame_size.width.max(0.0),
                frame_size.height.max(0.0),
            );
        }

        let crop_w = frame_size.width / zoom_level;
        let crop_h = frame_size.height / zoom_level;
        let max_x = (frame_size.width - crop_w).max(0.0);
        let max_y = (frame_size.height - crop_h).max(0.0);

        let origin_x = (center.x * frame_size.width - crop_w * 0.5).clamp(0.0, max_x);
        let origin_y = (center.y * frame_size.height - crop_h * 0.5).clamp(0.0, max_y);

        Rect::new(origin_x, origin_y, crop_w, crop_h)
    }

    /// Returns the last enabled zoom segment covering `time` (later segments win on overlap).
    pub fn active_segment(time: f64, segments: &[ZoomSegment]) -> Option<&ZoomSegment> {
        segments
            .iter()
            .rev()
            .find(|seg| seg.is_enabled && seg.contains(time))
    }
}

/// Quality metrics produced by [`VideoEditorAutoFocusEngine::evaluate_path_quality`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoFocusAccuracyMetrics {
    pub sample_count: usize,
    pub lock_accuracy: f64,
    pub visibility_rate: f64,
    pub mean_error: f64,
}

#[derive(Debug, Clone, Copy)]
struct CanonicalCursorSample {
    time: f64,
    point: Point,
    is_inside_capture: bool,
}

/// Reconstructs smooth Follow-Mouse camera paths from [`RecordingMetadata`] and remaps them
/// across timeline cuts, reorders, inserted clips, and speed segments.
pub struct VideoEditorAutoFocusEngine;

impl VideoEditorAutoFocusEngine {
    pub const DEFAULT_LOCK_THRESHOLD: f64 = 0.08;

    /// Builds a smooth camera path in recording source time for `segment`.
    ///
    /// Implements adaptive motion dead-zone (`1.0 - 0.45 * motion`), cursor-speed clamp
    /// (`4.0` normalized units/s), exponential smoothing, `60Hz` resampling, and
    /// last-visible-point fallback whenever the cursor leaves the capture bounds.
    pub fn build_path(
        metadata: &RecordingMetadata,
        segment: &ZoomSegment,
    ) -> Vec<AutoFocusCameraSample> {
        if !segment.is_auto_mode() {
            return Vec::new();
        }

        if let Some(keyframes) = &segment.smart_keyframes
            && !keyframes.is_empty()
        {
            return Self::build_smart_spline_path(keyframes, segment.zoom_level);
        }

        let samples = Self::canonical_samples(metadata);
        if samples.len() < 2 {
            return Vec::new();
        }

        let zoom_level = AutoFocusSettings::clamp_zoom_level(segment.zoom_level);
        let follow_speed =
            AutoFocusSettings::clamp_follow_speed(segment.auto_focus_settings.follow_speed);
        let focus_margin =
            AutoFocusSettings::clamp_focus_margin(segment.auto_focus_settings.focus_margin);

        let crop_half_w = 0.5 / zoom_level;
        let crop_half_h = 0.5 / zoom_level;
        let safe_half_w = (crop_half_w * focus_margin).max(0.02);
        let safe_half_h = (crop_half_h * focus_margin).max(0.02);

        let mut last_visible_point = samples
            .iter()
            .find(|s| s.is_inside_capture)
            .map_or(Point::new(0.5, 0.5), |s| s.point.clamped_unit());

        let mut current_center = Self::clamp_center(last_visible_point, crop_half_w, crop_half_h);
        let minimum_delta = 1.0 / f64::from(metadata.samples_per_second.max(1));
        let max_resample_step = 1.0 / 60.0;

        let mut path = Vec::with_capacity(samples.len() * 2);
        path.push(AutoFocusCameraSample::new(samples[0].time, current_center));

        let mut previous_time = samples[0].time;
        let mut previous_cursor_point = if samples[0].is_inside_capture {
            samples[0].point.clamped_unit()
        } else {
            last_visible_point
        };

        for sample in samples.iter().skip(1) {
            let cursor_point = sample.point.clamped_unit();
            if sample.is_inside_capture {
                last_visible_point = cursor_point;
            }

            let cursor_target = if sample.is_inside_capture {
                cursor_point
            } else {
                last_visible_point
            };

            let delta_time = (sample.time - previous_time).max(minimum_delta);
            let filtered_target =
                Self::clamped_cursor_point(previous_cursor_point, cursor_target, delta_time);
            let step_count = (delta_time / max_resample_step).ceil().max(1.0) as usize;
            let motion = Self::motion_intensity(previous_cursor_point, filtered_target, delta_time);

            for step in 1..=step_count {
                let progress = (step as f64) / (step_count as f64);
                let interpolated_cursor =
                    Self::lerp_point(previous_cursor_point, filtered_target, progress);
                let adaptive_safe_half_w = (safe_half_w * (1.0 - 0.45 * motion)).max(0.015);
                let adaptive_safe_half_h = (safe_half_h * (1.0 - 0.45 * motion)).max(0.015);

                let target_center = Self::dead_zone_adjusted_center(
                    current_center,
                    interpolated_cursor,
                    adaptive_safe_half_w,
                    adaptive_safe_half_h,
                    crop_half_w,
                    crop_half_h,
                );

                let alpha =
                    Self::smoothing_alpha(delta_time / (step_count as f64), follow_speed, motion);
                current_center = Point::new(
                    current_center.x + (target_center.x - current_center.x) * alpha,
                    current_center.y + (target_center.y - current_center.y) * alpha,
                );
                current_center = Self::clamp_center(current_center, crop_half_w, crop_half_h);

                path.push(AutoFocusCameraSample::new(
                    previous_time + delta_time * progress,
                    current_center,
                ));
            }

            previous_time = sample.time;
            previous_cursor_point = filtered_target;
        }

        Self::deduplicate(path)
    }

    /// Evaluates cursor lock accuracy, visibility rate, and mean tracking error over `segment`.
    pub fn evaluate_path_quality(
        metadata: &RecordingMetadata,
        segment: &ZoomSegment,
        path: &[AutoFocusCameraSample],
        lock_threshold: f64,
    ) -> AutoFocusAccuracyMetrics {
        let samples: Vec<CanonicalCursorSample> = Self::canonical_samples(metadata)
            .into_iter()
            .filter(|s| s.time >= segment.start_time && s.time <= segment.end_time())
            .collect();

        if samples.is_empty() {
            return AutoFocusAccuracyMetrics {
                sample_count: 0,
                lock_accuracy: 0.0,
                visibility_rate: 0.0,
                mean_error: 0.0,
            };
        }

        let zoom_level = AutoFocusSettings::clamp_zoom_level(segment.zoom_level);
        let crop_half_w = 0.5 / zoom_level;
        let crop_half_h = 0.5 / zoom_level;

        let mut locked = 0usize;
        let mut visible = 0usize;
        let mut total_error = 0.0;

        for sample in &samples {
            let center_pt = if path.is_empty() {
                segment.zoom_center
            } else {
                Self::sample_state(sample.time, path).0
            };
            let dx = sample.point.x - center_pt.x;
            let dy = sample.point.y - center_pt.y;
            let dist = dx.hypot(dy);
            total_error += dist;

            if dist <= lock_threshold {
                locked += 1;
            }
            if dx.abs() <= crop_half_w && dy.abs() <= crop_half_h {
                visible += 1;
            }
        }

        let total = samples.len();
        AutoFocusAccuracyMetrics {
            sample_count: total,
            lock_accuracy: (locked as f64) / (total as f64),
            visibility_rate: (visible as f64) / (total as f64),
            mean_error: total_error / (total as f64),
        }
    }

    pub fn camera_state(
        time: f64,
        segment: &ZoomSegment,
        path: &[AutoFocusCameraSample],
        transition_duration: f64,
    ) -> VideoEditorCameraState {
        let interpolated = ZoomCalculator::interpolate_zoom(segment, time, transition_duration);
        if interpolated.progress <= 0.0001 {
            return VideoEditorCameraState::IDENTITY;
        }

        let (resolved_center, zoom_mult) = if path.is_empty() {
            (segment.zoom_center, 1.0)
        } else {
            Self::sample_state(time, path)
        };

        let target_zoom =
            AutoFocusSettings::clamp_zoom_level(1.0 + (segment.zoom_level - 1.0) * zoom_mult);
        let effective_zoom = ZoomCalculator::optical_zoom_level(target_zoom, interpolated.progress);
        if effective_zoom <= 1.0001 {
            return VideoEditorCameraState::IDENTITY;
        }

        let blended_center = ZoomCalculator::interpolate_center(
            ZoomCalculator::NEUTRAL_CENTER,
            resolved_center,
            interpolated.progress,
        );
        VideoEditorCameraState {
            zoom_level: effective_zoom,
            center: blended_center,
        }
    }

    pub fn resolved_camera_state(
        time: f64,
        segments: &[ZoomSegment],
        auto_focus_paths: &HashMap<Uuid, Vec<AutoFocusCameraSample>>,
        transition_duration: f64,
    ) -> VideoEditorCameraState {
        let Some(active) = ZoomCalculator::active_segment(time, segments) else {
            return VideoEditorCameraState::IDENTITY;
        };

        match active.zoom_type {
            ZoomType::Manual => {
                let interpolated =
                    ZoomCalculator::interpolate_zoom(active, time, transition_duration);
                if interpolated.level <= 1.0001 {
                    return VideoEditorCameraState::IDENTITY;
                }
                let blended_center = ZoomCalculator::interpolate_center(
                    ZoomCalculator::NEUTRAL_CENTER,
                    interpolated.center,
                    interpolated.progress,
                );
                VideoEditorCameraState {
                    zoom_level: interpolated.level,
                    center: blended_center,
                }
            }
            ZoomType::Auto => {
                let path = auto_focus_paths
                    .get(&active.id)
                    .map_or(&[][..], Vec::as_slice);
                Self::camera_state(time, active, path, transition_duration)
            }
        }
    }

    /// Remaps an absolute recording-source camera path onto structural timeline placements
    /// without interpolating across cuts, reordered seams, or inserted external clips.
    pub fn remap_to_timeline(
        source_path: &[AutoFocusCameraSample],
        placements: &[TimelinePlacement],
    ) -> Vec<AutoFocusCameraSample> {
        Self::remap_across_placements(source_path, placements, true)
    }

    /// Remaps an absolute recording-source camera path onto compact playable sequence placements
    /// without interpolating across cuts, reordered seams, or inserted external clips.
    pub fn remap_to_playable_sequence(
        source_path: &[AutoFocusCameraSample],
        playable_placements: &[TimelinePlacement],
    ) -> Vec<AutoFocusCameraSample> {
        Self::remap_across_placements(source_path, playable_placements, false)
    }

    fn remap_across_placements(
        source_path: &[AutoFocusCameraSample],
        placements: &[TimelinePlacement],
        use_active_bounds: bool,
    ) -> Vec<AutoFocusCameraSample> {
        if source_path.is_empty() {
            return Vec::new();
        }

        let seam_eps = 1e-5;
        let mut adjusted: Vec<AutoFocusCameraSample> = Vec::new();
        let fallback = Self::sample_state(0.0, source_path);

        for placement in placements {
            if placement.duration() <= 0.0001 {
                continue;
            }
            if placement.clip.is_primary() {
                let src_start = placement.clip.source_start;
                let src_end = placement.clip.source_end;
                let seq_start = if use_active_bounds {
                    placement.active_start()
                } else {
                    placement.start
                };
                let seq_end = if use_active_bounds {
                    placement.active_end()
                } else {
                    placement.end
                };
                if seq_end - seq_start <= 0.0001 {
                    continue;
                }

                let (start_center, start_mult) = Self::sample_state(src_start, source_path);
                adjusted.push(AutoFocusCameraSample::with_multiplier(
                    seq_start,
                    start_center,
                    start_mult,
                ));

                for sample in source_path {
                    if sample.time > src_start + seam_eps && sample.time < src_end - seam_eps {
                        let mapped_t = placement.sequence_time_at_source(sample.time);
                        if mapped_t > seq_start + seam_eps && mapped_t < seq_end - seam_eps {
                            adjusted.push(AutoFocusCameraSample::with_multiplier(
                                mapped_t,
                                sample.center,
                                sample.zoom_multiplier,
                            ));
                        }
                    }
                }

                // Anchor right before `seq_end` (`seq_end - seam_eps`) so adjacent reordered
                // or split clips step cleanly at `seq_end` instead of blending across cuts.
                let end_anchor_t = (seq_end - seam_eps).max(seq_start);
                if end_anchor_t > seq_start {
                    let (end_center, end_mult) = Self::sample_state(src_end, source_path);
                    adjusted.push(AutoFocusCameraSample::with_multiplier(
                        end_anchor_t,
                        end_center,
                        end_mult,
                    ));
                }
            } else {
                let (hold_center, hold_mult) = adjusted
                    .last()
                    .map_or(fallback, |last| (last.center, last.zoom_multiplier));
                adjusted.push(AutoFocusCameraSample::with_multiplier(
                    placement.start,
                    hold_center,
                    hold_mult,
                ));
                let end_anchor_t = (placement.end - seam_eps).max(placement.start);
                if end_anchor_t > placement.start {
                    adjusted.push(AutoFocusCameraSample::with_multiplier(
                        end_anchor_t,
                        hold_center,
                        hold_mult,
                    ));
                }
            }
        }

        adjusted.sort_by(|a, b| a.time.total_cmp(&b.time));
        Self::deduplicate_with_eps(adjusted, 1e-6)
    }

    /// Remaps a playable-sequence camera path onto speed-scaled output time.
    pub fn scaled_path(
        sequence_path: &[AutoFocusCameraSample],
        map: &TimelineSequenceMap,
    ) -> Vec<AutoFocusCameraSample> {
        if sequence_path.is_empty() {
            return Vec::new();
        }
        let scaled = sequence_path
            .iter()
            .map(|s| {
                AutoFocusCameraSample::with_multiplier(
                    map.to_output(s.time),
                    s.center,
                    s.zoom_multiplier,
                )
            })
            .collect();
        Self::deduplicate_with_eps(scaled, 1e-6)
    }

    /// Upsamples sparse Smart Auto-Zoom keyframes via a 120Hz critically-damped spring rig.
    pub fn build_smart_spline_path(
        keyframes: &[AutoFocusCameraSample],
        zoom_level: f64,
    ) -> Vec<AutoFocusCameraSample> {
        let mut sorted = keyframes.to_vec();
        sorted.sort_by(|a, b| a.time.total_cmp(&b.time));
        let sorted = Self::deduplicate(sorted);
        if sorted.is_empty() {
            return Vec::new();
        }

        let clamped_zoom = AutoFocusSettings::clamp_zoom_level(zoom_level);
        let clamp_sample = |time: f64, center: Point, mult: f64| -> AutoFocusCameraSample {
            let safe_mult = mult.clamp(0.0, 1.5);
            let eff_zoom =
                AutoFocusSettings::clamp_zoom_level(1.0 + (clamped_zoom - 1.0) * safe_mult);
            let half_w = 0.5 / eff_zoom.max(1.0);
            let half_h = 0.5 / eff_zoom.max(1.0);
            AutoFocusCameraSample::with_multiplier(
                time,
                Self::clamp_center(center.clamped_unit(), half_w, half_h),
                safe_mult,
            )
        };

        if sorted.len() == 1 {
            let only = sorted[0];
            return vec![clamp_sample(only.time, only.center, only.zoom_multiplier)];
        }

        let guide_state = |time: f64| -> (f64, f64, f64) {
            if time <= sorted[0].time {
                return (
                    sorted[0].center.x,
                    sorted[0].center.y,
                    sorted[0].zoom_multiplier,
                );
            }
            let last = sorted[sorted.len() - 1];
            if time >= last.time {
                return (last.center.x, last.center.y, last.zoom_multiplier);
            }
            let mut low = 0usize;
            let mut high = sorted.len() - 1;
            while low + 1 < high {
                let mid = (low + high) / 2;
                if sorted[mid].time <= time {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            let a = sorted[low];
            let b = sorted[high];
            let span = (b.time - a.time).max(0.0001);
            let u = ((time - a.time) / span).clamp(0.0, 1.0);
            let e = ZoomCalculator::smootherstep(u);
            (
                a.center.x + (b.center.x - a.center.x) * e,
                a.center.y + (b.center.y - a.center.y) * e,
                a.zoom_multiplier + (b.zoom_multiplier - a.zoom_multiplier) * e,
            )
        };

        let step_critically_damped =
            |value: &mut f64, velocity: &mut f64, target: f64, omega: f64, dt: f64| {
                let decay = (-omega * dt).exp();
                let delta = *value - target;
                let temp = (*velocity + omega * delta) * dt;
                *value = target + (delta + temp) * decay;
                *velocity = (*velocity - omega * temp) * decay;
            };

        let start_time = sorted[0].time;
        let end_time = sorted[sorted.len() - 1].time;
        let total_duration = (end_time - start_time).max(0.0001);
        let dt = 1.0 / 120.0;
        let total_steps = (total_duration / dt).ceil().max(1.0) as usize;
        let look_ahead = 0.11;
        let pos_omega = 9.2;
        let zoom_omega = 7.8;

        let mut x = sorted[0].center.x;
        let mut y = sorted[0].center.y;
        let mut mult = sorted[0].zoom_multiplier;
        let mut vx = 0.0;
        let mut vy = 0.0;
        let mut v_mult = 0.0;

        let mut result = Vec::with_capacity(total_steps + 2);
        result.push(clamp_sample(start_time, Point::new(x, y), mult));

        for step in 1..=total_steps {
            let t = (start_time + (step as f64) * dt).min(end_time);
            let prev_t = start_time + ((step - 1) as f64) * dt;
            let step_dt = (t - prev_t).max(0.0001);
            let (tx, ty, tm) = guide_state((t + look_ahead).min(end_time));

            step_critically_damped(&mut x, &mut vx, tx, pos_omega, step_dt);
            step_critically_damped(&mut y, &mut vy, ty, pos_omega, step_dt);
            step_critically_damped(&mut mult, &mut v_mult, tm, zoom_omega, step_dt);

            result.push(clamp_sample(t, Point::new(x, y), mult));
        }

        Self::deduplicate(result)
    }

    pub fn sample_state(time: f64, path: &[AutoFocusCameraSample]) -> (Point, f64) {
        let Some(first) = path.first() else {
            return (Point::new(0.5, 0.5), 1.0);
        };
        let Some(last) = path.last() else {
            return (first.center, first.zoom_multiplier);
        };
        if time <= first.time {
            return (first.center, first.zoom_multiplier);
        }
        if time >= last.time {
            return (last.center, last.zoom_multiplier);
        }

        let mut low = 0usize;
        let mut high = path.len() - 1;
        while low + 1 < high {
            let mid = (low + high) / 2;
            if path[mid].time <= time {
                low = mid;
            } else {
                high = mid;
            }
        }

        let prev = path[low];
        let next = path[high];
        let span = next.time - prev.time;
        // Step discontinuity across clip seams (anchored `1e-5` apart): avoid blending unrelated clips!
        if span <= 2e-5 {
            return if time < next.time {
                (prev.center, prev.zoom_multiplier)
            } else {
                (next.center, next.zoom_multiplier)
            };
        }

        let progress = ((time - prev.time) / span).clamp(0.0, 1.0);
        (
            Self::lerp_point(prev.center, next.center, progress),
            prev.zoom_multiplier + (next.zoom_multiplier - prev.zoom_multiplier) * progress,
        )
    }

    fn smoothing_alpha(delta_time: f64, follow_speed: f64, motion_intensity: f64) -> f64 {
        let response_rate = 2.0 + follow_speed * 10.0 + motion_intensity * 6.0;
        (1.0 - (-response_rate * delta_time).exp()).clamp(0.0, 1.0)
    }

    fn dead_zone_adjusted_center(
        current_center: Point,
        cursor_point: Point,
        safe_half_w: f64,
        safe_half_h: f64,
        crop_half_w: f64,
        crop_half_h: f64,
    ) -> Point {
        let mut target = current_center;
        if cursor_point.x < current_center.x - safe_half_w {
            target.x = cursor_point.x + safe_half_w;
        } else if cursor_point.x > current_center.x + safe_half_w {
            target.x = cursor_point.x - safe_half_w;
        }

        if cursor_point.y < current_center.y - safe_half_h {
            target.y = cursor_point.y + safe_half_h;
        } else if cursor_point.y > current_center.y + safe_half_h {
            target.y = cursor_point.y - safe_half_h;
        }

        Self::clamp_center(target, crop_half_w, crop_half_h)
    }

    fn clamp_center(center: Point, crop_half_w: f64, crop_half_h: f64) -> Point {
        let max_x = (1.0 - crop_half_w).max(crop_half_w);
        let max_y = (1.0 - crop_half_h).max(crop_half_h);
        Point::new(
            center.x.clamp(crop_half_w, max_x),
            center.y.clamp(crop_half_h, max_y),
        )
    }

    fn clamped_cursor_point(previous: Point, current: Point, delta_time: f64) -> Point {
        let max_speed = 4.0;
        let min_delta = delta_time.max(0.0001);
        let max_distance = max_speed * min_delta;
        let distance = previous.distance_to(current);
        if distance <= max_distance || distance <= 0.0001 {
            return current.clamped_unit();
        }
        let progress = (max_distance / distance).clamp(0.0, 1.0);
        Self::lerp_point(previous, current, progress).clamped_unit()
    }

    fn motion_intensity(previous: Point, current: Point, delta_time: f64) -> f64 {
        let speed = previous.distance_to(current) / delta_time.max(0.0001);
        (speed / 1.2).clamp(0.0, 1.0)
    }

    fn lerp_point(a: Point, b: Point, t: f64) -> Point {
        Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
    }

    fn canonical_samples(metadata: &RecordingMetadata) -> Vec<CanonicalCursorSample> {
        let mut sorted = metadata.mouse_samples.clone();
        sorted.sort_by(|a, b| a.time.total_cmp(&b.time));
        let mut canonical: Vec<CanonicalCursorSample> = Vec::with_capacity(sorted.len());
        for sample in sorted {
            let point = Self::canonical_point(&sample, metadata.coordinate_space).clamped_unit();
            let entry = CanonicalCursorSample {
                time: sample.time,
                point,
                is_inside_capture: sample.is_inside_capture,
            };
            if let Some(last) = canonical.last_mut()
                && (last.time - entry.time).abs() < 0.0001
            {
                *last = entry;
            } else {
                canonical.push(entry);
            }
        }
        canonical
    }

    fn canonical_point(sample: &MouseSample, space: RecordingCoordinateSpace) -> Point {
        match space {
            RecordingCoordinateSpace::TopLeftNormalized => sample.normalized_point(),
            RecordingCoordinateSpace::BottomLeftNormalized => {
                Point::new(sample.normalized_x, 1.0 - sample.normalized_y)
            }
        }
    }

    fn deduplicate(path: Vec<AutoFocusCameraSample>) -> Vec<AutoFocusCameraSample> {
        Self::deduplicate_with_eps(path, 0.0001)
    }

    fn deduplicate_with_eps(
        path: Vec<AutoFocusCameraSample>,
        eps: f64,
    ) -> Vec<AutoFocusCameraSample> {
        let mut out: Vec<AutoFocusCameraSample> = Vec::with_capacity(path.len());
        for sample in path {
            if let Some(last) = out.last_mut()
                && (last.time - sample.time).abs() < eps
            {
                *last = sample;
            } else {
                out.push(sample);
            }
        }
        out
    }
}
