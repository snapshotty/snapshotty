use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use crate::studio::SpeedSegment;

/// Closed time interval `[start, end]` in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeRange {
    pub start: f64,
    pub end: f64,
}

impl TimeRange {
    pub fn new(start: f64, end: f64) -> Self {
        let s = if start.is_finite() { start } else { 0.0 };
        let e = if end.is_finite() { end.max(s) } else { s };
        Self { start: s, end: e }
    }

    pub fn duration(self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub fn contains(self, time: f64) -> bool {
        time >= self.start && time <= self.end
    }

    pub fn as_inclusive(self) -> RangeInclusive<f64> {
        self.start..=self.end
    }
}

impl From<RangeInclusive<f64>> for TimeRange {
    fn from(range: RangeInclusive<f64>) -> Self {
        Self::new(*range.start(), *range.end())
    }
}

impl From<(f64, f64)> for TimeRange {
    fn from((start, end): (f64, f64)) -> Self {
        Self::new(start, end)
    }
}

/// Which media asset backs a [`TimelineClip`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "path", rename_all = "camelCase")]
pub enum ClipSource {
    /// The primary recording being edited.
    #[default]
    Primary,
    /// An external video file inserted or appended onto the timeline.
    File(PathBuf),
}

impl ClipSource {
    pub fn is_primary(&self) -> bool {
        matches!(self, Self::Primary)
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Primary => None,
            Self::File(path) => Some(path.as_path()),
        }
    }
}

/// One segment of the timeline: a non-destructive active window (`source_start..source_end`)
/// inside a fixed structural timeline slot (`slot_start..slot_end`) of a backing asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineClip {
    pub id: Uuid,
    pub source: ClipSource,
    /// Full duration of the backing asset — upper bound for non-destructive re-extension.
    pub source_duration: f64,
    /// Active in-point within the backing asset.
    pub source_start: f64,
    /// Active out-point within the backing asset.
    pub source_end: f64,
    /// Fixed start of this clip's structural slot within the backing asset.
    pub slot_start: f64,
    /// Fixed end of this clip's structural slot within the backing asset.
    pub slot_end: f64,
}

impl TimelineClip {
    /// Shortest duration a clip or split half may have, in seconds.
    pub const MIN_DURATION: f64 = 0.1;

    pub fn new(
        source: ClipSource,
        source_duration: f64,
        source_start: f64,
        source_end: Option<f64>,
        slot_start: Option<f64>,
        slot_end: Option<f64>,
    ) -> Self {
        Self::with_id(
            Uuid::new_v4(),
            source,
            source_duration,
            source_start,
            source_end,
            slot_start,
            slot_end,
        )
    }

    pub fn with_id(
        id: Uuid,
        source: ClipSource,
        source_duration: f64,
        source_start: f64,
        source_end: Option<f64>,
        slot_start: Option<f64>,
        slot_end: Option<f64>,
    ) -> Self {
        let safe_source_duration = if source_duration.is_finite() {
            source_duration.max(0.0)
        } else {
            0.0
        };
        let requested_slot_start = slot_start.unwrap_or(source_start);
        let requested_slot_end = slot_end.or(source_end).unwrap_or(safe_source_duration);

        let mut normalized_slot_start = requested_slot_start.clamp(0.0, safe_source_duration);
        let mut normalized_slot_end =
            requested_slot_end.clamp(normalized_slot_start, safe_source_duration);

        if normalized_slot_end - normalized_slot_start < Self::MIN_DURATION {
            if normalized_slot_start + Self::MIN_DURATION <= safe_source_duration {
                normalized_slot_end = normalized_slot_start + Self::MIN_DURATION;
            } else {
                normalized_slot_end = safe_source_duration;
                normalized_slot_start = (normalized_slot_end - Self::MIN_DURATION).max(0.0);
            }
        }

        let start = source_start.clamp(normalized_slot_start, normalized_slot_end);
        let end = source_end
            .unwrap_or(normalized_slot_end)
            .clamp(start, normalized_slot_end);

        let (resolved_start, resolved_end) = if end - start < Self::MIN_DURATION {
            if start + Self::MIN_DURATION <= normalized_slot_end {
                (start, start + Self::MIN_DURATION)
            } else {
                let fallback_start =
                    (normalized_slot_end - Self::MIN_DURATION).max(normalized_slot_start);
                (fallback_start, normalized_slot_end)
            }
        } else {
            (start, end)
        };

        Self {
            id,
            source,
            source_duration: safe_source_duration,
            source_start: resolved_start,
            source_end: resolved_end,
            slot_start: normalized_slot_start,
            slot_end: normalized_slot_end,
        }
    }

