use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use image::{DynamicImage, RgbaImage};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use snapshotty_annotate::background::discover_bundled_wallpapers;
use snapshotty_annotate::{
    AspectRatioOption, BackgroundStyle, BlurredBackgroundEffect, GradientPreset, ImageAlignment,
};
use snapshotty_config::CustomOcrModel;
use snapshotty_core::{Color, Point, Rect, Size};
use snapshotty_db::{MouseSample, RecordedClick, RecordedClickPhase, RecordingMetadata};
use snapshotty_media::{
    OcrContentType, OcrProviderConfig, OcrService, OcrTextBlock, TranslationEngineResolver,
    TranslationEngineSelection,
};
use snapshotty_video::{
    AudioMode, CameraHiddenRange, CameraShape, CaptionPosition, CaptionSegment, ClipSource,
    CursorClickEffect, SpeedSegment, TimeRange, TimelinePlacement, TimelineSequence,
    VideoEditorAudioTrackRole, VideoEditorCameraSettings, VideoEditorCaptionSettings,
    VideoEditorCaptions, VideoEditorState, VideoEditorTranscriptService, ZoomCalculator,
    ZoomSegment, ZoomType,
};
use uuid::Uuid;

use crate::annotate_toolbox::{AnnotateAgentColor, AnnotateAgentTextMatcher};
use crate::core::{AgentSurface, AgentToolImage, AgentToolResult, AgentToolSpec, AgentToolbox};

// =============================================================================
// 1. Flexible Timestamp Parser (`VideoEditorAgentTime`)
// =============================================================================

pub struct VideoEditorAgentTime;

impl VideoEditorAgentTime {
    pub fn parse_value(v: &serde_json::Value) -> Option<f64> {
        match v {
            serde_json::Value::Number(n) => n.as_f64().filter(|f| f.is_finite() && *f >= 0.0),
            serde_json::Value::String(s) => Self::parse_str(s),
            _ => None,
        }
    }

    pub fn parse_str(raw: &str) -> Option<f64> {
        let trimmed = raw.trim().trim_end_matches('s').trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(sec) = trimmed.parse::<f64>() {
            return (sec.is_finite() && sec >= 0.0).then_some(sec);
        }
        let parts: Vec<&str> = trimmed.split(':').collect();
        match parts.as_slice() {
            [m_s, s_s] => {
                let m: f64 = m_s.trim().parse().ok()?;
                let s: f64 = s_s.trim().parse().ok()?;
                let total = m * 60.0 + s;
                (total.is_finite() && total >= 0.0).then_some(total)
            }
            [h_s, m_s, s_s] => {
                let h: f64 = h_s.trim().parse().ok()?;
                let m: f64 = m_s.trim().parse().ok()?;
                let s: f64 = s_s.trim().parse().ok()?;
                let total = h * 3600.0 + m * 60.0 + s;
                (total.is_finite() && total >= 0.0).then_some(total)
            }
            _ => None,
        }
    }

    pub fn format_timestamp(seconds: f64) -> String {
        let safe = if seconds.is_finite() {
            seconds.max(0.0)
        } else {
            0.0
        };
        let total_tenths = (safe * 10.0).round() as u64;
        let mins = total_tenths / 600;
        let rem_tenths = total_tenths % 600;
        let secs = rem_tenths / 10;
        let tenth = rem_tenths % 10;
        if tenth == 0 {
            format!("{mins}:{secs:02}")
        } else {
            format!("{mins}:{secs:02}.{tenth}")
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// =============================================================================
// 2. VideoEditorAgentAnalyzer (Audio Silence, Cursor Activity, Frame & OCR)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioActivity {
    pub silences: Vec<TimeRange>,
    pub speech: Vec<TimeRange>,
    pub threshold_db: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MotionStretch {
    pub range: TimeRange,
    pub focus_center: Point,
    pub spread: Size,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClickCluster {
    pub range: TimeRange,
    pub center: Point,
    pub click_count: usize,
    pub area: Size,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenTextHit {
    pub start_time: f64,
    pub end_time: f64,
    pub text: String,
    pub center: Point,
    pub rect_normalized: [f64; 4],
}

pub type FrameExtractorHook = Arc<dyn Fn(&Path, f64) -> Option<RgbaImage> + Send + Sync>;
pub type FrameOcrHook = Arc<dyn Fn(&Path, f64) -> Vec<OcrTextBlock> + Send + Sync>;
pub type CaptionTranslatorHook =
    Arc<dyn Fn(&[String], &str) -> Result<Vec<String>, String> + Send + Sync>;

/// Lazy, caching analyzer computing audio silence/speech (`16kHz` mono `50ms` RMS),
/// cursor stillness/idle/motion/click clusters, `<= 1568px` JPEG frames, and OCR bisection.
#[derive(Clone, Default)]
pub struct VideoEditorAgentAnalyzer {
    pcm_cache: HashMap<PathBuf, Vec<f32>>,
    audio_override: Option<AudioActivity>,
    transcript_cache: HashMap<PathBuf, Vec<CaptionSegment>>,
    ocr_frame_cache: HashMap<(PathBuf, i64), (Size, Vec<OcrTextBlock>)>,
    pub ocr_config: Option<OcrProviderConfig>,
    pub frame_extractor_hook: Option<FrameExtractorHook>,
    pub frame_ocr_hook: Option<FrameOcrHook>,
}

impl std::fmt::Debug for VideoEditorAgentAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoEditorAgentAnalyzer")
            .field("cached_pcm_files", &self.pcm_cache.len())
            .field("cached_ocr_frames", &self.ocr_frame_cache.len())
            .finish()
    }
}

impl VideoEditorAgentAnalyzer {
    pub const PCM_SAMPLE_RATE: u32 = 16_000;
    pub const WINDOW_SECONDS: f64 = 0.05;
    pub const BLIP_MERGE_SECONDS: f64 = 0.15;

    pub const STILL_TOLERANCE: f64 = 0.004;
    pub const REST_TOLERANCE: f64 = 0.01;
    pub const MOTION_JOIN_GAP: f64 = 0.6;
    pub const CLICK_IDLE_MARGIN: f64 = 0.5;

    pub const CLICK_CLUSTER_GAP: f64 = 1.5;
    pub const CLICK_MAX_AREA: f64 = 0.35;
    pub const CLICK_LEAD_SECONDS: f64 = 0.6;
    pub const CLICK_HOLD_SECONDS: f64 = 1.2;

    pub const MAX_COARSE_OCR_SAMPLES: usize = 60;
    pub const MIN_COARSE_OCR_STEP: f64 = 1.0;
    pub const BISECT_PRECISION_SECONDS: f64 = 0.25;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_audio_override(mut self, activity: AudioActivity) -> Self {
        self.audio_override = Some(activity);
        self
    }

    pub fn set_cached_pcm(&mut self, path: PathBuf, samples: Vec<f32>) {
        self.pcm_cache.insert(path, samples);
    }

    pub fn set_cached_transcript(&mut self, path: PathBuf, segments: Vec<CaptionSegment>) {
        self.transcript_cache.insert(path, segments);
    }

    fn ffmpeg_bin() -> &'static str {
        if Path::new("/usr/bin/ffmpeg").is_file() {
            "/usr/bin/ffmpeg"
        } else {
            "ffmpeg"
        }
    }

    /// Extracts 16 kHz mono `f32le` PCM samples via `ffmpeg`, preferring the microphone stream when present.
    pub fn extract_pcm_16k_mono(
        media_path: &Path,
        preferred_audio_stream: Option<usize>,
    ) -> Result<Vec<f32>> {
        if !media_path.is_file() {
            anyhow::bail!("Media file not found: {}", media_path.display());
        }
        let mut cmd = Command::new(Self::ffmpeg_bin());
        cmd.args(["-v", "error", "-i"]).arg(media_path);
        if let Some(stream_idx) = preferred_audio_stream {
            cmd.arg("-map").arg(format!("0:a:{stream_idx}"));
        }
        cmd.args([
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "pipe:1",
        ]);
        let out = cmd.output().with_context(|| {
            format!(
                "Failed to run ffmpeg PCM extraction on {}",
                media_path.display()
            )
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("ffmpeg PCM extraction failed: {}", stderr.trim());
        }
        let mut samples = Vec::with_capacity(out.stdout.len() / 4);
        for &chunk in out.stdout.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(chunk);
            samples.push(if v.is_finite() { v } else { 0.0 });
        }
        Ok(samples)
    }

    /// Computes silence and speech intervals from 16kHz mono PCM using 50ms RMS dBFS windows,
    /// adaptive 10th/90th percentile thresholding, and 0.15s blip merging.
    pub fn analyze_pcm_f32(
        samples: &[f32],
        sample_rate: u32,
        min_silence_duration: f64,
        threshold_db_override: Option<f64>,
    ) -> AudioActivity {
        let sr = sample_rate.max(1) as usize;
        let win_samples = ((sr as f64 * Self::WINDOW_SECONDS).round() as usize).max(1);
        let win_sec = (win_samples as f64) / (sr as f64);

        if samples.len() < win_samples {
            return AudioActivity {
                silences: Vec::new(),
                speech: Vec::new(),
                threshold_db: threshold_db_override.unwrap_or(-42.0),
            };
        }

        let db_windows: Vec<f64> = samples
            .chunks(win_samples)
            .map(|chunk| {
                let sum_sq: f64 = chunk
                    .iter()
                    .map(|&s| {
                        let d = f64::from(s);
                        d * d
                    })
                    .sum();
                let rms = (sum_sq / chunk.len() as f64).sqrt();
                (20.0 * rms.max(1e-5).log10()).clamp(-100.0, 0.0)
            })
            .collect();

        let threshold_db = threshold_db_override.unwrap_or_else(|| {
            let mut sorted = db_windows.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let p10 = sorted[(sorted.len() * 10 / 100).min(sorted.len() - 1)];
            let p90 = sorted[(sorted.len() * 90 / 100).min(sorted.len() - 1)];
            if p90 - p10 < 8.0 {
                (p90 - 6.0).min(-42.0)
            } else {
                (p10 + (p90 - p10) * 0.30).clamp(-50.0, -24.0)
            }
        });

        let total_dur = (samples.len() as f64) / (sr as f64);

        // Raw silent spans (`db <= threshold_db`)
        let mut raw_silent: Vec<TimeRange> = Vec::new();
        let mut cur_start: Option<f64> = None;
        for (i, &db) in db_windows.iter().enumerate() {
            let t0 = (i as f64) * win_sec;
            if db <= threshold_db {
                if cur_start.is_none() {
                    cur_start = Some(t0);
                }
            } else if let Some(s) = cur_start.take() {
                raw_silent.push(TimeRange::new(s, t0));
            }
        }
        if let Some(s) = cur_start.take() {
            raw_silent.push(TimeRange::new(s, total_dur));
        }

        // Merge brief noise blips (< 0.15s) between silent stretches
        let mut merged_silent: Vec<TimeRange> = Vec::new();
        for span in raw_silent {
            if let Some(last) = merged_silent.last_mut()
                && span.start - last.end <= Self::BLIP_MERGE_SECONDS
            {
                last.end = span.end;
            } else {
                merged_silent.push(span);
            }
        }

        let min_sil = min_silence_duration.max(0.15);
        let silences: Vec<TimeRange> = merged_silent
            .into_iter()
            .filter(|r| r.duration() >= min_sil)
            .collect();

        // Complementary speech spans
        let mut speech = Vec::new();
        let mut cursor = 0.0;
        for sil in &silences {
            if sil.start - cursor >= Self::BLIP_MERGE_SECONDS {
                speech.push(TimeRange::new(cursor, sil.start));
            }
            cursor = sil.end;
        }
        if total_dur - cursor >= Self::BLIP_MERGE_SECONDS {
            speech.push(TimeRange::new(cursor, total_dur));
        }

        AudioActivity {
            silences,
            speech,
            threshold_db: round2(threshold_db),
        }
    }

    pub fn audio_activity(
        &mut self,
        state: &VideoEditorState,
        min_silence_duration: f64,
        threshold_db_override: Option<f64>,
    ) -> AudioActivity {
        if let Some(ref ov) = self.audio_override {
            let mut copy = ov.clone();
            copy.silences
                .retain(|r| r.duration() >= min_silence_duration.max(0.15));
            return copy;
        }

        if state.audio_track_roles.is_empty()
            && !self.pcm_cache.contains_key(&state.editing_source_path)
        {
            return AudioActivity {
                silences: Vec::new(),
                speech: Vec::new(),
                threshold_db: threshold_db_override.unwrap_or(-42.0),
            };
        }

        let path = state.editing_source_path.clone();
        if !self.pcm_cache.contains_key(&path) {
            let mic_idx = state
                .audio_track_roles
                .iter()
                .position(|r| *r == VideoEditorAudioTrackRole::Microphone);
            let samples = Self::extract_pcm_16k_mono(&path, mic_idx).unwrap_or_default();
            self.pcm_cache.insert(path.clone(), samples);
        }

        let samples = self.pcm_cache.get(&path).map_or(&[][..], Vec::as_slice);
        Self::analyze_pcm_f32(
            samples,
            Self::PCM_SAMPLE_RATE,
            min_silence_duration,
            threshold_db_override,
        )
    }

    /// Computes source-time cursor stillness stretches (`>= min_duration`).
    pub fn cursor_still_spans(metadata: &RecordingMetadata, min_duration: f64) -> Vec<TimeRange> {
        let canonical = metadata.canonicalized_for_current_version();
        let samples = &canonical.mouse_samples;
        if samples.len() < 2 {
            return Vec::new();
        }

        let mut spans = Vec::new();
        let mut run_start = samples[0];
        let mut min_x = samples[0].normalized_x;
        let mut max_x = samples[0].normalized_x;
        let mut min_y = samples[0].normalized_y;
        let mut max_y = samples[0].normalized_y;
        let mut prev = samples[0];

        for &s in samples.iter().skip(1) {
            let step =
                (s.normalized_x - prev.normalized_x).hypot(s.normalized_y - prev.normalized_y);
            let next_min_x = min_x.min(s.normalized_x);
            let next_max_x = max_x.max(s.normalized_x);
            let next_min_y = min_y.min(s.normalized_y);
            let next_max_y = max_y.max(s.normalized_y);
            let drift = (next_max_x - next_min_x).hypot(next_max_y - next_min_y);

            if step <= Self::STILL_TOLERANCE && drift <= Self::REST_TOLERANCE * 2.5 {
                min_x = next_min_x;
                max_x = next_max_x;
                min_y = next_min_y;
                max_y = next_max_y;
            } else {
                if prev.time - run_start.time >= min_duration {
                    spans.push(TimeRange::new(run_start.time, prev.time));
                }
                run_start = s;
                min_x = s.normalized_x;
                max_x = s.normalized_x;
                min_y = s.normalized_y;
                max_y = s.normalized_y;
            }
            prev = s;
        }

        if prev.time - run_start.time >= min_duration {
            spans.push(TimeRange::new(run_start.time, prev.time));
        }

        spans
    }

    /// Computes source-time idle spans: `still ∩ silences` (when audio speech exists), minus `0.5s` click margins.
    pub fn cursor_idle_spans(
        &mut self,
        state: &VideoEditorState,
        min_duration: f64,
    ) -> Vec<TimeRange> {
        let Some(ref meta) = state.recording_metadata else {
            return Vec::new();
        };
        let mut candidates = Self::cursor_still_spans(meta, 0.25);
        if candidates.is_empty() {
            return Vec::new();
        }

        let audio = self.audio_activity(state, 0.4, None);
        if !audio.speech.is_empty() || !audio.silences.is_empty() {
            candidates = intersect_ranges(&candidates, &audio.silences);
        }

        let canonical = meta.canonicalized_for_current_version();
        if let Some(ref capture) = canonical.cursor_capture {
            let exclusions: Vec<TimeRange> = capture
                .clicks
                .iter()
                .filter(|c| c.phase == RecordedClickPhase::Down)
                .map(|c| {
                    TimeRange::new(
                        (c.time - Self::CLICK_IDLE_MARGIN).max(0.0),
                        c.time + Self::CLICK_IDLE_MARGIN,
                    )
                })
                .collect();
            candidates = subtract_ranges(&candidates, &exclusions);
        }

        candidates
            .into_iter()
            .filter(|r| r.duration() >= min_duration)
            .collect()
    }

    /// Computes active cursor motion stretches (`>= min_duration`) and their focus centers in source time.
    pub fn cursor_motion_stretches(
        metadata: &RecordingMetadata,
        min_duration: f64,
    ) -> Vec<MotionStretch> {
        let canonical = metadata.canonicalized_for_current_version();
        let samples = &canonical.mouse_samples;
        if samples.len() < 2 {
            return Vec::new();
        }

        let mut raw_active: Vec<TimeRange> = Vec::new();
        for pair in samples.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let dist = (b.normalized_x - a.normalized_x).hypot(b.normalized_y - a.normalized_y);
            if dist > Self::STILL_TOLERANCE && b.time > a.time {
                raw_active.push(TimeRange::new(a.time, b.time));
            }
        }

        let mut joined: Vec<TimeRange> = Vec::new();
        for span in raw_active {
            if let Some(last) = joined.last_mut()
                && span.start - last.end <= Self::MOTION_JOIN_GAP
            {
                last.end = span.end;
            } else {
                joined.push(span);
            }
        }

        let mut out = Vec::new();
        for range in joined {
            if range.duration() < min_duration {
                continue;
            }
            let slice: Vec<&MouseSample> = samples
                .iter()
                .filter(|s| s.time >= range.start && s.time <= range.end)
                .collect();
            if slice.is_empty() {
                continue;
            }
            let mut xs: Vec<f64> = slice.iter().map(|s| s.normalized_x).collect();
            let mut ys: Vec<f64> = slice.iter().map(|s| s.normalized_y).collect();
            xs.sort_by(|a, b| a.total_cmp(b));
            ys.sort_by(|a, b| a.total_cmp(b));
            let spread = Size::new(
                xs.last().copied().unwrap_or(0.5) - xs.first().copied().unwrap_or(0.5),
                ys.last().copied().unwrap_or(0.5) - ys.first().copied().unwrap_or(0.5),
            );
            let mid = slice.len() / 2;
            let focus_center = Point::new(xs[mid], ys[mid]).clamped_unit();
            out.push(MotionStretch {
                range,
                focus_center,
                spread,
            });
        }
        out
    }

    /// Clusters recorded mouse-down clicks (`dt <= 1.5s`, bounding box `<= 0.35`, `lead = 0.6s`, `hold = 1.2s`).
    pub fn click_clusters(metadata: &RecordingMetadata, source_duration: f64) -> Vec<ClickCluster> {
        let canonical = metadata.canonicalized_for_current_version();
        let Some(ref capture) = canonical.cursor_capture else {
            return Vec::new();
        };
        let mut downs: Vec<&RecordedClick> = capture
            .clicks
            .iter()
            .filter(|c| c.phase == RecordedClickPhase::Down)
            .collect();
        downs.sort_by(|a, b| a.time.total_cmp(&b.time));
        if downs.is_empty() {
            return Vec::new();
        }

        let mut groups: Vec<Vec<&RecordedClick>> = Vec::new();
        for click in downs {
            if let Some(cur) = groups.last_mut() {
                let last_time = cur.last().expect("non-empty cluster").time;
                let mut min_x = click.normalized_x;
                let mut max_x = click.normalized_x;
                let mut min_y = click.normalized_y;
                let mut max_y = click.normalized_y;
                for c in cur.iter() {
                    min_x = min_x.min(c.normalized_x);
                    max_x = max_x.max(c.normalized_x);
                    min_y = min_y.min(c.normalized_y);
                    max_y = max_y.max(c.normalized_y);
                }
                if click.time - last_time <= Self::CLICK_CLUSTER_GAP
                    && (max_x - min_x) <= Self::CLICK_MAX_AREA
                    && (max_y - min_y) <= Self::CLICK_MAX_AREA
                {
                    cur.push(click);
                    continue;
                }
            }
            groups.push(vec![click]);
        }

        let upper = source_duration.max(0.5);
        groups
            .into_iter()
            .map(|grp| {
                let first_t = grp.first().expect("non-empty").time;
                let last_t = grp.last().expect("non-empty").time;
                let start = (first_t - Self::CLICK_LEAD_SECONDS).max(0.0);
                let end = (last_t + Self::CLICK_HOLD_SECONDS)
                    .min(upper)
                    .max(start + ZoomSegment::MIN_DURATION);
                let mut sx = 0.0;
                let mut sy = 0.0;
                let mut min_x = f64::INFINITY;
                let mut max_x = f64::NEG_INFINITY;
                let mut min_y = f64::INFINITY;
                let mut max_y = f64::NEG_INFINITY;
                for c in &grp {
                    sx += c.normalized_x;
                    sy += c.normalized_y;
                    min_x = min_x.min(c.normalized_x);
                    max_x = max_x.max(c.normalized_x);
                    min_y = min_y.min(c.normalized_y);
                    max_y = max_y.max(c.normalized_y);
                }
                let n = grp.len() as f64;
                ClickCluster {
                    range: TimeRange::new(start, end),
                    center: Point::new(sx / n, sy / n).clamped_unit(),
                    click_count: grp.len(),
                    area: Size::new((max_x - min_x).max(0.0), (max_y - min_y).max(0.0)),
                }
            })
            .collect()
    }

    /// Projects primary-asset source-time ranges onto active structural timeline ranges.
    pub fn project_source_to_timeline(
        source_ranges: &[TimeRange],
        placements: &[TimelinePlacement],
    ) -> Vec<TimeRange> {
        let mut out = Vec::new();
        for p in placements {
            if !p.clip.is_primary() {
                continue;
            }
            for sr in source_ranges {
                let s0 = sr.start.max(p.clip.source_start);
                let s1 = sr.end.min(p.clip.source_end);
                if s1 - s0 > 0.01 {
                    let t0 = p.sequence_time_at_source(s0);
                    let t1 = p.sequence_time_at_source(s1);
                    if t1 - t0 > 0.01 {
                        out.push(TimeRange::new(t0, t1));
                    }
                }
            }
        }
        TimelineSequence::merge_ranges(out)
    }

    /// Extracts an RGBA video frame at `source_time` from `asset_path` via `ffmpeg`.
    pub fn extract_rgba_frame(&self, asset_path: &Path, source_time: f64) -> Result<RgbaImage> {
        if let Some(ref hook) = self.frame_extractor_hook
            && let Some(img) = hook(asset_path, source_time)
        {
            return Ok(img);
        }
        if !asset_path.is_file() {
            anyhow::bail!("Video asset does not exist: {}", asset_path.display());
        }
        let out = Command::new(Self::ffmpeg_bin())
            .args(["-v", "error", "-ss"])
            .arg(format!("{:.3}", source_time.max(0.0)))
            .arg("-i")
            .arg(asset_path)
            .args([
                "-frames:v",
                "1",
                "-f",
                "image2pipe",
                "-vcodec",
                "png",
                "pipe:1",
            ])
            .output()
            .with_context(|| format!("Failed to extract frame from {}", asset_path.display()))?;
        if !out.status.success() || out.stdout.is_empty() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("ffmpeg frame extraction failed: {}", stderr.trim());
        }
        let decoded =
            image::load_from_memory(&out.stdout).context("Failed to decode extracted PNG frame")?;
        Ok(decoded.to_rgba8())
    }