    pub fn primary(source_duration: f64) -> Self {
        Self::new(ClipSource::Primary, source_duration, 0.0, None, None, None)
    }

    pub fn from_file(path: PathBuf, source_duration: f64) -> Self {
        Self::new(
            ClipSource::File(path),
            source_duration,
            0.0,
            None,
            None,
            None,
        )
    }

    /// Active playable duration (`source_end - source_start`).
    pub fn duration(&self) -> f64 {
        (self.source_end - self.source_start).max(0.0)
    }

    /// Fixed structural slot duration (`slot_end - slot_start`).
    pub fn slot_duration(&self) -> f64 {
        (self.slot_end - self.slot_start).max(0.0)
    }

    /// Inactive leading trim inside this clip's structural slot.
    pub fn leading_trim(&self) -> f64 {
        (self.source_start - self.slot_start).max(0.0)
    }

    /// Inactive trailing trim inside this clip's structural slot.
    pub fn trailing_trim(&self) -> f64 {
        (self.slot_end - self.source_end).max(0.0)
    }

    pub fn is_primary(&self) -> bool {
        self.source.is_primary()
    }

    pub fn path(&self) -> Option<&Path> {
        self.source.path()
    }

    pub fn source_range(&self) -> TimeRange {
        TimeRange::new(self.source_start, self.source_end)
    }

    pub fn slot_range(&self) -> TimeRange {
        TimeRange::new(self.slot_start, self.slot_end)
    }

    pub fn contains_source_time(&self, source_time: f64) -> bool {
        source_time >= self.source_start && source_time < self.source_end
    }

    /// Non-destructively adjusts `source_start` and/or `source_end` within `[slot_start, slot_end]`.
    pub fn trimmed(&self, source_start: Option<f64>, source_end: Option<f64>) -> Self {
        let mut new_start = source_start.unwrap_or(self.source_start);
        let mut new_end = source_end.unwrap_or(self.source_end);

        if source_start.is_some() {
            new_start = new_start.clamp(
                self.slot_start,
                (new_end - Self::MIN_DURATION).max(self.slot_start),
            );
        }
        if source_end.is_some() {
            new_end = new_end.clamp(
                (new_start + Self::MIN_DURATION).min(self.slot_end),
                self.slot_end,
            );
        }

        Self::with_id(
            self.id,
            self.source.clone(),
            self.source_duration,
            new_start,
            Some(new_end),
            Some(self.slot_start),
            Some(self.slot_end),
        )
    }
}

/// A clip together with the span `[start, end]` it occupies on a sequence axis
/// (either structural or playable).
#[derive(Debug, Clone, PartialEq)]
pub struct TimelinePlacement {
    pub clip: TimelineClip,
    pub index: usize,
    pub start: f64,
    pub end: f64,
    /// Source coordinate at `start`: `clip.slot_start` for structural layouts,
    /// `clip.source_start` for playable layouts.
    pub source_axis_start: f64,
    pub source_axis_end: f64,
}