    /// Extracts a `<= 1568px` JPEG `AgentToolImage` for the given structural `timeline_time`.
    pub fn frame_image_at(
        &self,
        state: &VideoEditorState,
        timeline_time: f64,
    ) -> Result<(AgentToolImage, f64)> {
        let placements = state.placements();
        let normalized_t = TimelineSequence::normalized_timeline_time(timeline_time, &placements);
        let (clip, source_time) = state
            .source_context_at(normalized_t)
            .context("No active clip at requested timestamp")?;
        let asset_path = match &clip.source {
            ClipSource::Primary => state.editing_source_path.as_path(),
            ClipSource::File(p) => p.as_path(),
        };
        let rgba = self.extract_rgba_frame(asset_path, source_time)?;
        let img = AgentToolImage::from_rgba_jpeg(&rgba)
            .context("Failed to encode extracted video frame as JPEG")?;
        Ok((img, normalized_t))
    }

    fn ocr_blocks_at_source(
        &mut self,
        asset_path: &Path,
        source_time: f64,
        fallback_size: Size,
    ) -> Option<(Size, Vec<OcrTextBlock>)> {
        let key = (
            asset_path.to_path_buf(),
            (source_time.max(0.0) * 10.0).round() as i64,
        );
        if let Some(cached) = self.ocr_frame_cache.get(&key) {
            return Some(cached.clone());
        }

        if let Some(ref ocr_hook) = self.frame_ocr_hook {
            let blocks = ocr_hook(asset_path, source_time);
            let size = Size::new(fallback_size.width.max(1.0), fallback_size.height.max(1.0));
            self.ocr_frame_cache.insert(key, (size, blocks.clone()));
            return Some((size, blocks));
        }

        let rgba = self.extract_rgba_frame(asset_path, source_time).ok()?;
        let frame_size = Size::new(
            f64::from(rgba.width().max(1)),
            f64::from(rgba.height().max(1)),
        );
        let dyn_img = DynamicImage::ImageRgba8(rgba);
        let default_cfg = OcrProviderConfig::default();
        let cfg = self.ocr_config.as_ref().unwrap_or(&default_cfg);
        let blocks = OcrService::recognize_with_content_type(
            &dyn_img,
            None,
            OcrContentType::InterfaceText,
            cfg,
            false,
        )
        .map(|r| r.blocks)
        .unwrap_or_default();
        self.ocr_frame_cache
            .insert(key, (frame_size, blocks.clone()));
        Some((frame_size, blocks))
    }

    /// Searches on-screen text across active timeline clips (`<= 60` coarse samples, `>= 1.0s` step),
    /// bisecting the first 4 appearances down to `0.25s` precision.
    pub fn find_on_screen(
        &mut self,
        state: &VideoEditorState,
        query: &str,
        max_results: usize,
    ) -> Vec<ScreenTextHit> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let placements = state.placements();
        let total = state.timeline_duration();
        if placements.is_empty() || total <= 0.05 {
            return Vec::new();
        }

        let step = (total / (Self::MAX_COARSE_OCR_SAMPLES as f64)).max(Self::MIN_COARSE_OCR_STEP);
        let mut sample_times = Vec::new();
        let mut t = 0.0;
        while t < total {
            sample_times.push(t);
            t += step;
        }
        if sample_times
            .last()
            .is_none_or(|&last| (total - 0.05 - last).abs() > 0.25 && total > 0.1)
        {
            sample_times.push((total - 0.05).max(0.0));
        }

        let mut check_at = |timeline_t: f64| -> Option<(String, Point, [f64; 4])> {
            let (clip, src_t) = state.source_context_at(timeline_t)?;
            let asset_path = match &clip.source {
                ClipSource::Primary => state.editing_source_path.as_path(),
                ClipSource::File(p) => p.as_path(),
            };
            let (fsize, blocks) =
                self.ocr_blocks_at_source(asset_path, src_t, state.natural_size)?;
            let mut best: Option<(&OcrTextBlock, u32)> = None;
            for b in &blocks {
                let score = AnnotateAgentTextMatcher::score(trimmed, &b.text);
                if score > 0 && best.is_none_or(|(_, bs)| score > bs) {
                    best = Some((b, score));
                }
            }
            let (block, _) = best?;
            let w = fsize.width.max(1.0);
            let h = fsize.height.max(1.0);
            let r = block.bounds.standardized();
            let center = Point::new(r.center().x / w, r.center().y / h).clamped_unit();
            let norm = [
                round2((r.x / w).clamp(0.0, 1.0)),
                round2((r.y / h).clamp(0.0, 1.0)),
                round2((r.width / w).clamp(0.0, 1.0)),
                round2((r.height / h).clamp(0.0, 1.0)),
            ];
            Some((block.text.clone(), center, norm))
        };

        let mut hits: Vec<ScreenTextHit> = Vec::new();
        let mut bisected_count = 0usize;
        let mut prev_t: Option<f64> = None;
        let mut prev_matched = false;

        for &sample_t in &sample_times {
            let matched = check_at(sample_t);
            if let Some((text, center, rect_norm)) = matched {
                if prev_matched && let Some(last_hit) = hits.last_mut() {
                    last_hit.end_time = (sample_t + step * 0.5).min(total);
                } else {
                    let mut refined_start = sample_t;
                    if let Some(pt) = prev_t
                        && bisected_count < 4
                        && sample_t - pt > Self::BISECT_PRECISION_SECONDS
                    {
                        bisected_count += 1;
                        let mut lo = pt;
                        let mut hi = sample_t;
                        while hi - lo > Self::BISECT_PRECISION_SECONDS {
                            let mid = (lo + hi) * 0.5;
                            if check_at(mid).is_some() {
                                hi = mid;
                            } else {
                                lo = mid;
                            }
                        }
                        refined_start = hi;
                    }
                    hits.push(ScreenTextHit {
                        start_time: round2(refined_start),
                        end_time: round2((sample_t + step * 0.5).min(total)),
                        text,
                        center,
                        rect_normalized: rect_norm,
                    });
                }
                prev_matched = true;
            } else {
                prev_matched = false;
            }
            prev_t = Some(sample_t);
        }

        hits.truncate(max_results.max(1));
        hits
    }

    pub fn transcript_segments(&mut self, state: &VideoEditorState) -> Result<Vec<CaptionSegment>> {
        if !state.captions.segments.is_empty() {
            return Ok(state.captions.segments.clone());
        }
        let path = state.editing_source_path.clone();
        if let Some(cached) = self.transcript_cache.get(&path) {
            return Ok(cached.clone());
        }
        let segs = VideoEditorTranscriptService::transcribe_media(&path, &state.captions.settings)?;
        self.transcript_cache.insert(path, segs.clone());
        Ok(segs)
    }
}

fn intersect_ranges(a: &[TimeRange], b: &[TimeRange]) -> Vec<TimeRange> {
    let mut out = Vec::new();
    for ra in a {
        for rb in b {
            let s = ra.start.max(rb.start);
            let e = ra.end.min(rb.end);
            if e - s > 0.01 {
                out.push(TimeRange::new(s, e));
            }
        }
    }
    TimelineSequence::merge_ranges(out)
}

fn subtract_ranges(ranges: &[TimeRange], exclusions: &[TimeRange]) -> Vec<TimeRange> {
    let mut current = ranges.to_vec();
    for ex in exclusions {
        let mut next = Vec::new();
        for r in current {
            if ex.end <= r.start || ex.start >= r.end {
                next.push(r);
            } else {
                if ex.start > r.start + 0.01 {
                    next.push(TimeRange::new(r.start, ex.start));
                }
                if ex.end + 0.01 < r.end {
                    next.push(TimeRange::new(ex.end, r.end));
                }
            }
        }
        current = next;
    }
    current
}

// =============================================================================
// 3. Complete 31-Tool Catalog (`VideoEditorAgentToolCatalog`)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoEditorAgentToolName {
    GetTimeline,
    Seek,
    GetActivity,
    GetFrame,
    FindOnScreen,
    GetTranscript,
    GetCaptions,
    CutRange,
    TrimClip,
    Split,
    MoveClip,
    DeleteClip,
    AddZoom,
    UpdateZoom,
    RemoveZoom,
    AddSpeed,
    UpdateSpeed,
    RemoveSpeed,
    SetBackground,
    SetAudio,
    SetCursor,
    SetCamera,
    GenerateCaptions,
    EditCaption,
    AddCaption,
    RemoveCaptions,
    ReplaceInCaptions,
    TranslateCaptions,
    RemoveSilences,
    SpeedUpIdle,
    AutoZoomActivity,
}

impl VideoEditorAgentToolName {
    pub const ALL: [Self; 31] = [
        Self::GetTimeline,
        Self::Seek,
        Self::GetActivity,
        Self::GetFrame,
        Self::FindOnScreen,
        Self::GetTranscript,
        Self::GetCaptions,
        Self::CutRange,
        Self::TrimClip,
        Self::Split,
        Self::MoveClip,
        Self::DeleteClip,
        Self::AddZoom,
        Self::UpdateZoom,
        Self::RemoveZoom,
        Self::AddSpeed,
        Self::UpdateSpeed,
        Self::RemoveSpeed,
        Self::SetBackground,
        Self::SetAudio,
        Self::SetCursor,
        Self::SetCamera,
        Self::GenerateCaptions,
        Self::EditCaption,
        Self::AddCaption,
        Self::RemoveCaptions,
        Self::ReplaceInCaptions,
        Self::TranslateCaptions,
        Self::RemoveSilences,
        Self::SpeedUpIdle,
        Self::AutoZoomActivity,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GetTimeline => "get_timeline",
            Self::Seek => "seek",
            Self::GetActivity => "get_activity",
            Self::GetFrame => "get_frame",
            Self::FindOnScreen => "find_on_screen",
            Self::GetTranscript => "get_transcript",
            Self::GetCaptions => "get_captions",
            Self::CutRange => "cut_range",
            Self::TrimClip => "trim_clip",
            Self::Split => "split",
            Self::MoveClip => "move_clip",
            Self::DeleteClip => "delete_clip",
            Self::AddZoom => "add_zoom",
            Self::UpdateZoom => "update_zoom",
            Self::RemoveZoom => "remove_zoom",
            Self::AddSpeed => "add_speed",
            Self::UpdateSpeed => "update_speed",
            Self::RemoveSpeed => "remove_speed",
            Self::SetBackground => "set_background",
            Self::SetAudio => "set_audio",
            Self::SetCursor => "set_cursor",
            Self::SetCamera => "set_camera",
            Self::GenerateCaptions => "generate_captions",
            Self::EditCaption => "edit_caption",
            Self::AddCaption => "add_caption",
            Self::RemoveCaptions => "remove_captions",
            Self::ReplaceInCaptions => "replace_in_captions",
            Self::TranslateCaptions => "translate_captions",
            Self::RemoveSilences => "remove_silences",
            Self::SpeedUpIdle => "speed_up_idle",
            Self::AutoZoomActivity => "auto_zoom_activity",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == raw.trim())
    }

    pub fn is_read_only(self) -> bool {
        matches!(
            self,
            Self::GetTimeline
                | Self::Seek
                | Self::GetActivity
                | Self::GetFrame
                | Self::FindOnScreen
                | Self::GetTranscript
                | Self::GetCaptions
        )
    }
}

pub struct VideoEditorAgentToolCatalog;