impl TimelinePlacement {
    pub fn id(&self) -> Uuid {
        self.clip.id
    }

    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }

    pub fn active_start(&self) -> f64 {
        self.start + (self.clip.source_start - self.source_axis_start).clamp(0.0, self.duration())
    }

    pub fn active_end(&self) -> f64 {
        self.start + (self.clip.source_end - self.source_axis_start).clamp(0.0, self.duration())
    }

    pub fn contains(&self, sequence_time: f64) -> bool {
        sequence_time >= self.start && sequence_time < self.end
    }

    pub fn contains_active(&self, sequence_time: f64) -> bool {
        sequence_time >= self.active_start() && sequence_time < self.active_end()
    }

    pub fn source_time_at(&self, sequence_time: f64) -> f64 {
        self.source_axis_start + (sequence_time - self.start).clamp(0.0, self.duration())
    }

    pub fn sequence_time_at_source(&self, source_time: f64) -> f64 {
        self.start + (source_time - self.source_axis_start).clamp(0.0, self.duration())
    }
}

/// Pure layout, time-snapping, and structural->playable range projection math.
pub struct TimelineSequence;

impl TimelineSequence {
    pub const TIMESCALE: f64 = 600.0;

    /// Lays clips out shoulder to shoulder using their fixed structural slots (`Σ slot_duration`).
    /// Trimmed-out edge footage remains visible as inactive portions of each slot.
    pub fn layout(clips: &[TimelineClip]) -> Vec<TimelinePlacement> {
        let mut placements = Vec::with_capacity(clips.len());
        let mut cursor = 0.0;
        for (index, clip) in clips.iter().enumerate() {
            let duration = clip.slot_duration();
            if duration <= 0.0001 {
                continue;
            }
            placements.push(TimelinePlacement {
                clip: clip.clone(),
                index,
                start: cursor,
                end: cursor + duration,
                source_axis_start: clip.slot_start,
                source_axis_end: clip.slot_end,
            });
            cursor += duration;
        }
        placements
    }

    /// Lays clips out shoulder to shoulder using only active in/out ranges (`Σ duration`).
    /// Inactive leading/trailing trim slots are collapsed.
    pub fn playable_layout(clips: &[TimelineClip]) -> Vec<TimelinePlacement> {
        let mut placements = Vec::with_capacity(clips.len());
        let mut cursor = 0.0;
        for (index, clip) in clips.iter().enumerate() {
            let duration = clip.duration();
            if duration <= 0.0001 {
                continue;
            }
            placements.push(TimelinePlacement {
                clip: clip.clone(),
                index,
                start: cursor,
                end: cursor + duration,
                source_axis_start: clip.source_start,
                source_axis_end: clip.source_end,
            });
            cursor += duration;
        }
        placements
    }

    /// Total structural duration (`Σ slot_duration`).
    pub fn duration(clips: &[TimelineClip]) -> f64 {
        clips.iter().map(TimelineClip::slot_duration).sum()
    }

    /// Total compact playable duration (`Σ duration`).
    pub fn playable_duration(clips: &[TimelineClip]) -> f64 {
        clips.iter().map(TimelineClip::duration).sum()
    }

    /// Placement covering `sequence_time`; the last placement answers at the exact end.
    pub fn placement_at(
        sequence_time: f64,
        placements: &[TimelinePlacement],
    ) -> Option<&TimelinePlacement> {
        if let Some(hit) = placements.iter().find(|p| p.contains(sequence_time)) {
            return Some(hit);
        }
        if let Some(last) = placements.last()
            && sequence_time >= last.end - 0.0001
        {
            return Some(last);
        }
        placements.first()
    }

    /// Placement whose active material covers `sequence_time` (`None` over trimmed-out edges).
    pub fn active_placement_at(
        sequence_time: f64,
        placements: &[TimelinePlacement],
    ) -> Option<&TimelinePlacement> {
        placements.iter().find(|p| p.contains_active(sequence_time))
    }