impl VideoEditorAgentToolCatalog {
    /// Returns the complete 31-tool specification catalog for the Video Editor AI Agent.
    pub fn specs() -> Vec<AgentToolSpec> {
        let time_schema = serde_json::json!({
            "description": "Timeline timestamp in seconds (e.g. 12.5) or 'm:ss.s' string."
        });

        vec![
            AgentToolSpec::from_schema(
                "get_timeline",
                "Return full timeline scene JSON: clips (c#), zooms (z#), speeds (s#), background, audio, cursor, camera (h#), and captions (t#).",
                &serde_json::json!({ "type": "object", "properties": {} }),
            ),
            AgentToolSpec::from_schema(
                "seek",
                "Move the editor playhead to `time`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": { "time": time_schema },
                    "required": ["time"]
                }),
            ),
            AgentToolSpec::from_schema(
                "get_activity",
                "Inspect audio silences, speech stretches, cursor idle/motion stretches, and click bursts.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "minSilenceDuration": { "type": "number", "minimum": 0.2 },
                        "minIdleDuration": { "type": "number", "minimum": 0.5 },
                        "thresholdDb": { "type": "number", "minimum": -80.0, "maximum": -10.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "get_frame",
                "Extract a preview video frame (`<= 1568px` JPEG) at `time` (defaults to playhead).",
                &serde_json::json!({
                    "type": "object",
                    "properties": { "time": time_schema }
                }),
            ),
            AgentToolSpec::from_schema(
                "find_on_screen",
                "Search OCR text appearing in video frames across the timeline, bisecting appearances to 0.25s.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
                    },
                    "required": ["query"]
                }),
            ),
            AgentToolSpec::from_schema(
                "get_transcript",
                "Return timed speech transcript segments across the timeline.",
                &serde_json::json!({ "type": "object", "properties": {} }),
            ),
            AgentToolSpec::from_schema(
                "get_captions",
                "Return all caption segments (`t1`, `t2`, ...) with start/end times, text, and caption style.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "offset": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "cut_range",
                "Ripple-cut `[start, end]` out of the structural timeline, shifting subsequent clips, zooms, and speeds.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "start": time_schema,
                        "end": time_schema,
                        "shiftEffects": { "type": "boolean" }
                    },
                    "required": ["start", "end"]
                }),
            ),
            AgentToolSpec::from_schema(
                "trim_clip",
                "Non-destructively adjust `sourceStart` and/or `sourceEnd` (or `trimStart`/`trimEnd` deltas) of a clip (`c1`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "sourceStart": time_schema,
                        "sourceEnd": time_schema,
                        "trimStart": { "type": "number" },
                        "trimEnd": { "type": "number" }
                    },
                    "required": ["id"]
                }),
            ),
            AgentToolSpec::from_schema(
                "split",
                "Split the active clip at `time` (defaults to current playhead).",
                &serde_json::json!({
                    "type": "object",
                    "properties": { "time": time_schema }
                }),
            ),
            AgentToolSpec::from_schema(
                "move_clip",
                "Reorder clip `id` (`c#`) to 0-based `toIndex`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "toIndex": { "type": "integer", "minimum": 0 }
                    },
                    "required": ["id", "toIndex"]
                }),
            ),
            AgentToolSpec::from_schema(
                "delete_clip",
                "Delete clip `id` (`c#`), rippling later clips left (refuses to delete the last remaining clip).",
                &serde_json::json!({
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_zoom",
                "Add a zoom segment (`auto` follow-mouse or `manual` centered on `[x, y]` or on-screen `text`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "start": time_schema,
                        "end": time_schema,
                        "at": time_schema,
                        "duration": { "type": "number", "minimum": 0.5, "maximum": 30.0 },
                        "level": { "type": "number", "minimum": 1.0, "maximum": 4.0 },
                        "mode": { "type": "string", "enum": ["auto", "manual"] },
                        "center": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "text": { "type": "string", "description": "Optional on-screen text to locate and center manual zoom on." },
                        "followSpeed": { "type": "number", "minimum": 0.2, "maximum": 1.0 },
                        "focusMargin": { "type": "number", "minimum": 0.2, "maximum": 0.9 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "update_zoom",
                "Modify an existing zoom segment (`z#`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "start": time_schema,
                        "end": time_schema,
                        "duration": { "type": "number", "minimum": 0.5, "maximum": 30.0 },
                        "level": { "type": "number", "minimum": 1.0, "maximum": 4.0 },
                        "mode": { "type": "string", "enum": ["auto", "manual"] },
                        "center": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "followSpeed": { "type": "number" },
                        "focusMargin": { "type": "number" },
                        "enabled": { "type": "boolean" },
                        "transitionDuration": { "type": "number" }
                    },
                    "required": ["id"]
                }),
            ),
            AgentToolSpec::from_schema(
                "remove_zoom",
                "Remove zoom segment `id` (`z#`) or `all: true`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "all": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "add_speed",
                "Add a non-overlapping playback speed segment (`0.25..=8.0x`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "start": time_schema,
                        "end": time_schema,
                        "at": time_schema,
                        "duration": { "type": "number", "minimum": 0.5 },
                        "rate": { "type": "number", "minimum": 0.25, "maximum": 8.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "update_speed",
                "Modify rate, start, duration, or enabled state of speed segment `id` (`s#`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "start": time_schema,
                        "end": time_schema,
                        "duration": { "type": "number", "minimum": 0.5 },
                        "rate": { "type": "number", "minimum": 0.25, "maximum": 8.0 },
                        "enabled": { "type": "boolean" }
                    },
                    "required": ["id"]
                }),
            ),
            AgentToolSpec::from_schema(
                "remove_speed",
                "Remove speed segment `id` (`s#`) or `all: true`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "all": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "set_background",
                "Set Video Editor canvas background, padding (`0..=300`), corner radius (`0..=60`), shadow (`0..=1`), aspect ratio, and alignment.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "background": { "type": "string" },
                        "blurred": { "type": "boolean" },
                        "blurEffect": { "type": "string", "enum": ["soft", "frosted", "vivid", "dim"] },
                        "padding": { "type": "number", "minimum": 0.0, "maximum": 300.0 },
                        "cornerRadius": { "type": "number", "minimum": 0.0, "maximum": 60.0 },
                        "shadow": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "aspectRatio": { "type": "string", "enum": ["Auto", "Free", "1:1", "4:3", "3:2", "16:9"] },
                        "alignment": { "type": "string" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "set_audio",
                "Mute/unmute audio or adjust mixed, systemAudio, and microphone track volumes (`0.0..=2.0`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "mode": { "type": "string", "enum": ["keep", "mute", "custom"] },
                        "muted": { "type": "boolean" },
                        "volume": { "type": "number", "minimum": 0.0, "maximum": 2.0 },
                        "systemVolume": { "type": "number", "minimum": 0.0, "maximum": 2.0 },
                        "microphoneVolume": { "type": "number", "minimum": 0.0, "maximum": 2.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "set_cursor",
                "Configure Studio cursor visibility, size (`0.5..=3.0`), smoothing (`0..=1`), idle hiding, click effect (`none|ripple|heldRing`), click color, and click sound.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "show": { "type": "boolean" },
                        "size": { "type": "number", "minimum": 0.5, "maximum": 3.0 },
                        "smoothing": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "hideWhenIdle": { "type": "boolean" },
                        "idleDelay": { "type": "number", "minimum": 0.5, "maximum": 5.0 },
                        "alwaysUseArrow": { "type": "boolean" },
                        "clickEffect": { "type": "string", "enum": ["none", "ripple", "heldRing"] },
                        "clickColor": { "type": "string" },
                        "clickSound": { "type": "boolean" },
                        "clickVolume": { "type": "number", "minimum": 0.0, "maximum": 2.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "set_camera",
                "Configure Studio webcam overlay (`show`, `shape`, `size`, `position` anchor or `center`, `mirror`, `hideRange`, `unhideId`, `clearHidden`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "show": { "type": "boolean" },
                        "shape": { "type": "string", "enum": ["rectangle", "square", "circle"] },
                        "size": { "type": "number", "minimum": 0.08, "maximum": 0.60 },
                        "position": {
                            "type": "string",
                            "enum": ["topLeft", "top", "topRight", "left", "center", "right", "bottomLeft", "bottom", "bottomRight"]
                        },
                        "center": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "mirror": { "type": "boolean" },
                        "hideStart": time_schema,
                        "hideEnd": time_schema,
                        "unhideId": { "type": "string" },
                        "clearHidden": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "generate_captions",
                "Transcribe speech into timed captions and/or update caption visual settings.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "language": { "type": "string" },
                        "showOnVideo": { "type": "boolean" },
                        "position": { "type": "string", "enum": ["top", "bottom"] },
                        "textSize": { "type": "number", "minimum": 0.025, "maximum": 0.10 },
                        "bold": { "type": "boolean" },
                        "color": { "type": "string" },
                        "backgroundOpacity": { "type": "number", "minimum": 0.0, "maximum": 1.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "edit_caption",
                "Update text, start/end times, or style settings of caption `id` (`t#`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "text": { "type": "string" },
                        "start": time_schema,
                        "end": time_schema,
                        "showOnVideo": { "type": "boolean" },
                        "position": { "type": "string", "enum": ["top", "bottom"] },
                        "textSize": { "type": "number" },
                        "bold": { "type": "boolean" },
                        "color": { "type": "string" },
                        "backgroundOpacity": { "type": "number" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "add_caption",
                "Insert a manual caption cue covering `[start, end]`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "start": time_schema,
                        "end": time_schema,
                        "text": { "type": "string" }
                    },
                    "required": ["start", "end", "text"]
                }),
            ),
            AgentToolSpec::from_schema(
                "remove_captions",
                "Delete captions by `ids` (`t#`) or `all: true`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "all": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "replace_in_captions",
                "Find and replace text across all captions (supports literal or regex).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "find": { "type": "string" },
                        "replace": { "type": "string" },
                        "caseSensitive": { "type": "boolean" },
                        "regex": { "type": "boolean" }
                    },
                    "required": ["find", "replace"]
                }),
            ),
            AgentToolSpec::from_schema(
                "translate_captions",
                "Translate all caption cues into `language` (BCP-47 identifier like 'es', 'fr', 'ja', 'de').",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "language": { "type": "string" }
                    },
                    "required": ["language"]
                }),
            ),
            AgentToolSpec::from_schema(
                "remove_silences",
                "Detect and ripple-cut silent stretches across the timeline (`minDuration` default 0.6s, keeping `padding` default 0.12s).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "minDuration": { "type": "number", "minimum": 0.3, "maximum": 10.0 },
                        "padding": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "thresholdDb": { "type": "number", "minimum": -80.0, "maximum": -10.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "speed_up_idle",
                "Detect cursor-still & audio-silent idle stretches (`minDuration` default 2.0s) and add speed-up segments (`rate` default 3.0x).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "minDuration": { "type": "number", "minimum": 0.8, "maximum": 30.0 },
                        "rate": { "type": "number", "minimum": 1.25, "maximum": 8.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "auto_zoom_activity",
                "Add smart zoom segments on cursor motion stretches (`on: 'motion'`) or click bursts (`on: 'clicks'`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "on": { "type": "string", "enum": ["motion", "clicks"] },
                        "level": { "type": "number", "minimum": 1.2, "maximum": 4.0 },
                        "minDuration": { "type": "number", "minimum": 0.5, "maximum": 15.0 },
                        "replaceExisting": { "type": "boolean" }
                    }
                }),
            ),
        ]
    }
}

// =============================================================================
// 4. Reference Table (`c#`, `z#`, `s#`, `t#`, `h#`)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RefKind {
    Clip,
    Zoom,
    Speed,
    Caption,
    CameraHidden,
}

impl RefKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Clip => "c",
            Self::Zoom => "z",
            Self::Speed => "s",
            Self::Caption => "t",
            Self::CameraHidden => "h",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct VideoRefTable {
    ref_by_id: HashMap<(RefKind, Uuid), String>,
    id_by_ref: HashMap<(RefKind, String), Uuid>,
    counters: HashMap<RefKind, usize>,
}

impl VideoRefTable {
    fn get_or_assign(&mut self, kind: RefKind, id: Uuid) -> String {
        if let Some(existing) = self.ref_by_id.get(&(kind, id)) {
            return existing.clone();
        }
        let next = self.counters.entry(kind).or_insert(1);
        let short = format!("{}{}", kind.prefix(), *next);
        *next += 1;
        self.ref_by_id.insert((kind, id), short.clone());
        self.id_by_ref.insert((kind, short.clone()), id);
        short
    }

    fn rebind(&mut self, kind: RefKind, old_id: Uuid, new_id: Uuid) -> String {
        if let Some(short) = self.ref_by_id.remove(&(kind, old_id)) {
            self.ref_by_id.insert((kind, new_id), short.clone());
            self.id_by_ref.insert((kind, short.clone()), new_id);
            short
        } else {
            self.get_or_assign(kind, new_id)
        }
    }

    fn resolve(&self, kind: RefKind, raw: &str) -> Option<Uuid> {
        let trimmed = raw.trim();
        if let Some(&id) = self.id_by_ref.get(&(kind, trimmed.to_ascii_lowercase())) {
            return Some(id);
        }
        Uuid::parse_str(trimmed).ok()
    }

    fn sync_from_state(&mut self, state: &VideoEditorState) {
        for c in &state.clips {
            let _ = self.get_or_assign(RefKind::Clip, c.id);
        }
        for z in &state.zoom_segments {
            let _ = self.get_or_assign(RefKind::Zoom, z.id);
        }
        for s in &state.speed_segments {
            let _ = self.get_or_assign(RefKind::Speed, s.id);
        }
        for cap in &state.captions.segments {
            let _ = self.get_or_assign(RefKind::Caption, cap.id);
        }
        for h in &state.camera_settings.hidden_ranges {
            let _ = self.get_or_assign(RefKind::CameraHidden, h.id);
        }
    }
}

// =============================================================================
// 5. Step Describer (`VideoEditorAgentStep` & `VideoEditorAgentStepDescriber`)
// =============================================================================

/// Human-readable, clickable transcript step emitted as the Video Editor agent works.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoEditorAgentStep {
    pub tool_name: String,
    pub symbol_name: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<f64>,
}

pub struct VideoEditorAgentStepDescriber;