    /// Quantizes `seconds` to the 600-timescale inward so rounding an off-grid trim point
    /// never lands outside active clip material.
    pub fn active_timeline_time(seconds: f64, placements: &[TimelinePlacement]) -> f64 {
        let ticks = seconds * Self::TIMESCALE;
        for candidate in [ticks.round(), ticks.ceil(), ticks.floor()] {
            let quantized = candidate / Self::TIMESCALE;
            if Self::active_placement_at(quantized, placements).is_some() {
                return quantized;
            }
        }
        seconds
    }

    /// Snaps a structural timeline time across inactive trim slots to the nearest active
    /// clip material, then quantizes inward at 600 ticks/s.
    pub fn normalized_timeline_time(time: f64, placements: &[TimelinePlacement]) -> f64 {
        let total = placements.last().map_or(0.0, |p| p.end);
        let clamped = if time.is_finite() {
            time.clamp(0.0, total)
        } else {
            0.0
        };

        if Self::active_placement_at(clamped, placements).is_some() {
            return Self::active_timeline_time(clamped, placements);
        }

        let mut before: Option<f64> = None;
        let mut after: Option<f64> = None;

        for placement in placements {
            let a_start = placement.active_start();
            let a_end = placement.active_end();
            if a_end <= a_start {
                continue;
            }
            if a_end <= clamped {
                let candidate = (a_end - 0.0001).max(a_start);
                before = Some(before.map_or(candidate, |prev| prev.max(candidate)));
            } else if a_start >= clamped {
                after = Some(after.map_or(a_start, |prev| prev.min(a_start)));
            }
        }

        let resolved = match (before, after) {
            (Some(b), Some(a)) => {
                if clamped - b <= a - clamped {
                    b
                } else {
                    a
                }
            }
            (Some(b), None) => b,
            (None, Some(a)) => a,
            (None, None) => clamped,
        };

        Self::active_timeline_time(resolved, placements)
    }

    /// Projects an effect range authored on the structural timeline onto active playable
    /// segments, skipping trimmed-out edge slots and joining by `clip.id`.
    pub fn project(
        timeline_range: impl Into<TimeRange>,
        timeline_placements: &[TimelinePlacement],
        playable_placements: &[TimelinePlacement],
    ) -> Vec<TimeRange> {
        let range = timeline_range.into();
        if range.duration() <= 0.0001 {
            return Vec::new();
        }

        let mut projected = Vec::new();
        for placement in timeline_placements {
            let start = range.start.max(placement.active_start());
            let end = range.end.min(placement.active_end());
            if end - start <= 0.0001 {
                continue;
            }
            let Some(playable) = playable_placements
                .iter()
                .find(|p| p.clip.id == placement.clip.id)
            else {
                continue;
            };

            let src_start = placement.source_time_at(start);
            let src_end = placement.source_time_at(end);
            let play_start = playable.sequence_time_at_source(src_start);
            let play_end = playable.sequence_time_at_source(src_end);
            if play_end - play_start > 0.0001 {
                projected.push(TimeRange::new(play_start, play_end));
            }
        }

        Self::merge_ranges(projected)
    }

    /// Convenience helper projecting `timeline_range` directly from `clips`.
    pub fn project_clips(
        timeline_range: impl Into<TimeRange>,
        clips: &[TimelineClip],
    ) -> Vec<TimeRange> {
        let structural = Self::layout(clips);
        let playable = Self::playable_layout(clips);
        Self::project(timeline_range, &structural, &playable)
    }

    pub fn merge_ranges(mut ranges: Vec<TimeRange>) -> Vec<TimeRange> {
        ranges.retain(|r| r.duration() > 0.0001);
        if ranges.is_empty() {
            return Vec::new();
        }
        ranges.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged = Vec::with_capacity(ranges.len());
        merged.push(ranges[0]);
        for r in ranges.into_iter().skip(1) {
            let last = merged.last_mut().expect("non-empty merged vec");
            if r.start - last.end <= 0.0001 {
                last.end = last.end.max(r.end);
            } else {
                merged.push(r);
            }
        }
        merged
    }
}

/// Result of cutting a structural timeline range out of a clip sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineCutResult {
    pub clips: Vec<TimelineClip>,
    /// Removed spans on the old structural timeline axis, sorted and merged.
    pub removed: Vec<TimeRange>,
}

/// Structural ripple-cut math (`cut_range`) and optional effect-block shifting.
pub struct TimelineCut;

impl TimelineCut {
    /// Cuts `range` from `clips`, rippling later clips left and dropping slivers shorter
    /// than [`TimelineClip::MIN_DURATION`]. Returns `None` if nothing overlaps or if the cut
    /// would leave zero clips.
    pub fn cut(clips: &[TimelineClip], range: impl Into<TimeRange>) -> Option<TimelineCutResult> {
        let range = range.into();
        let placements = TimelineSequence::layout(clips);
        let total = placements.last()?.end;
        let lo = range.start.max(0.0);
        let hi = range.end.min(total);
        if hi - lo <= 0.0001 {
            return None;
        }

        let mut output = Vec::with_capacity(clips.len() + 1);
        let mut removed = Vec::new();

        for (index, clip) in clips.iter().enumerate() {
            let maybe_placement = placements.iter().find(|p| p.index == index);
            let Some(placement) = maybe_placement else {
                output.push(clip.clone());
                continue;
            };
            if placement.end <= lo || placement.start >= hi {
                output.push(clip.clone());
                continue;
            }

            removed.push(TimeRange::new(
                lo.max(placement.start),
                hi.min(placement.end),
            ));

            let mut pieces: Vec<(TimeRange, TimeRange)> = Vec::new();
            if lo > placement.start {
                pieces.push((
                    TimeRange::new(clip.slot_start, placement.source_time_at(lo)),
                    TimeRange::new(placement.start, lo),
                ));
            }
            if hi < placement.end {
                pieces.push((
                    TimeRange::new(placement.source_time_at(hi), clip.slot_end),
                    TimeRange::new(hi, placement.end),
                ));
            }

            let mut kept_original_id = false;
            for (slot, span) in pieces {
                let active_start = clip.source_start.max(slot.start);
                let active_end = clip.source_end.min(slot.end);
                if slot.duration() < TimelineClip::MIN_DURATION
                    || active_end - active_start < TimelineClip::MIN_DURATION
                {
                    removed.push(span);
                    continue;
                }
                let piece_id = if kept_original_id {
                    Uuid::new_v4()
                } else {
                    clip.id
                };
                kept_original_id = true;
                output.push(TimelineClip::with_id(
                    piece_id,
                    clip.source.clone(),
                    clip.source_duration,
                    active_start,
                    Some(active_end),
                    Some(slot.start),
                    Some(slot.end),
                ));
            }
        }

        if output.is_empty() {
            return None;
        }

        let merged_removed = TimelineSequence::merge_ranges(removed);
        if merged_removed.is_empty() {
            return None;
        }

        Some(TimelineCutResult {
            clips: output,
            removed: merged_removed,
        })
    }

    pub fn shifted_time(time: f64, removed: &[TimeRange]) -> f64 {
        let mut shift = 0.0;
        for span in removed {
            if span.start < time {
                shift += time.min(span.end) - span.start;
            }
        }
        (time - shift).max(0.0)
    }

    pub fn shifted_range(
        start: f64,
        end: f64,
        removed: &[TimeRange],
        min_duration: f64,
    ) -> Option<TimeRange> {
        let new_start = Self::shifted_time(start, removed);
        let new_end = Self::shifted_time(end, removed);
        if new_end - new_start >= min_duration - 0.0001 {
            Some(TimeRange::new(new_start, new_end))
        } else {
            None
        }
    }
}

/// One constant-rate span on the compact playable sequence.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SequenceSpan {
    pub seq_start: f64,
    pub seq_duration: f64,
    pub rate: f64,
}

impl SequenceSpan {
    pub fn seq_end(self) -> f64 {
        self.seq_start + self.seq_duration
    }

    pub fn scaled_duration(self) -> f64 {
        self.seq_duration / self.rate
    }
}