impl VideoEditorAgentStepDescriber {
    pub fn describe(
        tool_name: &str,
        args: &serde_json::Value,
        result: &serde_json::Value,
    ) -> VideoEditorAgentStep {
        let time = result
            .get("time")
            .or_else(|| result.get("start"))
            .or_else(|| args.get("time"))
            .or_else(|| args.get("start"))
            .or_else(|| args.get("at"))
            .and_then(VideoEditorAgentTime::parse_value);

        let ts_badge = time.map(VideoEditorAgentTime::format_timestamp);

        let (symbol, title, detail) = match tool_name {
            "get_timeline" => ("film", "Inspected timeline".to_string(), None),
            "seek" => (
                "play.fill",
                format!(
                    "Moved playhead to {}",
                    ts_badge.clone().unwrap_or_else(|| "0:00".into())
                ),
                None,
            ),
            "get_activity" => (
                "waveform",
                "Analyzed audio & cursor activity".to_string(),
                None,
            ),
            "get_frame" => (
                "photo",
                format!(
                    "Inspected frame at {}",
                    ts_badge.clone().unwrap_or_else(|| "playhead".into())
                ),
                None,
            ),
            "find_on_screen" => {
                let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                (
                    "text.magnifyingglass",
                    format!("Searched screen for \"{q}\""),
                    Some(format!("{count} match(es)")),
                )
            }
            "get_transcript" => ("quote.bubble", "Read speech transcript".to_string(), None),
            "get_captions" => ("captions.bubble", "Inspected captions".to_string(), None),
            "cut_range" => {
                let s = args
                    .get("start")
                    .and_then(VideoEditorAgentTime::parse_value)
                    .map_or_else(|| "0:00".into(), VideoEditorAgentTime::format_timestamp);
                let e = args
                    .get("end")
                    .and_then(VideoEditorAgentTime::parse_value)
                    .map_or_else(|| "0:00".into(), VideoEditorAgentTime::format_timestamp);
                ("scissors", format!("Cut {s} – {e}"), None)
            }
            "trim_clip" => {
                let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("clip");
                (
                    "timeline.selection",
                    format!("Trimmed {id}"),
                    ts_badge.clone(),
                )
            }
            "split" => (
                "scissors.badge.ellipsis",
                format!(
                    "Split clip at {}",
                    ts_badge.clone().unwrap_or_else(|| "playhead".into())
                ),
                None,
            ),
            "move_clip" => {
                let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("clip");
                ("arrow.left.arrow.right", format!("Moved {id}"), None)
            }
            "delete_clip" => {
                let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("clip");
                ("trash", format!("Deleted {id}"), None)
            }
            "add_zoom" => {
                let lvl = result
                    .get("level")
                    .or_else(|| args.get("level"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(2.0);
                (
                    "plus.magnifyingglass",
                    format!("Added {lvl:.1}x zoom"),
                    ts_badge.clone(),
                )
            }
            "update_zoom" => {
                let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("zoom");
                ("magnifyingglass", format!("Updated {id}"), ts_badge.clone())
            }
            "remove_zoom" => ("minus.magnifyingglass", "Removed zoom".to_string(), None),
            "add_speed" => {
                let rate = result
                    .get("rate")
                    .or_else(|| args.get("rate"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(2.0);
                (
                    "gauge.with.dots.needle.67percent",
                    format!("Added {rate:.2}x speed"),
                    ts_badge.clone(),
                )
            }
            "update_speed" => {
                let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("speed");
                ("speedometer", format!("Updated {id}"), ts_badge.clone())
            }
            "remove_speed" => ("tortoise", "Removed speed segment".to_string(), None),
            "set_background" => (
                "rectangle.inset.filled",
                "Updated canvas background".to_string(),
                None,
            ),
            "set_audio" => (
                "speaker.wave.2",
                "Adjusted audio settings".to_string(),
                None,
            ),
            "set_cursor" => (
                "cursorarrow.rays",
                "Updated Studio cursor".to_string(),
                None,
            ),
            "set_camera" => ("web.camera", "Updated Studio camera".to_string(), None),
            "generate_captions" => {
                let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                (
                    "captions.bubble.fill",
                    "Generated captions".to_string(),
                    Some(format!("{count} cue(s)")),
                )
            }
            "edit_caption" => ("pencil", "Edited caption".to_string(), ts_badge.clone()),
            "add_caption" => ("plus.bubble", "Added caption".to_string(), ts_badge.clone()),
            "remove_captions" => ("trash", "Removed captions".to_string(), None),
            "replace_in_captions" => {
                let n = result.get("updated").and_then(|v| v.as_u64()).unwrap_or(0);
                (
                    "arrow.triangle.2.circlepath",
                    "Replaced text in captions".to_string(),
                    Some(format!("{n} updated")),
                )
            }
            "translate_captions" => {
                let lang = args.get("language").and_then(|v| v.as_str()).unwrap_or("");
                ("globe", format!("Translated captions to {lang}"), None)
            }
            "remove_silences" => {
                let n = result.get("cuts").and_then(|v| v.as_u64()).unwrap_or(0);
                let removed_s = result
                    .get("removedSeconds")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                (
                    "waveform.slash",
                    format!("Removed {n} silent stretch(es)"),
                    Some(format!("-{removed_s:.1}s")),
                )
            }
            "speed_up_idle" => {
                let n = result.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
                (
                    "forward.fill",
                    format!("Sped up {n} idle stretch(es)"),
                    ts_badge.clone(),
                )
            }
            "auto_zoom_activity" => {
                let n = result.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
                (
                    "sparkles",
                    format!("Added {n} activity zoom(s)"),
                    ts_badge.clone(),
                )
            }
            other => ("wrench", format!("Ran {other}"), ts_badge.clone()),
        };

        VideoEditorAgentStep {
            tool_name: tool_name.to_string(),
            symbol_name: symbol.to_string(),
            title,
            detail,
            time,
        }
    }
}

// =============================================================================
// 6. VideoEditorState Handle & 31-Tool `VideoEditorAgentToolbox`
// =============================================================================

enum VideoStateRef<'a> {
    Borrowed(&'a mut VideoEditorState),
    Shared(Arc<Mutex<VideoEditorState>>),
    Owned(Box<VideoEditorState>),
    Empty,
}

impl VideoStateRef<'_> {
    fn with<R>(&self, f: impl FnOnce(&VideoEditorState) -> R) -> R {
        match self {
            Self::Borrowed(s) => f(s),
            Self::Shared(arc) => {
                let guard = arc.lock().expect("VideoEditorState mutex poisoned");
                f(&guard)
            }
            Self::Owned(s) => f(s),
            Self::Empty => panic!("VideoStateRef accessed after into_owned_state"),
        }
    }

    fn with_mut<R>(&mut self, f: impl FnOnce(&mut VideoEditorState) -> R) -> R {
        match self {
            Self::Borrowed(s) => f(s),
            Self::Shared(arc) => {
                let mut guard = arc.lock().expect("VideoEditorState mutex poisoned");
                f(&mut guard)
            }
            Self::Owned(s) => f(s),
            Self::Empty => panic!("VideoStateRef accessed after into_owned_state"),
        }
    }
}

pub type StepExecutedCallback = Arc<dyn Fn(VideoEditorAgentStep) + Send + Sync>;

/// Executes all 31 Video Editor agent tools against `VideoEditorState` inside a single
/// `begin_undo_group()` / `end_undo_group()`, capped at 80 changes per turn.
pub struct VideoEditorAgentToolbox<'a> {
    state: VideoStateRef<'a>,
    pub analyzer: VideoEditorAgentAnalyzer,
    refs: VideoRefTable,
    opened_undo_group: bool,
    run_changes: usize,
    total_changes: usize,
    pub is_exporting: bool,
    pub allows_camera_override_without_file: bool,
    pub translation_engine: TranslationEngineSelection,
    pub custom_translation_models: Vec<CustomOcrModel>,
    pub custom_translation_api_key: Option<String>,
    pub caption_translator_hook: Option<CaptionTranslatorHook>,
    pub on_step: Option<StepExecutedCallback>,
}

impl<'a> VideoEditorAgentToolbox<'a> {
    pub const MAXIMUM_CHANGES_PER_RUN: usize = 80;

    pub fn new(state: &'a mut VideoEditorState) -> Self {
        Self::with_analyzer(state, VideoEditorAgentAnalyzer::new())
    }

    pub fn with_analyzer(
        state: &'a mut VideoEditorState,
        analyzer: VideoEditorAgentAnalyzer,
    ) -> Self {
        let mut refs = VideoRefTable::default();
        refs.sync_from_state(state);
        Self {
            state: VideoStateRef::Borrowed(state),
            analyzer,
            refs,
            opened_undo_group: false,
            run_changes: 0,
            total_changes: 0,
            is_exporting: false,
            allows_camera_override_without_file: false,
            translation_engine: TranslationEngineSelection::Builtin,
            custom_translation_models: Vec::new(),
            custom_translation_api_key: None,
            caption_translator_hook: None,
            on_step: None,
        }
    }
}

impl VideoEditorAgentToolbox<'static> {
    pub fn from_shared(
        state: Arc<Mutex<VideoEditorState>>,
        analyzer: VideoEditorAgentAnalyzer,
    ) -> Self {
        let mut refs = VideoRefTable::default();
        {
            let guard = state.lock().expect("VideoEditorState mutex poisoned");
            refs.sync_from_state(&guard);
        }
        Self {
            state: VideoStateRef::Shared(state),
            analyzer,
            refs,
            opened_undo_group: false,
            run_changes: 0,
            total_changes: 0,
            is_exporting: false,
            allows_camera_override_without_file: false,
            translation_engine: TranslationEngineSelection::Builtin,
            custom_translation_models: Vec::new(),
            custom_translation_api_key: None,
            caption_translator_hook: None,
            on_step: None,
        }
    }

    pub fn owned(state: VideoEditorState, analyzer: VideoEditorAgentAnalyzer) -> Self {
        let mut refs = VideoRefTable::default();
        refs.sync_from_state(&state);
        Self {
            state: VideoStateRef::Owned(Box::new(state)),
            analyzer,
            refs,
            opened_undo_group: false,
            run_changes: 0,
            total_changes: 0,
            is_exporting: false,
            allows_camera_override_without_file: false,
            translation_engine: TranslationEngineSelection::Builtin,
            custom_translation_models: Vec::new(),
            custom_translation_api_key: None,
            caption_translator_hook: None,
            on_step: None,
        }
    }

    pub fn into_owned_state(mut self) -> Option<VideoEditorState> {
        self.finish_run();
        match std::mem::replace(&mut self.state, VideoStateRef::Empty) {
            VideoStateRef::Owned(s) => Some(*s),
            _ => None,
        }
    }
}

impl Drop for VideoEditorAgentToolbox<'_> {
    fn drop(&mut self) {
        if self.opened_undo_group {
            self.state.with_mut(|s| {
                let _ = s.end_undo_group();
            });
            self.opened_undo_group = false;
        }
    }
}