/// Converts between compact playable sequence time and speed-scaled output time.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineSequenceMap {
    /// Contiguous, sorted spans tiling `[0, sequence_duration]`.
    pub spans: Vec<SequenceSpan>,
    pub sequence_duration: f64,
    pub output_duration: f64,
}

impl TimelineSequenceMap {
    pub fn new(clips: &[TimelineClip], speed_segments: &[SpeedSegment]) -> Self {
        Self::from_placements(
            &TimelineSequence::layout(clips),
            &TimelineSequence::playable_layout(clips),
            TimelineSequence::playable_duration(clips),
            speed_segments,
        )
    }

    pub fn from_placements(
        timeline_placements: &[TimelinePlacement],
        playable_placements: &[TimelinePlacement],
        sequence_duration: f64,
        speed_segments: &[SpeedSegment],
    ) -> Self {
        let seq_dur = sequence_duration.max(0.0);
        if seq_dur <= 0.0001 {
            return Self {
                spans: Vec::new(),
                sequence_duration: 0.0,
                output_duration: 0.0,
            };
        }

        let mut rated: Vec<(TimeRange, f64)> = Vec::new();
        for seg in speed_segments {
            if !seg.is_enabled || (seg.rate - 1.0).abs() <= 1e-9 {
                continue;
            }
            let rate = SpeedSegment::clamp_rate(seg.rate);
            let pieces = TimelineSequence::project(
                TimeRange::new(seg.start_time, seg.end_time()),
                timeline_placements,
                playable_placements,
            );
            for piece in pieces {
                rated.push((piece, rate));
            }
        }
        rated.sort_by(|a, b| a.0.start.total_cmp(&b.0.start));

        let mut spans = Vec::new();
        let mut cursor = 0.0_f64;
        for (piece, rate) in rated {
            let start = cursor.max(piece.start);
            let end = seq_dur.min(piece.end);
            if end - start <= 0.0001 {
                continue;
            }
            if start - cursor > 0.0001 {
                spans.push(SequenceSpan {
                    seq_start: cursor,
                    seq_duration: start - cursor,
                    rate: 1.0,
                });
            }
            spans.push(SequenceSpan {
                seq_start: start,
                seq_duration: end - start,
                rate,
            });
            cursor = end;
        }
        if seq_dur - cursor > 0.0001 {
            spans.push(SequenceSpan {
                seq_start: cursor,
                seq_duration: seq_dur - cursor,
                rate: 1.0,
            });
        }

        let output_duration = spans.iter().map(|s| s.scaled_duration()).sum();
        Self {
            spans,
            sequence_duration: seq_dur,
            output_duration,
        }
    }

    pub fn is_identity(&self) -> bool {
        self.spans.iter().all(|s| (s.rate - 1.0).abs() <= 1e-9)
    }

    /// Converts compact playable sequence seconds -> output seconds.
    pub fn to_output(&self, sequence: f64) -> f64 {
        if sequence <= 0.0 {
            return 0.0;
        }
        let mut acc = 0.0;
        for span in &self.spans {
            if sequence < span.seq_end() {
                return acc + (sequence - span.seq_start).max(0.0) / span.rate;
            }
            acc += span.scaled_duration();
        }
        self.output_duration
    }

    /// Converts output seconds -> compact playable sequence seconds.
    pub fn to_sequence(&self, output: f64) -> f64 {
        if output <= 0.0 || self.spans.is_empty() {
            return 0.0;
        }
        let mut acc = 0.0;
        for span in &self.spans {
            let scaled = span.scaled_duration();
            if output < acc + scaled {
                return span.seq_start + (output - acc) * span.rate;
            }
            acc += scaled;
        }
        self.sequence_duration
    }

    /// Active playback speed rate at compact playable sequence time `t`.
    pub fn rate_at_sequence(&self, t: f64) -> f64 {
        for span in &self.spans {
            if t >= span.seq_start && t < span.seq_end() {
                return span.rate;
            }
        }
        1.0
    }
}