impl VideoEditorAgentToolbox<'_> {
    /// Opens the per-turn undo group and resets the 80-change counter.
    pub fn begin_run(&mut self) {
        if self.opened_undo_group {
            self.state.with_mut(|s| {
                let _ = s.end_undo_group();
            });
        }
        self.state.with_mut(VideoEditorState::begin_undo_group);
        self.opened_undo_group = true;
        self.run_changes = 0;
        self.sync_refs();
    }

    /// Closes the per-turn undo group so all edits from the turn form one `state.undo()` step.
    pub fn finish_run(&mut self) {
        if self.opened_undo_group {
            self.state.with_mut(|s| {
                let _ = s.end_undo_group();
            });
            self.opened_undo_group = false;
        }
        self.sync_refs();
    }

    fn sync_refs(&mut self) {
        self.state.with(|s| self.refs.sync_from_state(s));
    }

    fn preflight_edit(&mut self) -> Result<(), AgentToolResult> {
        if self.is_exporting {
            return Err(AgentToolResult::failure(
                "Cannot edit the video while an export is in progress.",
            ));
        }
        let is_gif = self.state.with(|s| s.is_gif);
        if is_gif {
            return Err(AgentToolResult::failure(
                "The Video Editor AI Agent supports video timelines only, not animated GIFs.",
            ));
        }
        if self.run_changes >= Self::MAXIMUM_CHANGES_PER_RUN {
            return Err(AgentToolResult::failure(format!(
                "Change limit reached ({} changes per turn).",
                Self::MAXIMUM_CHANGES_PER_RUN
            )));
        }
        if !self.opened_undo_group {
            self.state.with_mut(VideoEditorState::begin_undo_group);
            self.opened_undo_group = true;
        }
        Ok(())
    }

    fn record_mutation(&mut self, count: usize) {
        let inc = count.max(1);
        self.run_changes += inc;
        self.total_changes += inc;
    }

    fn has_camera(&self) -> bool {
        self.state.with(|s| {
            s.has_editable_camera()
                || (self.allows_camera_override_without_file
                    && s.recording_metadata
                        .as_ref()
                        .is_some_and(|m| m.camera_source.is_some()))
        })
    }

    fn zoom_camera_overlap_note(&self, zoom: &ZoomSegment) -> Option<String> {
        if !self.has_camera() {
            return None;
        }
        self.state.with(|state| {
            if !state.camera_settings.show || zoom.zoom_type != ZoomType::Manual {
                return None;
            }
            let video_rect = Rect::new(0.0, 0.0, 1.0, 1.0);
            let cam_rect = state.camera_settings.rect_in_video(video_rect, 16.0 / 9.0, 0.016);
            let crop = ZoomCalculator::crop_rect_for_camera(
                zoom.zoom_center,
                zoom.zoom_level,
                Size::new(1.0, 1.0),
            );
            if cam_rect.contains_point(zoom.zoom_center) || cam_rect.intersection(crop).is_some_and(|r| r.width * r.height > cam_rect.width * cam_rect.height * 0.5) {
                Some("Note: This zoom focuses near the Studio camera overlay; consider hiding or moving the camera for that range.".to_string())
            } else {
                None
            }
        })
    }

    fn caption_camera_overlap_note(&self) -> Option<String> {
        if !self.has_camera() {
            return None;
        }
        self.state.with(|state| {
            if !state.camera_settings.show
                || !state.captions.settings.show_on_video
                || state.captions.segments.is_empty()
            {
                return None;
            }
            let cam_y = state
                .camera_settings
                .anchor
                .map_or(state.camera_settings.center.y, |a| a.y);
            let pos = state.captions.settings.position;
            if (pos == CaptionPosition::Bottom && cam_y > 0.68)
                || (pos == CaptionPosition::Top && cam_y < 0.32)
            {
                Some("Note: Burned-in captions share the same vertical edge as the Studio camera overlay.".to_string())
            } else {
                None
            }
        })
    }

    pub fn build_scene_json(&mut self) -> serde_json::Value {
        self.sync_refs();
        let refs = self.refs.clone();
        let has_cam = self.has_camera();

        self.state.with(|state| {
            let placements = state.placements();
            let clips_json: Vec<serde_json::Value> = placements
                .iter()
                .map(|p| {
                    let id = refs
                        .ref_by_id
                        .get(&(RefKind::Clip, p.clip.id))
                        .cloned()
                        .unwrap_or_else(|| p.clip.id.to_string());
                    serde_json::json!({
                        "id": id,
                        "index": p.index,
                        "start": round2(p.start),
                        "end": round2(p.end),
                        "activeStart": round2(p.active_start()),
                        "activeEnd": round2(p.active_end()),
                        "sourceStart": round2(p.clip.source_start),
                        "sourceEnd": round2(p.clip.source_end),
                        "sourceDuration": round2(p.clip.source_duration),
                        "primary": p.clip.is_primary()
                    })
                })
                .collect();

            let zooms_json: Vec<serde_json::Value> = state
                .zoom_segments
                .iter()
                .map(|z| {
                    let id = refs
                        .ref_by_id
                        .get(&(RefKind::Zoom, z.id))
                        .cloned()
                        .unwrap_or_else(|| z.id.to_string());
                    serde_json::json!({
                        "id": id,
                        "start": round2(z.start_time),
                        "end": round2(z.end_time()),
                        "duration": round2(z.duration),
                        "level": round2(z.zoom_level),
                        "mode": match z.zoom_type {
                            ZoomType::Auto => "auto",
                            ZoomType::Manual => "manual",
                        },
                        "center": [round2(z.zoom_center.x), round2(z.zoom_center.y)],
                        "enabled": z.is_enabled
                    })
                })
                .collect();

            let speeds_json: Vec<serde_json::Value> = state
                .speed_segments
                .iter()
                .map(|s| {
                    let id = refs
                        .ref_by_id
                        .get(&(RefKind::Speed, s.id))
                        .cloned()
                        .unwrap_or_else(|| s.id.to_string());
                    serde_json::json!({
                        "id": id,
                        "start": round2(s.start_time),
                        "end": round2(s.end_time()),
                        "duration": round2(s.duration),
                        "rate": round2(s.rate),
                        "enabled": s.is_enabled
                    })
                })
                .collect();

            let bg_desc = match &state.canvas_effects.background {
                BackgroundStyle::None => "none".to_string(),
                BackgroundStyle::Gradient(g) => g.raw_value().to_string(),
                BackgroundStyle::Wallpaper(p) => p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("wallpaper")
                    .to_string(),
                BackgroundStyle::Blurred(_) => "blurred".to_string(),
                BackgroundStyle::SolidColor(c) => AnnotateAgentColor::describe(*c),
            };

            let tracks: Vec<serde_json::Value> = state
                .audio_track_roles
                .iter()
                .map(|role| {
                    let name = match role {
                        VideoEditorAudioTrackRole::Mixed => "mixed".to_string(),
                        VideoEditorAudioTrackRole::SystemAudio => "systemAudio".to_string(),
                        VideoEditorAudioTrackRole::Microphone => "microphone".to_string(),
                        VideoEditorAudioTrackRole::Additional(i) => format!("track{i}"),
                    };
                    serde_json::json!({
                        "role": name,
                        "volume": round2(state.export_settings.effective_volume_for_role(role))
                    })
                })
                .collect();

            let cursor_json = state.has_editable_cursor().then(|| {
                serde_json::json!({
                    "show": state.cursor_settings.show,
                    "size": round2(state.cursor_settings.size),
                    "smoothing": round2(state.cursor_settings.smoothing),
                    "hideWhenIdle": state.cursor_settings.hide_when_idle,
                    "idleDelay": round2(state.cursor_settings.idle_delay),
                    "alwaysUseArrow": state.cursor_settings.always_use_arrow,
                    "clickEffect": match state.cursor_settings.click_effect {
                        CursorClickEffect::None => "none",
                        CursorClickEffect::Ripple => "ripple",
                        CursorClickEffect::HeldRing => "heldRing",
                    },
                    "clickColor": AnnotateAgentColor::describe(state.cursor_settings.click_color),
                    "clickSound": state.cursor_settings.click_sound,
                    "clickVolume": round2(state.cursor_settings.click_volume)
                })
            });

            let camera_json = has_cam.then(|| {
                let hidden: Vec<serde_json::Value> = state
                    .camera_settings
                    .hidden_ranges
                    .iter()
                    .map(|h| {
                        let hid = refs
                            .ref_by_id
                            .get(&(RefKind::CameraHidden, h.id))
                            .cloned()
                            .unwrap_or_else(|| h.id.to_string());
                        serde_json::json!({
                            "id": hid,
                            "startSource": round2(h.start),
                            "endSource": round2(h.end)
                        })
                    })
                    .collect();
                serde_json::json!({
                    "show": state.camera_settings.show,
                    "shape": state.camera_settings.shape.raw_value(),
                    "size": round2(state.camera_settings.size_fraction),
                    "center": [round2(state.camera_settings.center.x), round2(state.camera_settings.center.y)],
                    "mirror": state.camera_settings.mirror,
                    "hidden": hidden
                })
            });

            let caption_items: Vec<serde_json::Value> = state
                .captions
                .segments
                .iter()
                .take(40)
                .map(|c| {
                    let cid = refs
                        .ref_by_id
                        .get(&(RefKind::Caption, c.id))
                        .cloned()
                        .unwrap_or_else(|| c.id.to_string());
                    serde_json::json!({
                        "id": cid,
                        "start": round2(c.start_source),
                        "end": round2(c.end_source),
                        "text": c.text
                    })
                })
                .collect();

            serde_json::json!({
                "duration": round2(state.timeline_duration()),
                "playableDuration": round2(state.playable_duration()),
                "outputDuration": round2(state.output_duration()),
                "size": {
                    "width": state.natural_size.width.round(),
                    "height": state.natural_size.height.round()
                },
                "playhead": round2(state.playhead),
                "hasMouseData": state.has_mouse_tracking_data(),
                "studio": {
                    "hasEditableCursor": state.has_editable_cursor(),
                    "hasEditableCamera": has_cam,
                    "captionCount": state.captions.segments.len()
                },
                "clips": clips_json,
                "zooms": zooms_json,
                "speeds": speeds_json,
                "background": {
                    "style": bg_desc,
                    "blurred": state.canvas_effects.is_blurred_background_active(),
                    "padding": round2(state.canvas_effects.padding),
                    "cornerRadius": round2(state.canvas_effects.corner_radius),
                    "shadow": round2(state.canvas_effects.shadow),
                    "aspectRatio": state.canvas_effects.aspect_ratio.raw_value(),
                    "alignment": state.canvas_effects.alignment.raw_value()
                },
                "audio": {
                    "mode": match state.export_settings.audio_mode {
                        AudioMode::KeepOriginal => "keep",
                        AudioMode::Mute => "mute",
                        AudioMode::CustomVolume => "custom",
                    },
                    "muted": state.is_muted,
                    "tracks": tracks
                },
                "cursor": cursor_json,
                "camera": camera_json,
                "captions": {
                    "totalCount": state.captions.segments.len(),
                    "showOnVideo": state.captions.settings.show_on_video,
                    "language": state.captions.settings.language,
                    "position": match state.captions.settings.position {
                        CaptionPosition::Top => "top",
                        CaptionPosition::Bottom => "bottom",
                    },
                    "textSize": round2(state.captions.settings.text_size_fraction),
                    "bold": state.captions.settings.bold,
                    "color": AnnotateAgentColor::describe(state.captions.settings.text_color),
                    "backgroundOpacity": round2(state.captions.settings.background_opacity),
                    "items": caption_items
                },
                "selection": {
                    "clip": state.selected_clip_id.and_then(|id| refs.ref_by_id.get(&(RefKind::Clip, id)).cloned()),
                    "zoom": state.selected_zoom_id.and_then(|id| refs.ref_by_id.get(&(RefKind::Zoom, id)).cloned()),
                    "speed": state.selected_speed_id.and_then(|id| refs.ref_by_id.get(&(RefKind::Speed, id)).cloned())
                }
            })
        })
    }

    // -------------------------------------------------------------------------
    // Read-Only Tools (7)
    // -------------------------------------------------------------------------

    fn tool_get_timeline(&mut self) -> AgentToolResult {
        AgentToolResult::encoded(&self.build_scene_json())
    }

    fn tool_seek(&mut self, args: &serde_json::Value) -> AgentToolResult {
        let Some(target_t) = args.get("time").and_then(VideoEditorAgentTime::parse_value) else {
            return AgentToolResult::failure("seek requires a valid 'time'.");
        };
        let playhead = self.state.with_mut(|s| {
            s.seek(target_t);
            s.playhead
        });
        AgentToolResult::encoded(&serde_json::json!({
            "time": round2(playhead)
        }))
    }

    fn tool_get_activity(&mut self, args: &serde_json::Value) -> AgentToolResult {
        let min_sil = args
            .get("minSilenceDuration")
            .or_else(|| args.get("min_silence_duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.6)
            .max(0.2);
        let min_idle = args
            .get("minIdleDuration")
            .or_else(|| args.get("min_idle_duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(2.0)
            .max(0.5);
        let thresh = args
            .get("thresholdDb")
            .or_else(|| args.get("threshold_db"))
            .and_then(|v| v.as_f64());

        let (audio, idle_tl, motion_tl, clicks_tl) = self.state.with(|state| {
            let placements = state.placements();
            let audio_act = self.analyzer.audio_activity(state, min_sil, thresh);
            let silences_tl =
                VideoEditorAgentAnalyzer::project_source_to_timeline(&audio_act.silences, &placements);
            let speech_tl =
                VideoEditorAgentAnalyzer::project_source_to_timeline(&audio_act.speech, &placements);

            let idle_src = self.analyzer.cursor_idle_spans(state, min_idle);
            let idle_projected =
                VideoEditorAgentAnalyzer::project_source_to_timeline(&idle_src, &placements);

            let motion = state
                .recording_metadata
                .as_ref()
                .map(|m| VideoEditorAgentAnalyzer::cursor_motion_stretches(m, 1.0))
                .unwrap_or_default();
            let motion_json: Vec<serde_json::Value> = motion
                .into_iter()
                .filter_map(|ms| {
                    let proj = VideoEditorAgentAnalyzer::project_source_to_timeline(
                        &[ms.range],
                        &placements,
                    );
                    let first = proj.first()?;
                    Some(serde_json::json!({
                        "start": round2(first.start),
                        "end": round2(first.end),
                        "center": [round2(ms.focus_center.x), round2(ms.focus_center.y)],
                        "spread": [round2(ms.spread.width), round2(ms.spread.height)]
                    }))
                })
                .collect();

            let clicks = state
                .recording_metadata
                .as_ref()
                .map(|m| VideoEditorAgentAnalyzer::click_clusters(m, state.duration))
                .unwrap_or_default();
            let clicks_json: Vec<serde_json::Value> = clicks
                .into_iter()
                .filter_map(|cc| {
                    let proj = VideoEditorAgentAnalyzer::project_source_to_timeline(
                        &[cc.range],
                        &placements,
                    );
                    let first = proj.first()?;
                    Some(serde_json::json!({
                        "start": round2(first.start),
                        "end": round2(first.end),
                        "center": [round2(cc.center.x), round2(cc.center.y)],
                        "clicks": cc.click_count
                    }))
                })
                .collect();

            (
                serde_json::json!({
                    "thresholdDb": audio_act.threshold_db,
                    "silences": silences_tl.iter().map(|r| serde_json::json!({"start": round2(r.start), "end": round2(r.end), "duration": round2(r.duration())})).collect::<Vec<_>>(),
                    "speech": speech_tl.iter().map(|r| serde_json::json!({"start": round2(r.start), "end": round2(r.end), "duration": round2(r.duration())})).collect::<Vec<_>>()
                }),
                idle_projected,
                motion_json,
                clicks_json,
            )
        });

        AgentToolResult::encoded(&serde_json::json!({
            "audio": audio,
            "idle": idle_tl.iter().map(|r| serde_json::json!({"start": round2(r.start), "end": round2(r.end), "duration": round2(r.duration())})).collect::<Vec<_>>(),
            "motion": motion_tl,
            "clickClusters": clicks_tl
        }))
    }

    fn tool_get_frame(&self, args: &serde_json::Value) -> AgentToolResult {
        let req_t = args
            .get("time")
            .and_then(VideoEditorAgentTime::parse_value)
            .unwrap_or_else(|| self.state.with(|s| s.playhead));

        let res = self
            .state
            .with(|state| self.analyzer.frame_image_at(state, req_t));
        match res {
            Ok((img, resolved_t)) => AgentToolResult::encoded(&serde_json::json!({
                "ok": true,
                "time": round2(resolved_t)
            }))
            .with_image(Some(img)),
            Err(err) => AgentToolResult::failure(format!("Failed to extract video frame: {err}")),
        }
    }

    fn tool_find_on_screen(&mut self, args: &serde_json::Value) -> AgentToolResult {
        let Some(query) = args.get("query").and_then(|v| v.as_str()).map(str::trim) else {
            return AgentToolResult::failure("find_on_screen requires 'query'.");
        };
        if query.is_empty() {
            return AgentToolResult::failure("find_on_screen 'query' cannot be empty.");
        }
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map_or(8usize, |n| (n as usize).clamp(1, 20));

        let hits = self
            .state
            .with(|state| self.analyzer.find_on_screen(state, query, limit));
        AgentToolResult::encoded(&serde_json::json!({
            "count": hits.len(),
            "matches": hits
        }))
    }

    fn tool_get_transcript(&mut self) -> AgentToolResult {
        let res = self.state.with(|state| {
            let placements = state.placements();
            let segs = self.analyzer.transcript_segments(state)?;
            let mapped: Vec<serde_json::Value> = segs
                .into_iter()
                .filter_map(|seg| {
                    let proj = VideoEditorAgentAnalyzer::project_source_to_timeline(
                        &[TimeRange::new(seg.start_source, seg.end_source)],
                        &placements,
                    );
                    let first = proj.first()?;
                    Some(serde_json::json!({
                        "start": round2(first.start),
                        "end": round2(first.end),
                        "text": seg.text
                    }))
                })
                .collect();
            Ok::<_, anyhow::Error>(mapped)
        });

        match res {
            Ok(segments) => AgentToolResult::encoded(&serde_json::json!({
                "count": segments.len(),
                "segments": segments
            })),
            Err(err) => AgentToolResult::failure(format!("Transcript unavailable: {err}")),
        }
    }

    fn tool_get_captions(&mut self, args: &serde_json::Value) -> AgentToolResult {
        self.sync_refs();
        let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map_or(100usize, |n| (n as usize).clamp(1, 200));

        let refs = self.refs.clone();
        let payload = self.state.with(|state| {
            let total = state.captions.segments.len();
            let items: Vec<serde_json::Value> = state
                .captions
                .segments
                .iter()
                .skip(offset)
                .take(limit)
                .map(|seg| {
                    let cid = refs
                        .ref_by_id
                        .get(&(RefKind::Caption, seg.id))
                        .cloned()
                        .unwrap_or_else(|| seg.id.to_string());
                    serde_json::json!({
                        "id": cid,
                        "start": round2(seg.start_source),
                        "end": round2(seg.end_source),
                        "text": seg.text
                    })
                })
                .collect();
            serde_json::json!({
                "total": total,
                "offset": offset,
                "items": items
            })
        });
        AgentToolResult::encoded(&payload)
    }

    // -------------------------------------------------------------------------
    // Timeline & Clip Tools (5)
    // -------------------------------------------------------------------------

    fn tool_cut_range(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(start) = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value)
        else {
            return AgentToolResult::failure("cut_range requires 'start'.");
        };
        let Some(end) = args.get("end").and_then(VideoEditorAgentTime::parse_value) else {
            return AgentToolResult::failure("cut_range requires 'end'.");
        };
        if end <= start + 0.01 {
            return AgentToolResult::failure("cut_range requires 'end' > 'start'.");
        }
        let shift_effects = args
            .get("shiftEffects")
            .or_else(|| args.get("shift_effects"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let before_zooms: HashMap<Uuid, (f64, f64)> = self.state.with(|s| {
            s.zoom_segments
                .iter()
                .map(|z| (z.id, (z.start_time, z.duration)))
                .collect()
        });
        let before_speeds: HashMap<Uuid, (f64, f64)> = self.state.with(|s| {
            s.speed_segments
                .iter()
                .map(|sp| (sp.id, (sp.start_time, sp.duration)))
                .collect()
        });

        let cut_out = self
            .state
            .with_mut(|s| s.cut_range(TimeRange::new(start, end), shift_effects));

        let Some(removed_spans) = cut_out else {
            return AgentToolResult::failure(
                "Requested cut range is outside active clips or would leave the timeline empty.",
            );
        };

        self.sync_refs();
        self.record_mutation(1);

        let (after_zooms, after_speeds, new_dur) = self.state.with(|s| {
            (
                s.zoom_segments
                    .iter()
                    .map(|z| (z.id, (z.start_time, z.duration)))
                    .collect::<HashMap<_, _>>(),
                s.speed_segments
                    .iter()
                    .map(|sp| (sp.id, (sp.start_time, sp.duration)))
                    .collect::<HashMap<_, _>>(),
                s.timeline_duration(),
            )
        });

        let mut zooms_moved = Vec::new();
        let mut zooms_removed = Vec::new();
        for (zid, old_pair) in &before_zooms {
            let short = self.refs.get_or_assign(RefKind::Zoom, *zid);
            match after_zooms.get(zid) {
                None => zooms_removed.push(short),
                Some(new_pair)
                    if (new_pair.0 - old_pair.0).abs() > 1e-4
                        || (new_pair.1 - old_pair.1).abs() > 1e-4 =>
                {
                    zooms_moved.push(short);
                }
                _ => {}
            }
        }

        let mut speeds_moved = Vec::new();
        let mut speeds_removed = Vec::new();
        for (sid, old_pair) in &before_speeds {
            let short = self.refs.get_or_assign(RefKind::Speed, *sid);
            match after_speeds.get(sid) {
                None => speeds_removed.push(short),
                Some(new_pair)
                    if (new_pair.0 - old_pair.0).abs() > 1e-4
                        || (new_pair.1 - old_pair.1).abs() > 1e-4 =>
                {
                    speeds_moved.push(short);
                }
                _ => {}
            }
        }

        let removed_secs: f64 = removed_spans.iter().map(|r| r.duration()).sum();
        AgentToolResult::encoded(&serde_json::json!({
            "removedSeconds": round2(removed_secs),
            "duration": round2(new_dur),
            "zoomsMoved": zooms_moved,
            "zoomsRemoved": zooms_removed,
            "speedsMoved": speeds_moved,
            "speedsRemoved": speeds_removed
        }))
    }

    fn tool_trim_clip(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(id_str) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("trim_clip requires 'id'.");
        };
        let Some(clip_id) = self.refs.resolve(RefKind::Clip, id_str) else {
            return AgentToolResult::failure(format!("Unknown clip '{id_str}'."));
        };

        let existing = self
            .state
            .with(|s| s.clips.iter().find(|c| c.id == clip_id).cloned());
        let Some(clip) = existing else {
            return AgentToolResult::failure(format!("Clip '{id_str}' not found."));
        };

        let mut src_start = args
            .get("sourceStart")
            .or_else(|| args.get("source_start"))
            .and_then(VideoEditorAgentTime::parse_value);
        let mut src_end = args
            .get("sourceEnd")
            .or_else(|| args.get("source_end"))
            .and_then(VideoEditorAgentTime::parse_value);

        if src_start.is_none()
            && let Some(delta) = args
                .get("trimStart")
                .or_else(|| args.get("trim_start"))
                .and_then(|v| v.as_f64())
        {
            src_start = Some((clip.source_start + delta).max(clip.slot_start));
        }
        if src_end.is_none()
            && let Some(delta) = args
                .get("trimEnd")
                .or_else(|| args.get("trim_end"))
                .and_then(|v| v.as_f64())
        {
            src_end = Some((clip.source_end - delta).min(clip.slot_end));
        }

        if src_start.is_none() && src_end.is_none() {
            return AgentToolResult::failure(
                "trim_clip requires 'sourceStart', 'sourceEnd', 'trimStart', or 'trimEnd'.",
            );
        }

        let changed = self
            .state
            .with_mut(|s| s.trim_clip(clip_id, src_start, src_end));
        if changed {
            self.record_mutation(1);
        }
        let updated = self
            .state
            .with(|s| s.clips.iter().find(|c| c.id == clip_id).cloned())
            .unwrap_or(clip);
        let short = self.refs.get_or_assign(RefKind::Clip, clip_id);

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "changed": changed,
            "sourceStart": round2(updated.source_start),
            "sourceEnd": round2(updated.source_end)
        }))
    }

    fn tool_split(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let split_t = args
            .get("time")
            .and_then(VideoEditorAgentTime::parse_value)
            .unwrap_or_else(|| self.state.with(|s| s.playhead));

        let orig_clip_id = self
            .state
            .with(|s| s.source_context_at(split_t).map(|(c, _)| c.id));
        let Some(orig_id) = orig_clip_id else {
            return AgentToolResult::failure("No active clip covers the split timestamp.");
        };

        let Some((first_id, second_id)) = self.state.with_mut(|s| s.split_clip_at(split_t)) else {
            return AgentToolResult::failure(
                "Cannot split clip too close to its start or end (minimum 0.1s per piece).",
            );
        };

        let first_ref = self.refs.rebind(RefKind::Clip, orig_id, first_id);
        let second_ref = self.refs.get_or_assign(RefKind::Clip, second_id);
        self.record_mutation(1);

        AgentToolResult::encoded(&serde_json::json!({
            "first": first_ref,
            "second": second_ref,
            "time": round2(split_t)
        }))
    }

    fn tool_move_clip(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(id_str) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("move_clip requires 'id'.");
        };
        let Some(to_index) = args
            .get("toIndex")
            .or_else(|| args.get("to_index"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
        else {
            return AgentToolResult::failure("move_clip requires non-negative 'toIndex'.");
        };
        let Some(clip_id) = self.refs.resolve(RefKind::Clip, id_str) else {
            return AgentToolResult::failure(format!("Unknown clip '{id_str}'."));
        };

        let moved = self.state.with_mut(|s| s.move_clip(clip_id, to_index));
        if moved {
            self.record_mutation(1);
        }
        let short = self.refs.get_or_assign(RefKind::Clip, clip_id);
        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "moved": moved,
            "toIndex": to_index
        }))
    }

    fn tool_delete_clip(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(id_str) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("delete_clip requires 'id'.");
        };
        let Some(clip_id) = self.refs.resolve(RefKind::Clip, id_str) else {
            return AgentToolResult::failure(format!("Unknown clip '{id_str}'."));
        };
        let clip_count = self.state.with(|s| s.clips.len());
        if clip_count <= 1 {
            return AgentToolResult::failure(
                "Cannot delete the only clip on the timeline; use cut_range or trim_clip instead.",
            );
        }

        let deleted = self.state.with_mut(|s| s.delete_clip(clip_id));
        if !deleted {
            return AgentToolResult::failure(format!("Clip '{id_str}' could not be deleted."));
        }
        self.record_mutation(1);
        AgentToolResult::encoded(&serde_json::json!({ "deleted": id_str }))
    }

    // -------------------------------------------------------------------------
    // Zoom & Speed Tools (6)
    // -------------------------------------------------------------------------

    fn tool_add_zoom(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }

        // Optional `text` lookup on screen to determine time and manual center!
        let text_hit = if let Some(query) = args.get("text").and_then(|v| v.as_str()).map(str::trim)
            && !query.is_empty()
        {
            let hits = self
                .state
                .with(|s| self.analyzer.find_on_screen(s, query, 1));
            let Some(first) = hits.into_iter().next() else {
                return AgentToolResult::failure(format!(
                    "Could not find text '{query}' on screen to zoom into."
                ));
            };
            Some(first)
        } else {
            None
        };

        let timeline_dur = self.state.with(VideoEditorState::timeline_duration);
        if timeline_dur < ZoomSegment::MIN_DURATION {
            return AgentToolResult::failure(
                "Timeline is shorter than minimum zoom duration (0.5s).",
            );
        }

        let explicit_start = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value);
        let explicit_end = args.get("end").and_then(VideoEditorAgentTime::parse_value);
        let explicit_at = args.get("at").and_then(VideoEditorAgentTime::parse_value);
        let explicit_dur = args.get("duration").and_then(|v| v.as_f64());

        let (start_time, duration) = if let (Some(s), Some(e)) = (explicit_start, explicit_end) {
            (s, (e - s).max(ZoomSegment::MIN_DURATION))
        } else if let Some(s) = explicit_start {
            (s, explicit_dur.unwrap_or(ZoomSegment::DEFAULT_DURATION))
        } else if let Some(ref hit) = text_hit {
            let dur = explicit_dur.unwrap_or_else(|| {
                (hit.end_time - hit.start_time)
                    .clamp(ZoomSegment::DEFAULT_DURATION, ZoomSegment::MAX_DURATION)
            });
            ((hit.start_time - 0.25).max(0.0), dur)
        } else {
            let at = explicit_at.unwrap_or_else(|| self.state.with(|s| s.playhead));
            let dur = explicit_dur.unwrap_or(ZoomSegment::DEFAULT_DURATION);
            ((at - dur * 0.5).max(0.0), dur)
        };

        let level = args
            .get("level")
            .and_then(|v| v.as_f64())
            .unwrap_or(ZoomSegment::DEFAULT_ZOOM_LEVEL)
            .clamp(ZoomSegment::MIN_ZOOM_LEVEL, ZoomSegment::MAX_ZOOM_LEVEL);

        let center = if let Some(arr) = args.get("center").and_then(|v| v.as_array())
            && arr.len() == 2
            && let (Some(cx), Some(cy)) = (arr[0].as_f64(), arr[1].as_f64())
        {
            Some(Point::new(cx, cy).clamped_unit())
        } else {
            text_hit.as_ref().map(|h| h.center)
        };

        let has_mouse = self.state.with(VideoEditorState::has_mouse_tracking_data);
        let zoom_type = match args.get("mode").and_then(|v| v.as_str()) {
            Some("auto") => {
                if !has_mouse {
                    return AgentToolResult::failure(
                        "Auto follow-mouse zoom requires recorded mouse tracking metadata; use mode 'manual'.",
                    );
                }
                ZoomType::Auto
            }
            Some("manual") => ZoomType::Manual,
            _ => {
                if center.is_some() || !has_mouse {
                    ZoomType::Manual
                } else {
                    ZoomType::Auto
                }
            }
        };

        let mut seg = ZoomSegment::new(
            start_time,
            duration,
            level,
            center.unwrap_or(Point::new(0.5, 0.5)),
            zoom_type,
        );
        if let Some(fs) = args
            .get("followSpeed")
            .or_else(|| args.get("follow_speed"))
            .and_then(|v| v.as_f64())
        {
            seg.auto_focus_settings.follow_speed =
                snapshotty_video::AutoFocusSettings::clamp_follow_speed(fs);
        }
        if let Some(fm) = args
            .get("focusMargin")
            .or_else(|| args.get("focus_margin"))
            .and_then(|v| v.as_f64())
        {
            seg.auto_focus_settings.focus_margin =
                snapshotty_video::AutoFocusSettings::clamp_focus_margin(fm);
        }

        let id = self.state.with_mut(|s| s.add_zoom_segment(seg));
        let stored = self
            .state
            .with(|s| s.zoom_segments.iter().find(|z| z.id == id).cloned())
            .expect("added zoom exists");
        let short = self.refs.get_or_assign(RefKind::Zoom, id);
        self.record_mutation(1);

        let note = self.zoom_camera_overlap_note(&stored);
        let mut resp = serde_json::json!({
            "id": short,
            "start": round2(stored.start_time),
            "end": round2(stored.end_time()),
            "level": round2(stored.zoom_level),
            "mode": match stored.zoom_type {
                ZoomType::Auto => "auto",
                ZoomType::Manual => "manual",
            },
            "center": [round2(stored.zoom_center.x), round2(stored.zoom_center.y)]
        });
        if let Some(n) = note {
            resp["note"] = serde_json::Value::String(n);
        }
        AgentToolResult::encoded(&resp)
    }

    fn tool_update_zoom(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(id_str) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("update_zoom requires 'id'.");
        };
        let Some(zoom_id) = self.refs.resolve(RefKind::Zoom, id_str) else {
            return AgentToolResult::failure(format!("Unknown zoom '{id_str}'."));
        };

        let existing = self
            .state
            .with(|s| s.zoom_segments.iter().find(|z| z.id == zoom_id).cloned());
        let Some(old_z) = existing else {
            return AgentToolResult::failure(format!("Zoom '{id_str}' not found."));
        };

        let start = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value);
        let duration = if let Some(d) = args.get("duration").and_then(|v| v.as_f64()) {
            Some(d)
        } else if let Some(end) = args.get("end").and_then(VideoEditorAgentTime::parse_value) {
            let s = start.unwrap_or(old_z.start_time);
            Some((end - s).max(ZoomSegment::MIN_DURATION))
        } else {
            None
        };
        let level = args.get("level").and_then(|v| v.as_f64());
        let center = args
            .get("center")
            .and_then(|v| v.as_array())
            .filter(|a| a.len() == 2)
            .and_then(|a| Some(Point::new(a[0].as_f64()?, a[1].as_f64()?).clamped_unit()));
        let mode = match args.get("mode").and_then(|v| v.as_str()) {
            Some("auto") => Some(ZoomType::Auto),
            Some("manual") => Some(ZoomType::Manual),
            _ => None,
        };
        let follow_speed = args
            .get("followSpeed")
            .or_else(|| args.get("follow_speed"))
            .and_then(|v| v.as_f64());
        let focus_margin = args
            .get("focusMargin")
            .or_else(|| args.get("focus_margin"))
            .and_then(|v| v.as_f64());
        let enabled = args.get("enabled").and_then(|v| v.as_bool());

        let mut changed = self.state.with_mut(|s| {
            s.update_zoom(
                zoom_id,
                start,
                duration,
                level,
                center,
                mode,
                follow_speed,
                focus_margin,
                enabled,
            )
        });

        if let Some(td) = args
            .get("transitionDuration")
            .or_else(|| args.get("transition_duration"))
            .and_then(|v| v.as_f64())
        {
            changed |= self.state.with_mut(|s| s.set_zoom_transition_duration(td));
        }

        if changed {
            self.record_mutation(1);
        }
        let updated = self
            .state
            .with(|s| s.zoom_segments.iter().find(|z| z.id == zoom_id).cloned())
            .unwrap_or(old_z);
        let short = self.refs.get_or_assign(RefKind::Zoom, zoom_id);
        let note = self.zoom_camera_overlap_note(&updated);

        let mut resp = serde_json::json!({
            "id": short,
            "changed": changed,
            "start": round2(updated.start_time),
            "end": round2(updated.end_time()),
            "level": round2(updated.zoom_level)
        });
        if let Some(n) = note {
            resp["note"] = serde_json::Value::String(n);
        }
        AgentToolResult::encoded(&resp)
    }

    fn tool_remove_zoom(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let remove_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut ids = Vec::new();
        if remove_all {
            ids = self
                .state
                .with(|s| s.zoom_segments.iter().map(|z| z.id).collect());
        } else {
            if let Some(s) = args.get("id").and_then(|v| v.as_str()) {
                let Some(uid) = self.refs.resolve(RefKind::Zoom, s) else {
                    return AgentToolResult::failure(format!("Unknown zoom '{s}'."));
                };
                ids.push(uid);
            }
            if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        let Some(uid) = self.refs.resolve(RefKind::Zoom, s) else {
                            return AgentToolResult::failure(format!("Unknown zoom '{s}'."));
                        };
                        ids.push(uid);
                    }
                }
            }
        }
        if ids.is_empty() && !remove_all {
            return AgentToolResult::failure("remove_zoom requires 'id', 'ids', or 'all: true'.");
        }

        let mut removed = 0usize;
        for uid in ids {
            if self.state.with_mut(|s| s.remove_zoom(uid)) {
                removed += 1;
            }
        }
        if removed > 0 {
            self.record_mutation(removed);
        }
        AgentToolResult::encoded(&serde_json::json!({ "removed": removed }))
    }

    fn tool_add_speed(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let rate = args
            .get("rate")
            .and_then(|v| v.as_f64())
            .unwrap_or(SpeedSegment::DEFAULT_RATE);
        let explicit_start = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value);
        let explicit_end = args.get("end").and_then(VideoEditorAgentTime::parse_value);
        let explicit_at = args.get("at").and_then(VideoEditorAgentTime::parse_value);
        let explicit_dur = args.get("duration").and_then(|v| v.as_f64());

        let range = if let (Some(s), Some(e)) = (explicit_start, explicit_end) {
            TimeRange::new(s, e)
        } else if let Some(s) = explicit_start {
            let d = explicit_dur.unwrap_or(SpeedSegment::DEFAULT_DURATION);
            TimeRange::new(s, s + d)
        } else {
            let at = explicit_at.unwrap_or_else(|| self.state.with(|s| s.playhead));
            let d = explicit_dur.unwrap_or(SpeedSegment::DEFAULT_DURATION);
            TimeRange::new((at - d * 0.5).max(0.0), at + d * 0.5)
        };

        let Some(id) = self.state.with_mut(|s| s.add_speed_range(range, rate)) else {
            return AgentToolResult::failure(
                "Could not add speed segment: range overlaps an existing speed segment or is shorter than 0.5s.",
            );
        };
        let stored = self
            .state
            .with(|s| s.speed_segments.iter().find(|sp| sp.id == id).cloned())
            .expect("added speed exists");
        let short = self.refs.get_or_assign(RefKind::Speed, id);
        self.record_mutation(1);

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "start": round2(stored.start_time),
            "end": round2(stored.end_time()),
            "rate": round2(stored.rate)
        }))
    }

    fn tool_update_speed(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(id_str) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("update_speed requires 'id'.");
        };
        let Some(speed_id) = self.refs.resolve(RefKind::Speed, id_str) else {
            return AgentToolResult::failure(format!("Unknown speed segment '{id_str}'."));
        };

        let existing = self.state.with(|s| {
            s.speed_segments
                .iter()
                .find(|sp| sp.id == speed_id)
                .cloned()
        });
        let Some(old_sp) = existing else {
            return AgentToolResult::failure(format!("Speed segment '{id_str}' not found."));
        };

        let start = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value);
        let duration = if let Some(d) = args.get("duration").and_then(|v| v.as_f64()) {
            Some(d)
        } else if let Some(end) = args.get("end").and_then(VideoEditorAgentTime::parse_value) {
            let s = start.unwrap_or(old_sp.start_time);
            Some((end - s).max(SpeedSegment::MIN_DURATION))
        } else {
            None
        };
        let rate = args.get("rate").and_then(|v| v.as_f64());

        let mut changed = self
            .state
            .with_mut(|s| s.update_speed(speed_id, rate, start, duration));

        if let Some(en) = args.get("enabled").and_then(|v| v.as_bool()) {
            let cur_enabled = self.state.with(|s| {
                s.speed_segments
                    .iter()
                    .find(|sp| sp.id == speed_id)
                    .map(|sp| sp.is_enabled)
            });
            if cur_enabled == Some(!en) {
                changed |= self.state.with_mut(|s| s.toggle_speed_enabled(speed_id));
            }
        }

        if changed {
            self.record_mutation(1);
        }
        let updated = self
            .state
            .with(|s| {
                s.speed_segments
                    .iter()
                    .find(|sp| sp.id == speed_id)
                    .cloned()
            })
            .unwrap_or(old_sp);
        let short = self.refs.get_or_assign(RefKind::Speed, speed_id);

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "changed": changed,
            "start": round2(updated.start_time),
            "end": round2(updated.end_time()),
            "rate": round2(updated.rate),
            "enabled": updated.is_enabled
        }))
    }

    fn tool_remove_speed(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let remove_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut ids = Vec::new();
        if remove_all {
            ids = self
                .state
                .with(|s| s.speed_segments.iter().map(|sp| sp.id).collect());
        } else {
            if let Some(s) = args.get("id").and_then(|v| v.as_str()) {
                let Some(uid) = self.refs.resolve(RefKind::Speed, s) else {
                    return AgentToolResult::failure(format!("Unknown speed '{s}'."));
                };
                ids.push(uid);
            }
            if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        let Some(uid) = self.refs.resolve(RefKind::Speed, s) else {
                            return AgentToolResult::failure(format!("Unknown speed '{s}'."));
                        };
                        ids.push(uid);
                    }
                }
            }
        }
        if ids.is_empty() && !remove_all {
            return AgentToolResult::failure("remove_speed requires 'id', 'ids', or 'all: true'.");
        }

        let mut removed = 0usize;
        for uid in ids {
            if self.state.with_mut(|s| s.remove_speed(uid)) {
                removed += 1;
            }
        }
        if removed > 0 {
            self.record_mutation(removed);
        }
        AgentToolResult::encoded(&serde_json::json!({ "removed": removed }))
    }

    // -------------------------------------------------------------------------
    // Background, Audio, Studio Cursor & Camera Tools (4)
    // -------------------------------------------------------------------------

    fn tool_set_background(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let mut effects = self.state.with(|s| s.canvas_effects.clone());
        let old_effects = effects.clone();

        if let Some(bg_str) = args.get("background").and_then(|v| v.as_str()) {
            let t = bg_str.trim();
            if t.eq_ignore_ascii_case("none") {
                effects.background = BackgroundStyle::None;
            } else if let Some(preset) = GradientPreset::from_raw(t) {
                effects.background = BackgroundStyle::Gradient(preset);
            } else if t.eq_ignore_ascii_case("gradient") {
                effects.background = BackgroundStyle::Gradient(GradientPreset::BluePurple);
            } else if t.eq_ignore_ascii_case("wallpaper")
                || t.to_ascii_lowercase().starts_with("wallpaper-")
            {
                let wallpapers = discover_bundled_wallpapers();
                if let Some((_, p)) = wallpapers
                    .iter()
                    .find(|(m, _)| m.id.eq_ignore_ascii_case(t))
                    .or_else(|| wallpapers.first())
                {
                    effects.background = BackgroundStyle::Wallpaper(p.clone());
                } else {
                    effects.background = BackgroundStyle::Gradient(GradientPreset::BluePurple);
                }
            } else if t.eq_ignore_ascii_case("blurred") {
                let wallpapers = discover_bundled_wallpapers();
                if let Some((_, p)) = wallpapers.first() {
                    effects.background = BackgroundStyle::Blurred(p.clone());
                } else {
                    effects.background = BackgroundStyle::SolidColor(Color::from_hex_u32(0x1E293B));
                }
                effects.is_blurred_background_enabled = true;
            } else if let Some(col) = AnnotateAgentColor::parse(t) {
                effects.background = if col.a <= 0.01 {
                    BackgroundStyle::None
                } else {
                    BackgroundStyle::SolidColor(col)
                };
            } else {
                return AgentToolResult::failure(format!("Unknown background '{t}'."));
            }

            if !matches!(effects.background, BackgroundStyle::None)
                && args.get("padding").is_none()
                && effects.padding <= 0.0
            {
                effects.padding = 24.0;
            }
        }

        if let Some(blurred) = args.get("blurred").and_then(|v| v.as_bool()) {
            effects.is_blurred_background_enabled = blurred;
        }
        if let Some(be) = args
            .get("blurEffect")
            .or_else(|| args.get("blur_effect"))
            .and_then(|v| v.as_str())
            .and_then(BlurredBackgroundEffect::from_raw)
        {
            effects.blur_effect = be;
        }
        if let Some(pad) = args.get("padding").and_then(|v| v.as_f64()) {
            effects.padding = pad.clamp(0.0, 300.0);
        }
        if let Some(cr) = args
            .get("cornerRadius")
            .or_else(|| args.get("corner_radius"))
            .and_then(|v| v.as_f64())
        {
            effects.corner_radius = cr.clamp(0.0, 60.0);
        }
        if let Some(sh) = args.get("shadow").and_then(|v| v.as_f64()) {
            effects.shadow = sh.clamp(0.0, 1.0);
        }
        if let Some(ar_str) = args
            .get("aspectRatio")
            .or_else(|| args.get("aspect_ratio"))
            .and_then(|v| v.as_str())
        {
            let parsed = match ar_str.trim().to_ascii_lowercase().as_str() {
                "auto" => Some(AspectRatioOption::Auto),
                "free" => Some(AspectRatioOption::Free),
                "1:1" | "square" => Some(AspectRatioOption::Square),
                "4:3" => Some(AspectRatioOption::Ratio4x3),
                "3:2" => Some(AspectRatioOption::Ratio3x2),
                "16:9" => Some(AspectRatioOption::Ratio16x9),
                _ => AspectRatioOption::from_raw(ar_str),
            };
            let Some(ar) = parsed else {
                return AgentToolResult::failure(format!("Unknown aspect ratio '{ar_str}'."));
            };
            effects.aspect_ratio = ar;
        }
        if let Some(al_str) = args.get("alignment").and_then(|v| v.as_str()) {
            let Some(al) = ImageAlignment::from_raw(al_str) else {
                return AgentToolResult::failure(format!("Unknown alignment '{al_str}'."));
            };
            effects.alignment = al;
        }

        let changed = effects != old_effects;
        if changed {
            self.state
                .with_mut(|s| s.set_canvas_effects(effects.clone()));
            self.record_mutation(1);
        }

        AgentToolResult::encoded(&serde_json::json!({
            "changed": changed,
            "padding": round2(effects.padding),
            "cornerRadius": round2(effects.corner_radius),
            "shadow": round2(effects.shadow)
        }))
    }

    fn tool_set_audio(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let mut settings = self.state.with(|s| s.export_settings.clone());
        let old_settings = settings.clone();

        if let Some(muted) = args.get("muted").and_then(|v| v.as_bool()) {
            settings.audio_mode = if muted {
                AudioMode::Mute
            } else {
                AudioMode::KeepOriginal
            };
        }
        if let Some(mode_str) = args.get("mode").and_then(|v| v.as_str()) {
            settings.audio_mode = match mode_str.trim().to_ascii_lowercase().as_str() {
                "mute" => AudioMode::Mute,
                "keep" | "keeporiginal" | "original" => AudioMode::KeepOriginal,
                "custom" | "customvolume" => AudioMode::CustomVolume,
                other => {
                    return AgentToolResult::failure(format!("Unknown audio mode '{other}'."));
                }
            };
        }

        let mut touched_volume = false;
        if let Some(vol) = args.get("volume").and_then(|v| v.as_f64()) {
            settings.set_volume_for_role(VideoEditorAudioTrackRole::Mixed, vol);
            settings.set_volume_for_role(VideoEditorAudioTrackRole::SystemAudio, vol);
            settings.set_volume_for_role(VideoEditorAudioTrackRole::Microphone, vol);
            touched_volume = true;
        }
        if let Some(sys_vol) = args
            .get("systemVolume")
            .or_else(|| args.get("system_volume"))
            .and_then(|v| v.as_f64())
        {
            settings.set_volume_for_role(VideoEditorAudioTrackRole::SystemAudio, sys_vol);
            touched_volume = true;
        }
        if let Some(mic_vol) = args
            .get("microphoneVolume")
            .or_else(|| args.get("microphone_volume"))
            .and_then(|v| v.as_f64())
        {
            settings.set_volume_for_role(VideoEditorAudioTrackRole::Microphone, mic_vol);
            touched_volume = true;
        }
        if touched_volume && args.get("mode").is_none() && args.get("muted").is_none() {
            settings.audio_mode = AudioMode::CustomVolume;
        }

        let changed = settings != old_settings;
        if changed {
            self.state
                .with_mut(|s| s.set_export_settings(settings.clone()));
            self.record_mutation(1);
        }

        AgentToolResult::encoded(&serde_json::json!({
            "changed": changed,
            "mode": match settings.audio_mode {
                AudioMode::KeepOriginal => "keep",
                AudioMode::Mute => "mute",
                AudioMode::CustomVolume => "custom",
            },
            "muted": settings.audio_mode == AudioMode::Mute,
            "volume": round2(settings.audio_volume),
            "systemVolume": round2(settings.system_audio_volume),
            "microphoneVolume": round2(settings.microphone_audio_volume)
        }))
    }

    fn tool_set_cursor(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let editable = self.state.with(VideoEditorState::has_editable_cursor);
        if !editable {
            return AgentToolResult::failure(
                "Studio cursor settings are unavailable because this recording does not have separate cursor capture metadata.",
            );
        }

        let mut cursor = self.state.with(|s| s.cursor_settings.clone());
        let old_cursor = cursor.clone();

        if let Some(show) = args.get("show").and_then(|v| v.as_bool()) {
            cursor.show = show;
        }
        if let Some(sz) = args.get("size").and_then(|v| v.as_f64()) {
            cursor.size = sz;
        }
        if let Some(sm) = args.get("smoothing").and_then(|v| v.as_f64()) {
            cursor.smoothing = sm;
        }
        if let Some(h) = args
            .get("hideWhenIdle")
            .or_else(|| args.get("hide_when_idle"))
            .and_then(|v| v.as_bool())
        {
            cursor.hide_when_idle = h;
        }
        if let Some(delay) = args
            .get("idleDelay")
            .or_else(|| args.get("idle_delay"))
            .and_then(|v| v.as_f64())
        {
            cursor.idle_delay = delay;
        }
        if let Some(arr) = args
            .get("alwaysUseArrow")
            .or_else(|| args.get("always_use_arrow"))
            .and_then(|v| v.as_bool())
        {
            cursor.always_use_arrow = arr;
        }
        if let Some(eff_str) = args
            .get("clickEffect")
            .or_else(|| args.get("click_effect"))
            .and_then(|v| v.as_str())
        {
            cursor.click_effect = match eff_str.trim().to_ascii_lowercase().as_str() {
                "none" => CursorClickEffect::None,
                "ripple" => CursorClickEffect::Ripple,
                "heldring" | "ring" | "held_ring" => CursorClickEffect::HeldRing,
                other => {
                    return AgentToolResult::failure(format!("Unknown clickEffect '{other}'."));
                }
            };
        }
        if let Some(col_str) = args
            .get("clickColor")
            .or_else(|| args.get("click_color"))
            .and_then(|v| v.as_str())
        {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown clickColor '{col_str}'."));
            };
            cursor.click_color = col.with_alpha(if col.a < 0.99 { col.a } else { 0.65 });
        }
        if let Some(snd) = args
            .get("clickSound")
            .or_else(|| args.get("click_sound"))
            .and_then(|v| v.as_bool())
        {
            cursor.click_sound = snd;
        }
        if let Some(vol) = args
            .get("clickVolume")
            .or_else(|| args.get("click_volume"))
            .and_then(|v| v.as_f64())
        {
            cursor.click_volume = vol;
        }

        let clamped = cursor.clamped();
        let changed = clamped != old_cursor;
        if changed {
            self.state
                .with_mut(|s| s.set_cursor_settings(clamped.clone()));
            self.record_mutation(1);
        }

        AgentToolResult::encoded(&serde_json::json!({
            "changed": changed,
            "show": clamped.show,
            "size": round2(clamped.size),
            "smoothing": round2(clamped.smoothing),
            "clickSound": clamped.click_sound
        }))
    }

    fn tool_set_camera(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        if !self.has_camera() {
            return AgentToolResult::failure(
                "Studio camera settings are unavailable because this recording has no separate camera overlay track.",
            );
        }

        let (mut cam, nat_size) = self
            .state
            .with(|s| (s.camera_settings.clone(), s.natural_size));
        let old_cam = cam.clone();

        if let Some(show) = args.get("show").and_then(|v| v.as_bool()) {
            cam.show = show;
        }
        if let Some(sh) = args.get("shape").and_then(|v| v.as_str()) {
            cam.shape = CameraShape::from_raw(sh);
        }
        if let Some(sz) = args.get("size").and_then(|v| v.as_f64()) {
            cam.size_fraction = sz;
        }
        if let Some(mir) = args.get("mirror").and_then(|v| v.as_bool()) {
            cam.mirror = mir;
        }
        if let Some(pos_str) = args.get("position").and_then(|v| v.as_str()) {
            let anchor = match pos_str.trim().to_ascii_lowercase().as_str() {
                "topleft" | "top-left" => Point::new(0.0, 0.0),
                "top" => Point::new(0.5, 0.0),
                "topright" | "top-right" => Point::new(1.0, 0.0),
                "left" => Point::new(0.0, 0.5),
                "center" => Point::new(0.5, 0.5),
                "right" => Point::new(1.0, 0.5),
                "bottomleft" | "bottom-left" => Point::new(0.0, 1.0),
                "bottom" => Point::new(0.5, 1.0),
                "bottomright" | "bottom-right" => Point::new(1.0, 1.0),
                other => {
                    return AgentToolResult::failure(format!("Unknown camera position '{other}'."));
                }
            };
            cam.anchor = Some(anchor);
            let vw = nat_size.width.max(1920.0);
            let vh = nat_size.height.max(1080.0);
            let r = cam.rect_in_video(
                Rect::new(0.0, 0.0, vw, vh),
                16.0 / 9.0,
                VideoEditorCameraSettings::DEFAULT_EDGE_INSET_FRACTION,
            );
            cam.center = Point::new(r.center().x / vw, r.center().y / vh).clamped_unit();
        } else if let Some(arr) = args.get("center").and_then(|v| v.as_array())
            && arr.len() == 2
            && let (Some(cx), Some(cy)) = (arr[0].as_f64(), arr[1].as_f64())
        {
            cam.anchor = None;
            cam.center = Point::new(cx, cy).clamped_unit();
        }

        if args
            .get("clearHidden")
            .or_else(|| args.get("clear_hidden"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            cam.hidden_ranges.clear();
        }
        if let Some(unhide_str) = args
            .get("unhideId")
            .or_else(|| args.get("unhide_id"))
            .and_then(|v| v.as_str())
        {
            let Some(hid) = self.refs.resolve(RefKind::CameraHidden, unhide_str) else {
                return AgentToolResult::failure(format!("Unknown hidden range '{unhide_str}'."));
            };
            cam.hidden_ranges.retain(|r| r.id != hid);
        }
        if let (Some(hs), Some(he)) = (
            args.get("hideStart")
                .or_else(|| args.get("hide_start"))
                .and_then(VideoEditorAgentTime::parse_value),
            args.get("hideEnd")
                .or_else(|| args.get("hide_end"))
                .and_then(VideoEditorAgentTime::parse_value),
        ) {
            if he <= hs + 0.05 {
                return AgentToolResult::failure("hideEnd must be greater than hideStart.");
            }
            let src_range = self.state.with(|s| {
                let placements = s.placements();
                let s0 = TimelineSequence::active_placement_at(hs, &placements)
                    .filter(|p| p.clip.is_primary())
                    .map(|p| p.source_time_at(hs))
                    .unwrap_or(hs);
                let s1 = TimelineSequence::active_placement_at((he - 0.001).max(hs), &placements)
                    .filter(|p| p.clip.is_primary())
                    .map(|p| p.source_time_at(he))
                    .unwrap_or(he);
                (s0, s1.max(s0 + CameraHiddenRange::MIN_DURATION))
            });
            cam = cam.adding_hidden_range(CameraHiddenRange::new(src_range.0, src_range.1));
        }

        let clamped = cam.clamped();
        let changed = clamped != old_cam;
        if changed {
            self.state
                .with_mut(|s| s.set_camera_settings(clamped.clone()));
            self.sync_refs();
            self.record_mutation(1);
        }

        let hidden_ids: Vec<String> = clamped
            .hidden_ranges
            .iter()
            .map(|r| self.refs.get_or_assign(RefKind::CameraHidden, r.id))
            .collect();

        AgentToolResult::encoded(&serde_json::json!({
            "changed": changed,
            "show": clamped.show,
            "shape": clamped.shape.raw_value(),
            "size": round2(clamped.size_fraction),
            "hidden": hidden_ids
        }))
    }

    // -------------------------------------------------------------------------
    // Caption Tools (6)
    // -------------------------------------------------------------------------

    fn apply_caption_style_args(
        settings: &mut VideoEditorCaptionSettings,
        args: &serde_json::Value,
    ) -> Result<(), String> {
        if let Some(show) = args
            .get("showOnVideo")
            .or_else(|| args.get("show_on_video"))
            .and_then(|v| v.as_bool())
        {
            settings.show_on_video = show;
        }
        if let Some(lang) = args.get("language").and_then(|v| v.as_str()) {
            let t = lang.trim();
            settings.language = (!t.is_empty()).then(|| t.to_string());
        }
        if let Some(pos) = args.get("position").and_then(|v| v.as_str()) {
            settings.position = match pos.trim().to_ascii_lowercase().as_str() {
                "top" => CaptionPosition::Top,
                "bottom" => CaptionPosition::Bottom,
                other => return Err(format!("Unknown caption position '{other}'.")),
            };
        }
        if let Some(sz) = args
            .get("textSize")
            .or_else(|| args.get("text_size"))
            .and_then(|v| v.as_f64())
        {
            settings.text_size_fraction = sz.clamp(
                *VideoEditorCaptionSettings::TEXT_SIZE_RANGE.start(),
                *VideoEditorCaptionSettings::TEXT_SIZE_RANGE.end(),
            );
        }
        if let Some(bold) = args.get("bold").and_then(|v| v.as_bool()) {
            settings.bold = bold;
        }
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let col = AnnotateAgentColor::parse(col_str)
                .ok_or_else(|| format!("Unknown caption color '{col_str}'."))?;
            settings.text_color = col;
        }
        if let Some(bg_op) = args
            .get("backgroundOpacity")
            .or_else(|| args.get("background_opacity"))
            .and_then(|v| v.as_f64())
        {
            settings.background_opacity = bg_op.clamp(0.0, 1.0);
        }
        Ok(())
    }

    fn tool_generate_captions(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }

        let mut settings = self.state.with(|s| s.captions.settings.clone());
        if let Err(msg) = Self::apply_caption_style_args(&mut settings, args) {
            return AgentToolResult::failure(msg);
        }
        settings.show_on_video = args
            .get("showOnVideo")
            .or_else(|| args.get("show_on_video"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let seg_res = self.state.with(|state| {
            if let Some(cached) = self
                .analyzer
                .transcript_cache
                .get(&state.editing_source_path)
            {
                Ok(cached.clone())
            } else {
                VideoEditorTranscriptService::transcribe_media(
                    &state.editing_source_path,
                    &settings,
                )
            }
        });

        let segments = match seg_res {
            Ok(segs) => segs,
            Err(err) => {
                return AgentToolResult::failure(format!("Failed to generate captions: {err}"));
            }
        };

        let count = segments.len();
        let next = VideoEditorCaptions::new(segments.clone(), settings);
        let src_path = self.state.with(|s| s.editing_source_path.clone());
        self.analyzer.set_cached_transcript(src_path, segments);
        self.state.with_mut(|s| s.set_captions(next));
        self.sync_refs();
        self.record_mutation(1);

        let mut resp = serde_json::json!({ "count": count });
        if let Some(note) = self.caption_camera_overlap_note() {
            resp["note"] = serde_json::Value::String(note);
        }
        AgentToolResult::encoded(&resp)
    }

    fn tool_edit_caption(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let mut captions = self.state.with(|s| s.captions.clone());
        let old_captions = captions.clone();

        if let Err(msg) = Self::apply_caption_style_args(&mut captions.settings, args) {
            return AgentToolResult::failure(msg);
        }

        let mut edited_ref = None;
        if let Some(id_str) = args.get("id").and_then(|v| v.as_str()) {
            let Some(cap_id) = self.refs.resolve(RefKind::Caption, id_str) else {
                return AgentToolResult::failure(format!("Unknown caption '{id_str}'."));
            };
            let Some(seg) = captions.segments.iter_mut().find(|s| s.id == cap_id) else {
                return AgentToolResult::failure(format!("Caption '{id_str}' not found."));
            };
            if let Some(txt) = args.get("text").and_then(|v| v.as_str()) {
                let t = txt.trim();
                if t.is_empty() {
                    return AgentToolResult::failure("Caption text cannot be empty.");
                }
                seg.text = t.to_string();
            }
            if let Some(st) = args
                .get("start")
                .and_then(VideoEditorAgentTime::parse_value)
            {
                seg.start_source = st;
            }
            if let Some(en) = args.get("end").and_then(VideoEditorAgentTime::parse_value) {
                seg.end_source = en.max(seg.start_source + 0.1);
            }
            edited_ref = Some(self.refs.get_or_assign(RefKind::Caption, cap_id));
        }

        let changed = captions != old_captions;
        if changed {
            self.state.with_mut(|s| s.set_captions(captions));
            self.record_mutation(1);
        }

        let mut resp = serde_json::json!({
            "changed": changed,
            "id": edited_ref
        });
        if let Some(note) = self.caption_camera_overlap_note() {
            resp["note"] = serde_json::Value::String(note);
        }
        AgentToolResult::encoded(&resp)
    }

    fn tool_add_caption(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(start_tl) = args
            .get("start")
            .and_then(VideoEditorAgentTime::parse_value)
        else {
            return AgentToolResult::failure("add_caption requires 'start'.");
        };
        let Some(end_tl) = args.get("end").and_then(VideoEditorAgentTime::parse_value) else {
            return AgentToolResult::failure("add_caption requires 'end'.");
        };
        let Some(raw_text) = args.get("text").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("add_caption requires 'text'.");
        };
        let text = raw_text.trim();
        if text.is_empty() {
            return AgentToolResult::failure("add_caption 'text' cannot be empty.");
        }
        if end_tl <= start_tl + 0.05 {
            return AgentToolResult::failure("add_caption 'end' must be greater than 'start'.");
        }

        // Convert structural timeline timestamp on primary clip to source time when applicable.
        let (start_src, end_src) = self.state.with(|s| {
            let placements = s.placements();
            let s0 = TimelineSequence::active_placement_at(start_tl, &placements)
                .filter(|p| p.clip.is_primary())
                .map(|p| p.source_time_at(start_tl))
                .unwrap_or(start_tl);
            let s1 =
                TimelineSequence::active_placement_at((end_tl - 0.001).max(start_tl), &placements)
                    .filter(|p| p.clip.is_primary())
                    .map(|p| p.source_time_at(end_tl))
                    .unwrap_or(end_tl);
            (s0, s1.max(s0 + 0.1))
        });

        let id = self
            .state
            .with_mut(|s| s.add_caption(start_src, end_src, text.to_string()));
        let short = self.refs.get_or_assign(RefKind::Caption, id);
        self.record_mutation(1);

        let mut resp = serde_json::json!({
            "id": short,
            "start": round2(start_src),
            "end": round2(end_src),
            "text": text
        });
        if let Some(note) = self.caption_camera_overlap_note() {
            resp["note"] = serde_json::Value::String(note);
        }
        AgentToolResult::encoded(&resp)
    }

    fn tool_remove_captions(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let remove_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
        if remove_all {
            let before = self.state.with(|s| s.captions.segments.len());
            if before > 0 {
                self.state.with_mut(|s| {
                    let mut next = s.captions.clone();
                    next.segments.clear();
                    s.set_captions(next);
                });
                self.record_mutation(1);
            }
            return AgentToolResult::encoded(&serde_json::json!({ "removed": before }));
        }

        let mut ids = Vec::new();
        if let Some(s) = args.get("id").and_then(|v| v.as_str()) {
            let Some(uid) = self.refs.resolve(RefKind::Caption, s) else {
                return AgentToolResult::failure(format!("Unknown caption '{s}'."));
            };
            ids.push(uid);
        }
        if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    let Some(uid) = self.refs.resolve(RefKind::Caption, s) else {
                        return AgentToolResult::failure(format!("Unknown caption '{s}'."));
                    };
                    ids.push(uid);
                }
            }
        }
        if ids.is_empty() {
            return AgentToolResult::failure(
                "remove_captions requires 'id', 'ids', or 'all: true'.",
            );
        }

        let mut removed = 0usize;
        for uid in ids {
            if self.state.with_mut(|s| s.delete_caption(uid)) {
                removed += 1;
            }
        }
        if removed > 0 {
            self.record_mutation(1);
        }
        AgentToolResult::encoded(&serde_json::json!({ "removed": removed }))
    }

    fn tool_replace_in_captions(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(find_str) = args.get("find").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("replace_in_captions requires 'find'.");
        };
        if find_str.is_empty() {
            return AgentToolResult::failure("replace_in_captions 'find' cannot be empty.");
        }
        let replace_str = args.get("replace").and_then(|v| v.as_str()).unwrap_or("");
        let case_sensitive = args
            .get("caseSensitive")
            .or_else(|| args.get("case_sensitive"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let use_regex = args.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);

        let pattern = if use_regex {
            find_str.to_string()
        } else {
            regex::escape(find_str)
        };
        let compiled = match RegexBuilder::new(&pattern)
            .case_insensitive(!case_sensitive)
            .build()
        {
            Ok(re) => re,
            Err(err) => return AgentToolResult::failure(format!("Invalid pattern: {err}")),
        };

        let mut captions = self.state.with(|s| s.captions.clone());
        let mut updated = 0usize;
        for seg in &mut captions.segments {
            let next_text = if use_regex {
                compiled.replace_all(&seg.text, replace_str).into_owned()
            } else {
                compiled
                    .replace_all(&seg.text, regex::NoExpand(replace_str))
                    .into_owned()
            };
            if next_text != seg.text {
                seg.text = next_text;
                updated += 1;
            }
        }

        if updated > 0 {
            self.state.with_mut(|s| s.set_captions(captions));
            self.record_mutation(1);
        }
        AgentToolResult::encoded(&serde_json::json!({ "updated": updated }))
    }

    fn tool_translate_captions(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let Some(lang) = args
            .get("language")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentToolResult::failure("translate_captions requires 'language'.");
        };

        let mut captions = self.state.with(|s| s.captions.clone());
        if captions.segments.is_empty() {
            return AgentToolResult::failure(
                "No captions exist yet; call generate_captions or add_caption first.",
            );
        }

        let lines: Vec<String> = captions.segments.iter().map(|s| s.text.clone()).collect();
        let translated = if let Some(ref hook) = self.caption_translator_hook {
            match hook(&lines, lang) {
                Ok(out) => out,
                Err(msg) => return AgentToolResult::failure(msg),
            }
        } else {
            match TranslationEngineResolver::translate_lines(
                &lines,
                lang,
                &self.translation_engine,
                &self.custom_translation_models,
                self.custom_translation_api_key.as_deref(),
            ) {
                Ok(out) => out,
                Err(err) => {
                    return AgentToolResult::failure(format!("Caption translation failed: {err}"));
                }
            }
        };

        for (seg, tr) in captions.segments.iter_mut().zip(translated) {
            if !tr.trim().is_empty() {
                seg.text = tr;
            }
        }
        captions.settings.language = Some(lang.to_string());
        let count = captions.segments.len();
        self.state.with_mut(|s| s.set_captions(captions));
        self.record_mutation(1);

        AgentToolResult::encoded(&serde_json::json!({
            "translated": count,
            "language": lang
        }))
    }

    // -------------------------------------------------------------------------
    // High-Level Compound Tools (3): remove_silences, speed_up_idle, auto_zoom_activity
    // -------------------------------------------------------------------------

    fn tool_remove_silences(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let min_dur = args
            .get("minDuration")
            .or_else(|| args.get("min_duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.6)
            .clamp(0.3, 10.0);
        let padding = args
            .get("padding")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.12)
            .clamp(0.0, 1.0);
        let thresh = args
            .get("thresholdDb")
            .or_else(|| args.get("threshold_db"))
            .and_then(|v| v.as_f64());

        let timeline_silences = self.state.with(|state| {
            let placements = state.placements();
            let act = self.analyzer.audio_activity(state, min_dur, thresh);
            VideoEditorAgentAnalyzer::project_source_to_timeline(&act.silences, &placements)
        });

        let mut cuts_to_apply: Vec<TimeRange> = timeline_silences
            .into_iter()
            .filter_map(|r| {
                let s = r.start + padding;
                let e = r.end - padding;
                (e - s >= 0.2).then(|| TimeRange::new(s, e))
            })
            .collect();

        // Cut from latest to earliest so earlier timeline timestamps never drift!
        cuts_to_apply.sort_by(|a, b| b.start.total_cmp(&a.start));

        let mut cuts_done = 0usize;
        let mut removed_seconds = 0.0;
        let mut earliest_cut: Option<f64> = None;

        for range in cuts_to_apply {
            if self.run_changes + cuts_done >= Self::MAXIMUM_CHANGES_PER_RUN {
                break;
            }
            if let Some(removed) = self.state.with_mut(|s| s.cut_range(range, true)) {
                let dur: f64 = removed.iter().map(|r| r.duration()).sum();
                removed_seconds += dur;
                cuts_done += 1;
                earliest_cut = Some(earliest_cut.map_or(range.start, |prev| prev.min(range.start)));
            }
        }

        if cuts_done > 0 {
            self.sync_refs();
            self.record_mutation(cuts_done);
        }
        let new_dur = self.state.with(VideoEditorState::timeline_duration);

        AgentToolResult::encoded(&serde_json::json!({
            "cuts": cuts_done,
            "removedSeconds": round2(removed_seconds),
            "duration": round2(new_dur),
            "start": earliest_cut.map(round2)
        }))
    }

    fn tool_speed_up_idle(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let min_dur = args
            .get("minDuration")
            .or_else(|| args.get("min_duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(2.0)
            .clamp(0.8, 30.0);
        let rate = args
            .get("rate")
            .and_then(|v| v.as_f64())
            .unwrap_or(3.0)
            .clamp(1.25, SpeedSegment::MAX_RATE);

        let idle_tl = self.state.with(|state| {
            let placements = state.placements();
            let src = self.analyzer.cursor_idle_spans(state, min_dur);
            VideoEditorAgentAnalyzer::project_source_to_timeline(&src, &placements)
        });

        let mut added_ids = Vec::new();
        let mut first_start = None;
        for span in idle_tl {
            if span.duration() < min_dur {
                continue;
            }
            if self.run_changes + added_ids.len() >= Self::MAXIMUM_CHANGES_PER_RUN {
                break;
            }
            if let Some(id) = self.state.with_mut(|s| s.add_speed_range(span, rate)) {
                let short = self.refs.get_or_assign(RefKind::Speed, id);
                added_ids.push(short);
                if first_start.is_none() {
                    first_start = Some(round2(span.start));
                }
            }
        }

        if !added_ids.is_empty() {
            self.record_mutation(added_ids.len());
        }

        AgentToolResult::encoded(&serde_json::json!({
            "added": added_ids.len(),
            "ids": added_ids,
            "rate": round2(rate),
            "start": first_start
        }))
    }

    fn tool_auto_zoom_activity(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.preflight_edit() {
            return err;
        }
        let has_mouse = self.state.with(VideoEditorState::has_mouse_tracking_data);
        if !has_mouse {
            return AgentToolResult::failure(
                "auto_zoom_activity requires recorded mouse/click tracking metadata.",
            );
        }

        let on_mode = args
            .get("on")
            .and_then(|v| v.as_str())
            .unwrap_or("motion")
            .trim()
            .to_ascii_lowercase();
        let level = args
            .get("level")
            .and_then(|v| v.as_f64())
            .unwrap_or(2.0)
            .clamp(1.2, ZoomSegment::MAX_ZOOM_LEVEL);
        let min_dur = args
            .get("minDuration")
            .or_else(|| args.get("min_duration"))
            .and_then(|v| v.as_f64())
            .unwrap_or(1.2)
            .clamp(ZoomSegment::MIN_DURATION, 15.0);
        let replace_existing = args
            .get("replaceExisting")
            .or_else(|| args.get("replace_existing"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if replace_existing {
            let existing: Vec<Uuid> = self
                .state
                .with(|s| s.zoom_segments.iter().map(|z| z.id).collect());
            for zid in existing {
                let _ = self.state.with_mut(|s| s.remove_zoom(zid));
            }
        }

        let candidates: Vec<(TimeRange, Point, ZoomType)> = self.state.with(|state| {
            let Some(ref meta) = state.recording_metadata else {
                return Vec::new();
            };
            let placements = state.placements();
            if on_mode == "clicks" {
                VideoEditorAgentAnalyzer::click_clusters(meta, state.duration)
                    .into_iter()
                    .filter_map(|cc| {
                        let proj = VideoEditorAgentAnalyzer::project_source_to_timeline(
                            &[cc.range],
                            &placements,
                        );
                        let first = proj.first()?;
                        (first.duration() >= ZoomSegment::MIN_DURATION).then_some((
                            *first,
                            cc.center,
                            ZoomType::Manual,
                        ))
                    })
                    .collect()
            } else {
                VideoEditorAgentAnalyzer::cursor_motion_stretches(meta, min_dur)
                    .into_iter()
                    .filter_map(|ms| {
                        let proj = VideoEditorAgentAnalyzer::project_source_to_timeline(
                            &[ms.range],
                            &placements,
                        );
                        let first = proj.first()?;
                        (first.duration() >= min_dur).then_some((
                            *first,
                            ms.focus_center,
                            ZoomType::Auto,
                        ))
                    })
                    .collect()
            }
        });

        let mut added_ids = Vec::new();
        let mut first_start = None;

        for (span, center, ztype) in candidates {
            if self.run_changes + added_ids.len() >= Self::MAXIMUM_CHANGES_PER_RUN {
                break;
            }
            let overlaps = self.state.with(|s| {
                s.zoom_segments
                    .iter()
                    .any(|z| z.is_enabled && z.start_time < span.end && z.end_time() > span.start)
            });
            if overlaps {
                continue;
            }
            let seg = ZoomSegment::new(
                span.start,
                span.duration()
                    .clamp(ZoomSegment::MIN_DURATION, ZoomSegment::MAX_DURATION),
                level,
                center,
                ztype,
            );
            let id = self.state.with_mut(|s| s.add_zoom_segment(seg));
            let short = self.refs.get_or_assign(RefKind::Zoom, id);
            added_ids.push(short);
            if first_start.is_none() {
                first_start = Some(round2(span.start));
            }
        }

        if !added_ids.is_empty() {
            self.record_mutation(added_ids.len());
        }

        AgentToolResult::encoded(&serde_json::json!({
            "added": added_ids.len(),
            "ids": added_ids,
            "on": on_mode,
            "start": first_start
        }))
    }
}

impl AgentToolbox for VideoEditorAgentToolbox<'_> {
    fn tool_specs(&self) -> Vec<AgentToolSpec> {
        VideoEditorAgentToolCatalog::specs()
    }

    fn scene_summary(&self) -> String {
        let mut copy_refs = self.refs.clone();
        self.state.with(|s| copy_refs.sync_from_state(s));
        let has_cam = self.has_camera();

        let summary = self.state.with(|state| {
            let placements = state.placements();
            let clips: Vec<serde_json::Value> = placements
                .iter()
                .map(|p| {
                    let cid = copy_refs.get_or_assign(RefKind::Clip, p.clip.id);
                    serde_json::json!({
                        "id": cid,
                        "index": p.index,
                        "start": round2(p.start),
                        "end": round2(p.end),
                        "sourceStart": round2(p.clip.source_start),
                        "sourceEnd": round2(p.clip.source_end)
                    })
                })
                .collect();
            let zooms: Vec<serde_json::Value> = state
                .zoom_segments
                .iter()
                .map(|z| {
                    let zid = copy_refs.get_or_assign(RefKind::Zoom, z.id);
                    serde_json::json!({
                        "id": zid,
                        "start": round2(z.start_time),
                        "end": round2(z.end_time()),
                        "level": round2(z.zoom_level),
                        "mode": match z.zoom_type {
                            ZoomType::Auto => "auto",
                            ZoomType::Manual => "manual",
                        }
                    })
                })
                .collect();
            let speeds: Vec<serde_json::Value> = state
                .speed_segments
                .iter()
                .map(|sp| {
                    let sid = copy_refs.get_or_assign(RefKind::Speed, sp.id);
                    serde_json::json!({
                        "id": sid,
                        "start": round2(sp.start_time),
                        "end": round2(sp.end_time()),
                        "rate": round2(sp.rate)
                    })
                })
                .collect();

            serde_json::json!({
                "duration": round2(state.timeline_duration()),
                "playableDuration": round2(state.playable_duration()),
                "outputDuration": round2(state.output_duration()),
                "playhead": round2(state.playhead),
                "hasMouseData": state.has_mouse_tracking_data(),
                "hasEditableCursor": state.has_editable_cursor(),
                "hasEditableCamera": has_cam,
                "captionCount": state.captions.segments.len(),
                "clips": clips,
                "zooms": zooms,
                "speeds": speeds
            })
        });

        serde_json::to_string(&summary).unwrap_or_else(|_| "{}".to_string())
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> AgentToolResult {
        let Some(tool) = VideoEditorAgentToolName::parse(name) else {
            return AgentToolResult::failure(format!("Unknown Video Editor tool '{name}'."));
        };
        let raw_args = if args_json.trim().is_empty() {
            "{}"
        } else {
            args_json
        };
        let args: serde_json::Value = match serde_json::from_str(raw_args) {
            Ok(v) => v,
            Err(err) => {
                return AgentToolResult::failure(format!(
                    "Invalid JSON arguments for '{name}': {err}"
                ));
            }
        };

        let result = match tool {
            VideoEditorAgentToolName::GetTimeline => self.tool_get_timeline(),
            VideoEditorAgentToolName::Seek => self.tool_seek(&args),
            VideoEditorAgentToolName::GetActivity => self.tool_get_activity(&args),
            VideoEditorAgentToolName::GetFrame => self.tool_get_frame(&args),
            VideoEditorAgentToolName::FindOnScreen => self.tool_find_on_screen(&args),
            VideoEditorAgentToolName::GetTranscript => self.tool_get_transcript(),
            VideoEditorAgentToolName::GetCaptions => self.tool_get_captions(&args),
            VideoEditorAgentToolName::CutRange => self.tool_cut_range(&args),
            VideoEditorAgentToolName::TrimClip => self.tool_trim_clip(&args),
            VideoEditorAgentToolName::Split => self.tool_split(&args),
            VideoEditorAgentToolName::MoveClip => self.tool_move_clip(&args),
            VideoEditorAgentToolName::DeleteClip => self.tool_delete_clip(&args),
            VideoEditorAgentToolName::AddZoom => self.tool_add_zoom(&args),
            VideoEditorAgentToolName::UpdateZoom => self.tool_update_zoom(&args),
            VideoEditorAgentToolName::RemoveZoom => self.tool_remove_zoom(&args),
            VideoEditorAgentToolName::AddSpeed => self.tool_add_speed(&args),
            VideoEditorAgentToolName::UpdateSpeed => self.tool_update_speed(&args),
            VideoEditorAgentToolName::RemoveSpeed => self.tool_remove_speed(&args),
            VideoEditorAgentToolName::SetBackground => self.tool_set_background(&args),
            VideoEditorAgentToolName::SetAudio => self.tool_set_audio(&args),
            VideoEditorAgentToolName::SetCursor => self.tool_set_cursor(&args),
            VideoEditorAgentToolName::SetCamera => self.tool_set_camera(&args),
            VideoEditorAgentToolName::GenerateCaptions => self.tool_generate_captions(&args),
            VideoEditorAgentToolName::EditCaption => self.tool_edit_caption(&args),
            VideoEditorAgentToolName::AddCaption => self.tool_add_caption(&args),
            VideoEditorAgentToolName::RemoveCaptions => self.tool_remove_captions(&args),
            VideoEditorAgentToolName::ReplaceInCaptions => self.tool_replace_in_captions(&args),
            VideoEditorAgentToolName::TranslateCaptions => self.tool_translate_captions(&args),
            VideoEditorAgentToolName::RemoveSilences => self.tool_remove_silences(&args),
            VideoEditorAgentToolName::SpeedUpIdle => self.tool_speed_up_idle(&args),
            VideoEditorAgentToolName::AutoZoomActivity => self.tool_auto_zoom_activity(&args),
        };

        if !result.is_error
            && let Some(ref cb) = self.on_step
        {
            let res_val =
                serde_json::from_str::<serde_json::Value>(&result.text).unwrap_or_default();
            let step = VideoEditorAgentStepDescriber::describe(tool.as_str(), &args, &res_val);
            cb(step);
        }

        result
    }

    fn surface(&self) -> AgentSurface {
        AgentSurface::VideoEditor
    }

    fn is_read_only(&self, name: &str) -> bool {
        VideoEditorAgentToolName::parse(name).is_some_and(VideoEditorAgentToolName::is_read_only)
    }

    fn change_count(&self) -> usize {
        self.total_changes
    }
}

// =============================================================================
// 7. Direct Local Quick Actions (4 Actions — No Remote Provider / No Consent!)
// =============================================================================

/// The 4 built-in Video Editor Quick Actions executed directly without calling a remote AI provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoEditorQuickAction {
    RemoveSilences,
    SpeedUpIdle,
    AutoZoomActivity {
        #[serde(default)]
        clicks_only: bool,
    },
    GenerateCaptions,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickActionResult {
    pub summary: String,
    pub changed_count: usize,
    pub step: VideoEditorAgentStep,
}

/// Runs one of the 4 direct Video Editor Quick Actions inside a single `begin_undo_group` / `end_undo_group`
/// without invoking any remote AI provider or requiring remote consent.
pub fn run_video_quick_action(
    state: &mut VideoEditorState,
    analyzer: VideoEditorAgentAnalyzer,
    action: VideoEditorQuickAction,
) -> Result<QuickActionResult, String> {
    let mut toolbox = VideoEditorAgentToolbox::with_analyzer(state, analyzer);
    toolbox.begin_run();

    let (tool_name, args) = match action {
        VideoEditorQuickAction::RemoveSilences => ("remove_silences", serde_json::json!({})),
        VideoEditorQuickAction::SpeedUpIdle => ("speed_up_idle", serde_json::json!({})),
        VideoEditorQuickAction::AutoZoomActivity { clicks_only } => (
            "auto_zoom_activity",
            if clicks_only {
                serde_json::json!({ "on": "clicks" })
            } else {
                serde_json::json!({ "on": "motion" })
            },
        ),
        VideoEditorQuickAction::GenerateCaptions => ("generate_captions", serde_json::json!({})),
    };

    let args_str = args.to_string();
    let res = toolbox.call_tool(tool_name, &args_str);
    let changes = toolbox.change_count();
    toolbox.finish_run();
    drop(toolbox);

    if res.is_error {
        return Err(res.text);
    }

    let payload: serde_json::Value = serde_json::from_str(&res.text).unwrap_or_default();
    let step = VideoEditorAgentStepDescriber::describe(tool_name, &args, &payload);

    if let Some(seek_t) = step.time {
        state.seek(seek_t);
    }

    let summary = match action {
        VideoEditorQuickAction::RemoveSilences => {
            let cuts = payload.get("cuts").and_then(|v| v.as_u64()).unwrap_or(0);
            let secs = payload
                .get("removedSeconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if cuts == 0 {
                "No silent stretches were long enough to remove.".to_string()
            } else {
                format!("Removed {cuts} silent stretch(es) ({secs:.1}s cut).")
            }
        }
        VideoEditorQuickAction::SpeedUpIdle => {
            let added = payload.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
            if added == 0 {
                "No idle stretches were detected.".to_string()
            } else {
                format!("Sped up {added} idle stretch(es) at 3x.")
            }
        }
        VideoEditorQuickAction::AutoZoomActivity { clicks_only } => {
            let added = payload.get("added").and_then(|v| v.as_u64()).unwrap_or(0);
            if added == 0 {
                "No new activity stretches needed zoom.".to_string()
            } else if clicks_only {
                format!("Added {added} click zoom(s).")
            } else {
                format!("Added {added} smart activity zoom(s).")
            }
        }
        VideoEditorQuickAction::GenerateCaptions => {
            let count = payload.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
            format!("Generated {count} caption cue(s).")
        }
    };

    Ok(QuickActionResult {
        summary,
        changed_count: changes,
        step,
    })
}