/// UI-only timeline zoom and scroll window state (`1.0..=20.0`, keeping at least 1s visible).
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineViewport {
    pub zoom_level: f64,
    pub scroll_offset: f64,
    pub viewport_width: f64,
    pub duration_seconds: f64,
}

impl Default for TimelineViewport {
    fn default() -> Self {
        Self {
            zoom_level: Self::MIN_ZOOM,
            scroll_offset: 0.0,
            viewport_width: 0.0,
            duration_seconds: 0.0,
        }
    }
}

impl TimelineViewport {
    pub const MIN_ZOOM: f64 = 1.0;
    pub const MAX_ZOOM: f64 = 20.0;
    pub const STEP: f64 = 1.5;
    pub const MIN_VISIBLE_SECONDS: f64 = 1.0;
    pub const SCROLL_ZOOM_SENSITIVITY_PRECISE: f64 = 0.004;
    pub const SCROLL_ZOOM_SENSITIVITY_COARSE: f64 = 0.12;

    pub fn new(viewport_width: f64, duration_seconds: f64) -> Self {
        let mut vp = Self::default();
        vp.set_geometry(viewport_width, duration_seconds);
        vp
    }

    pub fn content_width(&self) -> f64 {
        (self.viewport_width * self.zoom_level).max(0.0)
    }

    pub fn pixels_per_second(&self) -> f64 {
        if self.duration_seconds > 0.0 && self.zoom_level > 0.0 {
            self.content_width() / self.duration_seconds
        } else {
            0.0
        }
    }

    pub fn visible_duration(&self) -> f64 {
        let pps = self.pixels_per_second();
        if pps > 0.0 {
            self.viewport_width / pps
        } else {
            self.duration_seconds
        }
    }

    pub fn effective_max_zoom(&self) -> f64 {
        if self.duration_seconds <= 0.0 || self.viewport_width <= 0.0 {
            return Self::MAX_ZOOM;
        }
        let max_for_min_visible = self.duration_seconds / Self::MIN_VISIBLE_SECONDS;
        if max_for_min_visible < Self::MIN_ZOOM {
            Self::MIN_ZOOM
        } else {
            Self::MAX_ZOOM.min(max_for_min_visible)
        }
    }

    pub fn is_fit(&self) -> bool {
        self.zoom_level <= Self::MIN_ZOOM + 0.001
    }

    pub fn can_zoom_in(&self) -> bool {
        self.zoom_level < self.effective_max_zoom() - 0.001
    }

    pub fn can_zoom_out(&self) -> bool {
        self.zoom_level > Self::MIN_ZOOM + 0.001
    }

    pub fn x_for_time(&self, time: f64) -> f64 {
        if self.duration_seconds <= 0.0 {
            return 0.0;
        }
        let progress = (time / self.duration_seconds).clamp(0.0, 1.0);
        progress * self.content_width()
    }

    pub fn time_for_x(&self, x: f64) -> f64 {
        let cw = self.content_width();
        if cw <= 0.0 {
            return 0.0;
        }
        let progress = (x / cw).clamp(0.0, 1.0);
        progress * self.duration_seconds
    }

    pub fn set_zoom(&mut self, level: f64, anchor_time: f64, anchor_viewport_x: f64) {
        let clamped = level.clamp(Self::MIN_ZOOM, self.effective_max_zoom());
        if (clamped - self.zoom_level).abs() <= 0.001 {
            return;
        }
        let vp_x = anchor_viewport_x.clamp(0.0, self.viewport_width.max(0.0));
        self.zoom_level = clamped;
        self.set_scroll_offset(self.x_for_time(anchor_time) - vp_x);
    }

    pub fn zoom_by(&mut self, factor: f64, anchor_time: f64, anchor_viewport_x: f64) {
        if factor.is_finite() && factor > 0.0 {
            self.set_zoom(self.zoom_level * factor, anchor_time, anchor_viewport_x);
        }
    }

    pub fn zoom_in(&mut self, anchor_time: f64) {
        let vp_x = self.anchor_viewport_x(anchor_time);
        self.zoom_by(Self::STEP, anchor_time, vp_x);
    }

    pub fn zoom_out(&mut self, anchor_time: f64) {
        let vp_x = self.anchor_viewport_x(anchor_time);
        self.zoom_by(1.0 / Self::STEP, anchor_time, vp_x);
    }

    /// Cursor-anchored zoom (e.g. Ctrl/Cmd + scroll wheel over the timeline).
    pub fn zoom_at_cursor(&mut self, factor: f64, cursor_viewport_x: f64) {
        let vp_x = cursor_viewport_x.clamp(0.0, self.viewport_width.max(0.0));
        let anchor_time = self.time_for_x(self.scroll_offset + vp_x);
        self.zoom_by(factor, anchor_time, vp_x);
    }

    pub fn scroll_zoom_factor(delta_y: f64, has_precise_scrolling_deltas: bool) -> Option<f64> {
        if !delta_y.is_finite() || delta_y == 0.0 {
            return None;
        }
        let sensitivity = if has_precise_scrolling_deltas {
            Self::SCROLL_ZOOM_SENSITIVITY_PRECISE
        } else {
            Self::SCROLL_ZOOM_SENSITIVITY_COARSE
        };
        Some((delta_y * sensitivity).exp())
    }

    pub fn pan(&mut self, content_delta_x: f64, content_delta_y: f64) {
        if content_delta_x.is_finite() && content_delta_y.is_finite() {
            self.set_scroll_offset(self.scroll_offset + content_delta_y - content_delta_x);
        }
    }

    pub fn fit(&mut self) {
        self.zoom_level = Self::MIN_ZOOM;
        self.set_scroll_offset(0.0);
    }

    pub fn set_scroll_offset(&mut self, offset: f64) {
        let max_offset = (self.content_width() - self.viewport_width).max(0.0);
        let clamped = offset.clamp(0.0, max_offset);
        if (self.scroll_offset - clamped).abs() > f64::EPSILON {
            self.scroll_offset = clamped;
        }
    }

    pub fn set_geometry(&mut self, viewport_width: f64, duration_seconds: f64) {
        self.viewport_width = viewport_width.max(0.0);
        self.duration_seconds = duration_seconds.max(0.0);
        self.zoom_level = self
            .zoom_level
            .clamp(Self::MIN_ZOOM, self.effective_max_zoom());
        self.set_scroll_offset(self.scroll_offset);
    }

    /// Snapped visible content range `±1` viewport outward to whole viewport widths.
    pub fn render_range(&self) -> RangeInclusive<f64> {
        let width = self.content_width();
        if self.viewport_width <= 0.0 {
            let leading = self.scroll_offset.clamp(0.0, width);
            return leading..=leading;
        }
        let band = self.viewport_width;
        let raw_leading = self.scroll_offset - band;
        let raw_trailing = self.scroll_offset + 2.0 * band;
        let leading = ((raw_leading / band).floor() * band).clamp(0.0, width);
        let trailing = ((raw_trailing / band).ceil() * band).clamp(leading, width);
        leading..=trailing
    }

    pub fn target_scroll_to_keep_visible(&self, content_x: f64, margin: f64) -> Option<f64> {
        let max_offset = (self.content_width() - self.viewport_width).max(0.0);
        if max_offset <= 0.0 {
            return None;
        }
        if content_x < self.scroll_offset + margin {
            return Some((content_x - margin).max(0.0));
        }
        if content_x > self.scroll_offset + self.viewport_width - margin {
            return Some((content_x - self.viewport_width + margin).min(max_offset));
        }
        None
    }

    fn anchor_viewport_x(&self, time: f64) -> f64 {
        (self.x_for_time(time) - self.scroll_offset).clamp(0.0, self.viewport_width.max(0.0))
    }
}
