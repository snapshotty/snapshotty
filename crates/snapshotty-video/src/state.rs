use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use snapshotty_annotate::CanvasEffects;
use snapshotty_core::{Point, Rect, Size, SnapshottyPaths};
use snapshotty_db::{
    RecordingAudioSourceTrackRole, RecordingMetadata, RecordingMetadataStore, RecordingSidecarKind,
};
use uuid::Uuid;

use crate::crop::{CropPixels, VideoCrop};
use crate::session_store::{VideoEditorSessionData, VideoEditorSessionStore};
use crate::studio::{
    CameraHiddenRange, CaptionSegment, ClickSoundSynthesizer, SpeedSegment, SubtitleCue,
    SubtitleWriter, VideoEditorCameraSettings, VideoEditorCaptionResolver, VideoEditorCaptions,
    VideoEditorCursorSettings, VideoEditorMotionBlurSettings, VideoEditorTranscriptService,
};
use crate::timeline::{
    ClipSource, TimeRange, TimelineClip, TimelineCut, TimelinePlacement, TimelineSequence,
    TimelineSequenceMap, TimelineViewport,
};
use crate::zoom_autofocus::{
    AutoFocusCameraSample, VideoEditorAutoFocusEngine, VideoEditorCameraState, ZoomCalculator,
    ZoomSegment, ZoomType,
};

// =============================================================================
// Media Probe (ffprobe + gif)
// =============================================================================

/// Media stream metadata probed from a video or animated GIF file.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaProbeInfo {
    pub duration_seconds: f64,
    pub natural_size: Size,
    pub frame_rate: f64,
    pub audio_track_ids: Vec<i32>,
    pub is_gif: bool,
    pub gif_frame_count: usize,
    pub file_size_bytes: u64,
}

impl MediaProbeInfo {
    pub fn audio_track_count(&self) -> usize {
        self.audio_track_ids.len()
    }

    pub fn probe(path: &Path) -> Result<Self> {
        if !path.is_file() {
            anyhow::bail!("media file does not exist: {}", path.display());
        }
        let file_size_bytes = std::fs::metadata(path).map_or(0, |m| m.len());
        let is_gif = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gif"));

        if is_gif {
            return Self::probe_gif(path, file_size_bytes);
        }
        Self::probe_video(path, file_size_bytes)
    }

    fn probe_gif(path: &Path, file_size_bytes: u64) -> Result<Self> {
        let file = File::open(path)?;
        let mut opts = gif::DecodeOptions::new();
        opts.set_color_output(gif::ColorOutput::RGBA);
        let mut decoder = opts
            .read_info(BufReader::new(file))
            .map_err(|e| anyhow::anyhow!("failed to decode GIF {}: {e}", path.display()))?;

        let width = f64::from(decoder.width());
        let height = f64::from(decoder.height());
        let mut frame_count = 0usize;
        let mut total_delay_cs = 0u64;
        while let Some(frame) = decoder
            .read_next_frame()
            .map_err(|e| anyhow::anyhow!("failed reading GIF frame: {e}"))?
        {
            frame_count += 1;
            total_delay_cs += u64::from(frame.delay.max(2));
        }
        let duration_seconds = (total_delay_cs as f64) / 100.0;
        let fps = if duration_seconds > 0.0 {
            ((frame_count as f64) / duration_seconds).clamp(1.0, 60.0)
        } else {
            15.0
        };

        Ok(Self {
            duration_seconds: duration_seconds.max(0.1),
            natural_size: Size::new(width.max(1.0), height.max(1.0)),
            frame_rate: fps,
            audio_track_ids: Vec::new(),
            is_gif: true,
            gif_frame_count: frame_count,
            file_size_bytes,
        })
    }

    fn probe_video(path: &Path, file_size_bytes: u64) -> Result<Self> {
        let ffprobe = if Path::new("/usr/bin/ffprobe").is_file() {
            "/usr/bin/ffprobe"
        } else {
            "ffprobe"
        };
        let out = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-show_format",
                "-show_streams",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
            .with_context(|| format!("failed to invoke ffprobe on {}", path.display()))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("ffprobe failed on {}: {}", path.display(), stderr.trim());
        }

        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).context("invalid JSON emitted by ffprobe")?;

        let mut duration_seconds = json
            .get("format")
            .and_then(|f| f.get("duration"))
            .and_then(|d| d.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let mut width = 0.0_f64;
        let mut height = 0.0_f64;
        let mut frame_rate = 30.0_f64;
        let mut audio_track_ids = Vec::new();

        if let Some(streams) = json.get("streams").and_then(|s| s.as_array()) {
            for (idx, stream) in streams.iter().enumerate() {
                let codec_type = stream
                    .get("codec_type")
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                if codec_type == "video" && width <= 0.0 {
                    width = stream
                        .get("width")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0);
                    height = stream
                        .get("height")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0);
                    if let Some(rate_str) = stream
                        .get("avg_frame_rate")
                        .and_then(|v| v.as_str())
                        .filter(|s| *s != "0/0")
                        .or_else(|| stream.get("r_frame_rate").and_then(|v| v.as_str()))
                        && let Some(parsed_fps) = parse_rational_fps(rate_str)
                    {
                        frame_rate = parsed_fps.clamp(1.0, 240.0);
                    }
                    if duration_seconds <= 0.0
                        && let Some(sd) = stream
                            .get("duration")
                            .and_then(|d| d.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                    {
                        duration_seconds = sd;
                    }
                } else if codec_type == "audio" {
                    let track_id = stream
                        .get("index")
                        .and_then(serde_json::Value::as_i64)
                        .map_or((idx + 1) as i32, |v| v as i32);
                    audio_track_ids.push(track_id);
                }
            }
        }

        Ok(Self {
            duration_seconds: duration_seconds.max(TimelineClip::MIN_DURATION),
            natural_size: Size::new(width.max(2.0), height.max(2.0)),
            frame_rate,
            audio_track_ids,
            is_gif: false,
            gif_frame_count: 0,
            file_size_bytes,
        })
    }
}

fn parse_rational_fps(raw: &str) -> Option<f64> {
    if let Some((num_s, den_s)) = raw.split_once('/') {
        let num: f64 = num_s.parse().ok()?;
        let den: f64 = den_s.parse().ok()?;
        if den > 0.0 && num > 0.0 {
            return Some(num / den);
        }
        None
    } else {
        raw.parse::<f64>().ok().filter(|v| *v > 0.0)
    }
}

// =============================================================================
// Export Layout, Dimension Presets, Quality, Audio Mode & Roles
// =============================================================================

/// Pixel-aligned dimension math for H.264/HEVC video export.
pub struct VideoEditorExportLayout;

impl VideoEditorExportLayout {
    pub const MINIMUM_EVEN_DIMENSION: u32 = 2;

    pub fn even_dimension(value: f64) -> u32 {
        if !value.is_finite() || value <= 2.0 {
            return Self::MINIMUM_EVEN_DIMENSION;
        }
        let rounded = (value.round() as u32).max(Self::MINIMUM_EVEN_DIMENSION);
        (rounded - (rounded % 2)).max(Self::MINIMUM_EVEN_DIMENSION)
    }

    pub fn even_size(size: Size) -> Size {
        Size::new(
            f64::from(Self::even_dimension(size.width)),
            f64::from(Self::even_dimension(size.height)),
        )
    }

    pub fn aspect_ratio_canvas_size(natural_size: Size, aspect_ratio: Size) -> Size {
        if natural_size.width <= 0.0
            || natural_size.height <= 0.0
            || aspect_ratio.width <= 0.0
            || aspect_ratio.height <= 0.0
        {
            return Size::ZERO;
        }
        let natural_short = natural_size.width.min(natural_size.height);
        let ratio_short = aspect_ratio.width.min(aspect_ratio.height);
        let scale = natural_short / ratio_short;
        Self::even_size(Size::new(
            aspect_ratio.width * scale,
            aspect_ratio.height * scale,
        ))
    }

    pub fn aspect_fit_rect(source_size: Size, canvas_size: Size) -> Rect {
        if source_size.width <= 0.0
            || source_size.height <= 0.0
            || canvas_size.width <= 0.0
            || canvas_size.height <= 0.0
        {
            return Rect::new(0.0, 0.0, canvas_size.width, canvas_size.height);
        }
        let scale =
            (canvas_size.width / source_size.width).min(canvas_size.height / source_size.height);
        let w = source_size.width * scale;
        let h = source_size.height * scale;
        Rect::new(
            (canvas_size.width - w) * 0.5,
            (canvas_size.height - h) * 0.5,
            w,
            h,
        )
    }
}

/// Output encoding quality preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ExportQuality {
    #[serde(alias = "low")]
    Low,
    #[serde(alias = "medium")]
    Medium,
    #[default]
    #[serde(alias = "high")]
    High,
}

impl ExportQuality {
    pub fn bitrate_multiplier(self) -> f64 {
        match self {
            Self::Low => 0.3,
            Self::Medium => 0.6,
            Self::High => 1.0,
        }
    }

    pub fn x264_crf(self) -> u32 {
        match self {
            Self::Low => 28,
            Self::Medium => 23,
            Self::High => 18,
        }
    }
}

/// Audio handling mode during video export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AudioMode {
    #[default]
    #[serde(rename = "Keep Original", alias = "keepOriginal", alias = "keep")]
    KeepOriginal,
    #[serde(rename = "Mute", alias = "mute")]
    Mute,
    #[serde(rename = "Custom Volume", alias = "customVolume", alias = "custom")]
    CustomVolume,
}

pub type AudioExportMode = AudioMode;

/// Semantic role of an audio stream in a single-track or multi-track recording.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoEditorAudioTrackRole {
    Mixed,
    SystemAudio,
    Microphone,
    Additional(usize),
}

impl VideoEditorAudioTrackRole {
    pub fn roles_for_track_count(count: usize) -> Vec<Self> {
        match count {
            0 => Vec::new(),
            1 => vec![Self::Mixed],
            _ => (0..count)
                .map(|idx| match idx {
                    0 => Self::SystemAudio,
                    1 => Self::Microphone,
                    other => Self::Additional(other + 1),
                })
                .collect(),
        }
    }

    pub fn roles_from_metadata(
        audio_track_ids: &[i32],
        metadata: Option<&RecordingMetadata>,
    ) -> Vec<Self> {
        let count = audio_track_ids.len();
        if count == 0 {
            return Vec::new();
        }
        if let Some(meta) = metadata
            && meta.audio_source_file.is_some()
        {
            if !meta.audio_source_tracks.is_empty() {
                let by_id: HashMap<i32, RecordingAudioSourceTrackRole> = meta
                    .audio_source_tracks
                    .iter()
                    .map(|t| (t.track_id, t.role))
                    .collect();
                let mapped: Vec<Self> = audio_track_ids
                    .iter()
                    .filter_map(|id| by_id.get(id).copied().map(Self::from_source_role))
                    .collect();
                if mapped.len() == count {
                    return mapped;
                }
            }
            if meta.audio_source_track_roles.len() == count {
                return meta
                    .audio_source_track_roles
                    .iter()
                    .copied()
                    .map(Self::from_source_role)
                    .collect();
            }
        }
        Self::roles_for_track_count(count)
    }

    fn from_source_role(role: RecordingAudioSourceTrackRole) -> Self {
        match role {
            RecordingAudioSourceTrackRole::SystemAudio => Self::SystemAudio,
            RecordingAudioSourceTrackRole::Microphone => Self::Microphone,
        }
    }
}

/// Resolution / aspect-ratio preset for video & GIF export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ExportDimensionPreset {
    #[default]
    #[serde(rename = "Original", alias = "original")]
    Original,
    #[serde(rename = "1:1", alias = "ratio1x1")]
    Ratio1x1,
    #[serde(rename = "4:3", alias = "ratio4x3")]
    Ratio4x3,
    #[serde(rename = "3:4", alias = "ratio3x4")]
    Ratio3x4,
    #[serde(rename = "3:2", alias = "ratio3x2")]
    Ratio3x2,
    #[serde(rename = "2:3", alias = "ratio2x3")]
    Ratio2x3,
    #[serde(rename = "16:9", alias = "ratio16x9")]
    Ratio16x9,
    #[serde(rename = "9:16", alias = "ratio9x16")]
    Ratio9x16,
    #[serde(rename = "90%", alias = "percent90")]
    Percent90,
    #[serde(rename = "80%", alias = "percent80")]
    Percent80,
    #[serde(rename = "60%", alias = "percent60")]
    Percent60,
    #[serde(rename = "50%", alias = "percent50")]
    Percent50,
    #[serde(rename = "40%", alias = "percent40")]
    Percent40,
    #[serde(rename = "30%", alias = "percent30")]
    Percent30,
    #[serde(rename = "20%", alias = "percent20")]
    Percent20,
    #[serde(rename = "Custom", alias = "custom")]
    Custom,
}

impl ExportDimensionPreset {
    pub fn scale_factor(self) -> Option<f64> {
        match self {
            Self::Percent90 => Some(0.90),
            Self::Percent80 => Some(0.80),
            Self::Percent60 => Some(0.60),
            Self::Percent50 => Some(0.50),
            Self::Percent40 => Some(0.40),
            Self::Percent30 => Some(0.30),
            Self::Percent20 => Some(0.20),
            _ => None,
        }
    }

    pub fn aspect_ratio(self) -> Option<Size> {
        match self {
            Self::Ratio1x1 => Some(Size::new(1.0, 1.0)),
            Self::Ratio4x3 => Some(Size::new(4.0, 3.0)),
            Self::Ratio3x4 => Some(Size::new(3.0, 4.0)),
            Self::Ratio3x2 => Some(Size::new(3.0, 2.0)),
            Self::Ratio2x3 => Some(Size::new(2.0, 3.0)),
            Self::Ratio16x9 => Some(Size::new(16.0, 9.0)),
            Self::Ratio9x16 => Some(Size::new(9.0, 16.0)),
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_unit_volume() -> f64 {
    1.0
}

fn default_custom_w() -> u32 {
    1920
}

fn default_custom_h() -> u32 {
    1080
}

/// Complete export settings container (dimensions, quality, audio mode, per-role `0..=200%` volume).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSettings {
    #[serde(default)]
    pub quality: ExportQuality,
    #[serde(default)]
    pub dimension_preset: ExportDimensionPreset,
    #[serde(default = "default_custom_w")]
    pub custom_width: u32,
    #[serde(default = "default_custom_h")]
    pub custom_height: u32,
    #[serde(default = "default_true")]
    pub aspect_ratio_locked: bool,
    #[serde(default)]
    pub audio_mode: AudioMode,
    /// Mixed / fallback volume (`0.0..=2.0`, representing `0..=200%`).
    #[serde(default = "default_unit_volume")]
    pub audio_volume: f64,
    /// System audio lane volume (`0.0..=2.0`).
    #[serde(default = "default_unit_volume")]
    pub system_audio_volume: f64,
    /// Microphone lane volume (`0.0..=2.0`).
    #[serde(default = "default_unit_volume")]
    pub microphone_audio_volume: f64,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub additional_volumes: HashMap<usize, f64>,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            quality: ExportQuality::High,
            dimension_preset: ExportDimensionPreset::Original,
            custom_width: 1920,
            custom_height: 1080,
            aspect_ratio_locked: true,
            audio_mode: AudioMode::KeepOriginal,
            audio_volume: 1.0,
            system_audio_volume: 1.0,
            microphone_audio_volume: 1.0,
            additional_volumes: HashMap::new(),
        }
    }
}

impl ExportSettings {
    pub const MIN_AUDIO_VOLUME: f64 = 0.0;
    pub const MAX_AUDIO_VOLUME: f64 = 2.0;

    pub fn clamp_volume(volume: f64) -> f64 {
        if !volume.is_finite() {
            return 1.0;
        }
        volume.clamp(Self::MIN_AUDIO_VOLUME, Self::MAX_AUDIO_VOLUME)
    }

    pub fn should_include_audio(&self) -> bool {
        self.audio_mode != AudioMode::Mute
    }

    pub fn volume_for_role(&self, role: &VideoEditorAudioTrackRole) -> f64 {
        match role {
            VideoEditorAudioTrackRole::Mixed => Self::clamp_volume(self.audio_volume),
            VideoEditorAudioTrackRole::SystemAudio => Self::clamp_volume(self.system_audio_volume),
            VideoEditorAudioTrackRole::Microphone => {
                Self::clamp_volume(self.microphone_audio_volume)
            }
            VideoEditorAudioTrackRole::Additional(idx) => self
                .additional_volumes
                .get(idx)
                .copied()
                .map_or_else(|| Self::clamp_volume(self.audio_volume), Self::clamp_volume),
        }
    }

    pub fn effective_volume_for_role(&self, role: &VideoEditorAudioTrackRole) -> f64 {
        match self.audio_mode {
            AudioMode::KeepOriginal => 1.0,
            AudioMode::Mute => 0.0,
            AudioMode::CustomVolume => self.volume_for_role(role),
        }
    }

    pub fn set_volume_for_role(&mut self, role: VideoEditorAudioTrackRole, volume: f64) {
        let clamped = Self::clamp_volume(volume);
        match role {
            VideoEditorAudioTrackRole::Mixed => self.audio_volume = clamped,
            VideoEditorAudioTrackRole::SystemAudio => self.system_audio_volume = clamped,
            VideoEditorAudioTrackRole::Microphone => self.microphone_audio_volume = clamped,
            VideoEditorAudioTrackRole::Additional(idx) => {
                self.additional_volumes.insert(idx, clamped);
            }
        }
    }

    pub fn export_size(&self, natural_size: Size) -> Size {
        if let Some(ratio) = self.dimension_preset.aspect_ratio() {
            return VideoEditorExportLayout::aspect_ratio_canvas_size(natural_size, ratio);
        }
        if let Some(scale) = self.dimension_preset.scale_factor() {
            return VideoEditorExportLayout::even_size(Size::new(
                natural_size.width * scale,
                natural_size.height * scale,
            ));
        }
        match self.dimension_preset {
            ExportDimensionPreset::Original => VideoEditorExportLayout::even_size(natural_size),
            ExportDimensionPreset::Custom => VideoEditorExportLayout::even_size(Size::new(
                f64::from(self.custom_width),
                f64::from(self.custom_height),
            )),
            _ => VideoEditorExportLayout::even_size(natural_size),
        }
    }

    pub fn video_content_rect(&self, natural_size: Size) -> Rect {
        VideoEditorExportLayout::aspect_fit_rect(natural_size, self.export_size(natural_size))
    }
}

// =============================================================================
// Undo / Redo Action Model
// =============================================================================

/// Reversible editor action stored in [`VideoEditorState`]'s 50-entry undo/redo stacks.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorAction {
    TrimStart {
        old: f64,
        new: f64,
    },
    TrimEnd {
        old: f64,
        new: f64,
    },
    AddZoom(ZoomSegment),
    RemoveZoom(ZoomSegment),
    UpdateZoom {
        old: ZoomSegment,
        new: ZoomSegment,
    },
    ReplaceZooms {
        old: Vec<ZoomSegment>,
        new: Vec<ZoomSegment>,
        old_motion_blur: Option<VideoEditorMotionBlurSettings>,
        new_motion_blur: Option<VideoEditorMotionBlurSettings>,
    },
    UpdateMotionBlur {
        old: VideoEditorMotionBlurSettings,
        new: VideoEditorMotionBlurSettings,
    },
    UpdateZoomTransitionDuration {
        old: f64,
        new: f64,
    },
    AddSpeed(SpeedSegment),
    RemoveSpeed(SpeedSegment),
    UpdateSpeed {
        old: SpeedSegment,
        new: SpeedSegment,
    },
    ToggleMute {
        old: bool,
        new: bool,
    },
    UpdateCanvasEffects {
        old: CanvasEffects,
        new: CanvasEffects,
    },
    AddClip {
        clip: TimelineClip,
        index: usize,
    },
    RemoveClip {
        clip: TimelineClip,
        index: usize,
    },
    UpdateClip {
        old: TimelineClip,
        new: TimelineClip,
    },
    MoveClip {
        id: Uuid,
        from_index: usize,
        to_index: usize,
    },
    SplitClip {
        original: TimelineClip,
        index: usize,
        first: TimelineClip,
        second: TimelineClip,
    },
    ReplaceClips {
        old: Vec<TimelineClip>,
        new: Vec<TimelineClip>,
    },
    UpdateExportSettings {
        old: ExportSettings,
        new: ExportSettings,
    },
    UpdateCursor {
        old: VideoEditorCursorSettings,
        new: VideoEditorCursorSettings,
    },
    UpdateCamera {
        old: VideoEditorCameraSettings,
        new: VideoEditorCameraSettings,
    },
    UpdateCaptions {
        old: VideoEditorCaptions,
        new: VideoEditorCaptions,
    },
    UpdateGifDimensions {
        old_width: u32,
        old_height: u32,
        new_width: u32,
        new_height: u32,
    },
    /// Crop change; GIFs also carry their output size, which follows the cropped frame.
    UpdateCrop {
        old: Option<Rect>,
        new: Option<Rect>,
        old_gif_size: (u32, u32),
        new_gif_size: (u32, u32),
    },
    Group(Vec<EditorAction>),
}

// =============================================================================
// Central VideoEditorState
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
struct BaselineSnapshot {
    clips: Vec<TimelineClip>,
    zoom_segments: Vec<ZoomSegment>,
    zoom_transition_duration: f64,
    speed_segments: Vec<SpeedSegment>,
    canvas_effects: CanvasEffects,
    export_settings: ExportSettings,
    is_muted: bool,
    cursor_settings: VideoEditorCursorSettings,
    camera_settings: VideoEditorCameraSettings,
    motion_blur_settings: VideoEditorMotionBlurSettings,
    captions: VideoEditorCaptions,
    gif_target_dimensions: (u32, u32),
    gif_trim: (f64, f64),
    crop: Option<Rect>,
}

/// Complete authoring state for the Snapshotty Video Editor.
#[derive(Debug, Clone)]
pub struct VideoEditorState {
    /// Visible media path opened by the user.
    pub source_path: PathBuf,
    /// Target path replaced on in-place Save.
    pub original_path: PathBuf,
    /// Unrendered master asset edited by the compositor (may be a multitrack audio sidecar,
    /// a Studio cursor-less sidecar, or a `VideoEditorSessionStore` private source snapshot).
    pub editing_source_path: PathBuf,
    pub snapshotty_paths: Option<SnapshottyPaths>,

    pub duration: f64,
    pub natural_size: Size,
    pub frame_rate: f64,
    pub source_file_size: u64,
    pub audio_track_roles: Vec<VideoEditorAudioTrackRole>,

    pub is_gif: bool,
    pub gif_frame_count: usize,
    pub gif_duration: f64,
    pub gif_target_dimensions: (u32, u32),
    gif_trim_start: f64,
    gif_trim_end: f64,

    pub playhead: f64,
    pub is_playing: bool,
    pub is_scrubbing: bool,
    pub timeline_viewport: TimelineViewport,

    pub clips: Vec<TimelineClip>,
    pub selected_clip_id: Option<Uuid>,

    pub zoom_segments: Vec<ZoomSegment>,
    pub selected_zoom_id: Option<Uuid>,
    pub zoom_transition_duration: f64,

    pub speed_segments: Vec<SpeedSegment>,
    pub selected_speed_id: Option<Uuid>,

    pub canvas_effects: CanvasEffects,
    pub export_settings: ExportSettings,
    pub is_muted: bool,
    /// Kept part of the picture in normalized full-frame coordinates; `None` keeps all of it.
    crop: Option<Rect>,

    pub recording_metadata: Option<RecordingMetadata>,
    pub cursor_settings: VideoEditorCursorSettings,
    pub camera_settings: VideoEditorCameraSettings,
    pub camera_source_path: Option<PathBuf>,
    pub motion_blur_settings: VideoEditorMotionBlurSettings,
    pub captions: VideoEditorCaptions,

    auto_focus_source_paths: HashMap<Uuid, Vec<AutoFocusCameraSample>>,
    mapped_auto_focus_paths: HashMap<Uuid, Vec<AutoFocusCameraSample>>,

    pub has_unsaved_changes: bool,
    baseline: BaselineSnapshot,

    undo_stack: Vec<EditorAction>,
    redo_stack: Vec<EditorAction>,
    undo_group_depth: usize,
    undo_group_buffer: Vec<EditorAction>,
    is_undoing_or_redoing: bool,
    clip_trim_original: Option<TimelineClip>,
}

impl VideoEditorState {
    pub const MAX_UNDO_STACK_SIZE: usize = 50;

    /// Opens a video or GIF file, automatically restoring any matching `VideoEditorSessionStore`
    /// recipe + private source snapshot and loading `RecordingMetadata` when `paths` is supplied.
    pub fn open(source_path: impl Into<PathBuf>, paths: Option<&SnapshottyPaths>) -> Result<Self> {
        let store = paths.map(VideoEditorSessionStore::for_paths);
        Self::open_with_session_store(source_path, store.as_ref(), paths)
    }

    pub fn open_with_session_store(
        source_path: impl Into<PathBuf>,
        session_store: Option<&VideoEditorSessionStore>,
        paths: Option<&SnapshottyPaths>,
    ) -> Result<Self> {
        let source_path = source_path.into();
        let restored_session = session_store.and_then(|s| s.load(&source_path));

        let metadata = restored_session
            .as_ref()
            .and_then(|s| s.recording_metadata.clone())
            .or_else(|| {
                paths.and_then(|p| RecordingMetadataStore::load(&source_path, p).ok().flatten())
            });

        let editing_source_path = restored_session
            .as_ref()
            .map(|s| s.source_snapshot_path.clone())
            .unwrap_or_else(|| {
                Self::resolve_editor_asset_path(&source_path, metadata.as_ref(), paths)
            });

        let mut probe = MediaProbeInfo::probe(&editing_source_path)?;
        // File size estimate scales against the user-facing source file size when present
        if let Ok(src_meta) = std::fs::metadata(&source_path) {
            probe.file_size_bytes = src_meta.len();
        }

        let mut state = Self::from_probe_internal(
            source_path,
            editing_source_path,
            probe,
            metadata,
            paths.cloned(),
        );

        if let Some(session) = restored_session {
            state.apply_restored_session(session);
        }

        Ok(state)
    }

    /// Constructs a `VideoEditorState` directly from probed parameters (ideal for fast unit tests).
    pub fn from_probe(
        source_path: PathBuf,
        probe: MediaProbeInfo,
        recording_metadata: Option<RecordingMetadata>,
    ) -> Self {
        let editing = source_path.clone();
        Self::from_probe_internal(source_path, editing, probe, recording_metadata, None)
    }

    fn from_probe_internal(
        source_path: PathBuf,
        editing_source_path: PathBuf,
        probe: MediaProbeInfo,
        recording_metadata: Option<RecordingMetadata>,
        snapshotty_paths: Option<SnapshottyPaths>,
    ) -> Self {
        let audio_track_roles = VideoEditorAudioTrackRole::roles_from_metadata(
            &probe.audio_track_ids,
            recording_metadata.as_ref(),
        );
        let seed_clip = TimelineClip::primary(probe.duration_seconds);
        let seed_id = seed_clip.id;
        let clips = if probe.is_gif {
            Vec::new()
        } else {
            vec![seed_clip]
        };

        let camera_settings = recording_metadata
            .as_ref()
            .and_then(|m| m.camera_source.as_ref())
            .map_or_else(
                VideoEditorCameraSettings::default,
                VideoEditorCameraSettings::from_recorded,
            );

        let camera_source_path = recording_metadata
            .as_ref()
            .and_then(|m| m.camera_source.as_ref())
            .and_then(|cam| {
                snapshotty_paths.as_ref().and_then(|paths| {
                    RecordingMetadataStore::sidecar_path(
                        &cam.file_name,
                        RecordingSidecarKind::Camera,
                        paths,
                    )
                })
            })
            .filter(|p| p.is_file());

        let gif_dims = (
            probe.natural_size.width.round().max(1.0) as u32,
            probe.natural_size.height.round().max(1.0) as u32,
        );

        let canvas_effects = CanvasEffects::default();
        let export_settings = ExportSettings::default();
        let cursor_settings = VideoEditorCursorSettings::default();
        let motion_blur_settings = VideoEditorMotionBlurSettings::default();
        let captions = VideoEditorCaptions::default();
        let zoom_transition_duration = ZoomCalculator::DEFAULT_TRANSITION_DURATION;

        let baseline = BaselineSnapshot {
            clips: clips.clone(),
            zoom_segments: Vec::new(),
            zoom_transition_duration,
            speed_segments: Vec::new(),
            canvas_effects: canvas_effects.clone(),
            export_settings: export_settings.clone(),
            is_muted: false,
            cursor_settings: cursor_settings.clone(),
            camera_settings: camera_settings.clone(),
            motion_blur_settings,
            captions: captions.clone(),
            gif_target_dimensions: gif_dims,
            gif_trim: (0.0, probe.duration_seconds),
            crop: None,
        };

        let mut viewport = TimelineViewport::default();
        viewport.set_geometry(800.0, probe.duration_seconds);

        Self {
            original_path: source_path.clone(),
            source_path,
            editing_source_path,
            snapshotty_paths,
            duration: probe.duration_seconds,
            natural_size: probe.natural_size,
            frame_rate: probe.frame_rate,
            source_file_size: probe.file_size_bytes,
            audio_track_roles,
            is_gif: probe.is_gif,
            gif_frame_count: probe.gif_frame_count,
            gif_duration: if probe.is_gif {
                probe.duration_seconds
            } else {
                0.0
            },
            gif_target_dimensions: gif_dims,
            gif_trim_start: 0.0,
            gif_trim_end: probe.duration_seconds,
            playhead: 0.0,
            is_playing: false,
            is_scrubbing: false,
            timeline_viewport: viewport,
            clips,
            selected_clip_id: (!probe.is_gif).then_some(seed_id),
            zoom_segments: Vec::new(),
            selected_zoom_id: None,
            zoom_transition_duration,
            speed_segments: Vec::new(),
            selected_speed_id: None,
            canvas_effects,
            export_settings,
            is_muted: false,
            crop: None,
            recording_metadata,
            cursor_settings,
            camera_settings,
            camera_source_path,
            motion_blur_settings,
            captions,
            auto_focus_source_paths: HashMap::new(),
            mapped_auto_focus_paths: HashMap::new(),
            has_unsaved_changes: false,
            baseline,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            undo_group_depth: 0,
            undo_group_buffer: Vec::new(),
            is_undoing_or_redoing: false,
            clip_trim_original: None,
        }
    }

    pub fn resolve_editor_asset_path(
        source_path: &Path,
        metadata: Option<&RecordingMetadata>,
        paths: Option<&SnapshottyPaths>,
    ) -> PathBuf {
        if let Some(meta) = metadata {
            if let Some(audio_src) = &meta.audio_source_file
                && audio_src.is_file()
            {
                return audio_src.clone();
            }
            if let (Some(studio_name), Some(p)) = (&meta.studio_source_file_name, paths)
                && let Some(studio_path) = RecordingMetadataStore::sidecar_path(
                    studio_name,
                    RecordingSidecarKind::StudioSource,
                    p,
                )
                && studio_path.is_file()
            {
                return studio_path;
            }
        }
        source_path.to_path_buf()
    }

    pub fn apply_restored_session(&mut self, session: VideoEditorSessionData) -> bool {
        if !self.is_gif {
            if session.clips.is_empty() || !session.clips.iter().all(|c| self.is_restorable_clip(c))
            {
                return false;
            }
            self.clips = session.clips;
            let struct_dur = self.timeline_duration();
            self.zoom_segments = session
                .zoom_segments
                .into_iter()
                .filter(|z| {
                    z.start_time.is_finite() && z.duration.is_finite() && z.start_time < struct_dur
                })
                .map(|z| z.clamped_to(struct_dur))
                .collect();
            self.speed_segments = session
                .speed_segments
                .into_iter()
                .filter(|s| {
                    s.start_time.is_finite() && s.duration.is_finite() && s.start_time < struct_dur
                })
                .map(|s| s.clamped_to(struct_dur))
                .collect();
            self.selected_clip_id = self.clips.first().map(|c| c.id);
        } else {
            self.zoom_segments.clear();
            self.speed_segments.clear();
        }

        self.editing_source_path = session.source_snapshot_path;
        if session.recording_metadata.is_some() {
            self.recording_metadata = session.recording_metadata;
        }
        self.zoom_transition_duration =
            ZoomCalculator::clamp_transition_duration(session.zoom_transition_duration);
        self.canvas_effects = session.canvas_effects;
        self.export_settings = session.export_settings;
        self.is_muted = session.is_muted;
        if let Some(cursor) = session.cursor_settings {
            self.cursor_settings = cursor;
        }
        if let Some(camera) = session.camera_settings {
            self.camera_settings = camera;
        }
        if let Some(captions) = session.captions {
            self.captions = captions;
        }
        if let Some(blur) = session.motion_blur_settings {
            self.motion_blur_settings = blur;
        }
        self.crop = session
            .crop
            .and_then(|c| VideoCrop::normalized(c, self.natural_size));
        if self.is_gif {
            let sz = self.export_settings.export_size(self.content_size());
            self.gif_target_dimensions = (sz.width.round() as u32, sz.height.round() as u32);
            if let Some((start, end)) = session.gif_trim
                && start.is_finite()
                && end.is_finite()
            {
                let start = start.clamp(0.0, self.duration);
                let end = end.clamp(0.0, self.duration);
                if end - start >= Self::MIN_GIF_TRIM_DURATION - 1e-6 {
                    self.gif_trim_start = start;
                    self.gif_trim_end = end;
                }
            }
        }

        self.rebuild_auto_focus_paths();
        self.sync_viewport_duration();
        self.mark_as_saved();
        true
    }

    fn is_restorable_clip(&self, clip: &TimelineClip) -> bool {
        let vals = [
            clip.source_duration,
            clip.source_start,
            clip.source_end,
            clip.slot_start,
            clip.slot_end,
        ];
        if !vals.iter().all(|v| v.is_finite())
            || clip.source_duration <= 0.0
            || clip.source_start < 0.0
            || clip.source_start >= clip.source_end
            || clip.slot_start < 0.0
            || clip.slot_start >= clip.slot_end
            || clip.duration() < TimelineClip::MIN_DURATION - 0.0001
            || clip.slot_duration() < TimelineClip::MIN_DURATION - 0.0001
        {
            return false;
        }
        match &clip.source {
            ClipSource::Primary => (clip.source_duration - self.duration).abs() <= 0.1,
            ClipSource::File(p) => p.is_file(),
        }
    }

    // -------------------------------------------------------------------------
    // Timeline Queries & Playhead
    // -------------------------------------------------------------------------

    pub fn placements(&self) -> Vec<TimelinePlacement> {
        TimelineSequence::layout(&self.clips)
    }

    pub fn playable_placements(&self) -> Vec<TimelinePlacement> {
        TimelineSequence::playable_layout(&self.clips)
    }

    pub fn timeline_duration(&self) -> f64 {
        if self.is_gif {
            self.duration
        } else {
            TimelineSequence::duration(&self.clips)
        }
    }

    pub fn playable_duration(&self) -> f64 {
        if self.is_gif {
            (self.gif_trim_end - self.gif_trim_start).max(0.0)
        } else {
            TimelineSequence::playable_duration(&self.clips)
        }
    }

    pub fn sequence_map(&self) -> TimelineSequenceMap {
        TimelineSequenceMap::new(&self.clips, &self.speed_segments)
    }

    pub fn output_duration(&self) -> f64 {
        if self.is_gif {
            self.playable_duration()
        } else {
            self.sequence_map().output_duration
        }
    }

    pub fn has_inserted_clips(&self) -> bool {
        self.clips.iter().any(|c| !c.is_primary())
    }

    pub fn has_speed_segments(&self) -> bool {
        self.speed_segments
            .iter()
            .any(|s| s.is_enabled && (s.rate - 1.0).abs() > 1e-6)
    }

    pub fn has_editable_cursor(&self) -> bool {
        self.recording_metadata
            .as_ref()
            .is_some_and(|m| m.cursor_capture.is_some() && !m.is_cursor_baked)
    }

    pub fn has_editable_camera(&self) -> bool {
        self.camera_source_path.is_some()
            && self
                .recording_metadata
                .as_ref()
                .is_some_and(|m| m.camera_source.is_some())
    }

    pub fn has_mouse_tracking_data(&self) -> bool {
        self.recording_metadata
            .as_ref()
            .is_some_and(|m| !m.mouse_samples.is_empty())
    }

    pub fn seek(&mut self, timeline_time: f64) {
        if self.is_gif {
            self.playhead = timeline_time.clamp(0.0, self.duration);
            return;
        }
        let placements = self.placements();
        self.playhead = TimelineSequence::normalized_timeline_time(timeline_time, &placements);
    }

    pub fn source_context_at(&self, timeline_time: f64) -> Option<(TimelineClip, f64)> {
        let placements = self.placements();
        let active = TimelineSequence::active_placement_at(timeline_time, &placements)?;
        Some((active.clip.clone(), active.source_time_at(timeline_time)))
    }

    // -------------------------------------------------------------------------
    // Playback clock (structural timeline <-> exported output time)
    // -------------------------------------------------------------------------

    /// Converts a structural timeline time to the exported output clock: trimmed-out footage is skipped
    /// and speed segments are applied. Times over trimmed-out footage resolve to the next active frame.
    pub fn output_time_at(&self, timeline_time: f64) -> f64 {
        if self.is_gif {
            return (timeline_time - self.gif_trim_start).clamp(0.0, self.playable_duration());
        }
        let placements = self.placements();
        let t = TimelineSequence::normalized_timeline_time(timeline_time, &placements);
        let Some(structural) = TimelineSequence::active_placement_at(t, &placements) else {
            return 0.0;
        };
        let source = structural.source_time_at(t);
        let playable = self.playable_placements();
        let Some(p) = playable.iter().find(|p| p.clip.id == structural.clip.id) else {
            return 0.0;
        };
        let seq = p.start + (source - p.clip.source_start).clamp(0.0, p.duration());
        self.sequence_map().to_output(seq)
    }

    /// Inverse of [`Self::output_time_at`]: the structural timeline time shown at `output_time`.
    pub fn timeline_time_at_output(&self, output_time: f64) -> f64 {
        if self.is_gif {
            return (self.gif_trim_start + output_time.max(0.0)).min(self.gif_trim_end);
        }
        let seq = self.sequence_map().to_sequence(output_time.max(0.0));
        let playable = self.playable_placements();
        let Some(p) = TimelineSequence::placement_at(seq, &playable) else {
            return 0.0;
        };
        let source = p.source_time_at(seq);
        let structural = self.placements();
        structural
            .iter()
            .find(|sp| sp.clip.id == p.clip.id)
            .map_or(0.0, |sp| sp.sequence_time_at_source(source))
    }

    /// Constant frame rate for rendered exports and frame stepping. Screen recordings are
    /// variable-frame-rate (frames are only written when the screen changes), so their low *average*
    /// rate must never become the output rate.
    pub fn output_frame_rate(&self) -> f64 {
        if self.frame_rate.is_finite() && self.frame_rate >= 23.0 {
            self.frame_rate.min(120.0)
        } else {
            30.0
        }
    }

    /// Playback speed multiplier in effect at structural `timeline_time` (1.0 outside speed segments).
    pub fn playback_rate_at(&self, timeline_time: f64) -> f64 {
        if self.is_gif {
            return 1.0;
        }
        let map = self.sequence_map();
        map.rate_at_sequence(map.to_sequence(self.output_time_at(timeline_time)))
    }

    // -------------------------------------------------------------------------
    // GIF trim
    // -------------------------------------------------------------------------

    /// Shortest GIF that trimming may leave.
    pub const MIN_GIF_TRIM_DURATION: f64 = 0.1;

    /// Active GIF range `(start, end)` in seconds.
    pub fn gif_trim(&self) -> (f64, f64) {
        (self.gif_trim_start, self.gif_trim_end)
    }

    /// Moves the GIF in and/or out point (clamped so at least
    /// [`Self::MIN_GIF_TRIM_DURATION`] remains). Returns `true` when anything changed.
    pub fn set_gif_trim(&mut self, start: Option<f64>, end: Option<f64>) -> bool {
        if !self.is_gif {
            return false;
        }
        let mut changed = false;
        if let Some(start) = start.filter(|v| v.is_finite()) {
            let new = start.clamp(
                0.0,
                (self.gif_trim_end - Self::MIN_GIF_TRIM_DURATION).max(0.0),
            );
            if (new - self.gif_trim_start).abs() > 1e-6 {
                let old = std::mem::replace(&mut self.gif_trim_start, new);
                self.record_action(EditorAction::TrimStart { old, new });
                changed = true;
            }
        }
        if let Some(end) = end.filter(|v| v.is_finite()) {
            let new = end.clamp(
                (self.gif_trim_start + Self::MIN_GIF_TRIM_DURATION).min(self.duration),
                self.duration,
            );
            if (new - self.gif_trim_end).abs() > 1e-6 {
                let old = std::mem::replace(&mut self.gif_trim_end, new);
                self.record_action(EditorAction::TrimEnd { old, new });
                changed = true;
            }
        }
        if changed {
            self.playhead = self.playhead.clamp(self.gif_trim_start, self.gif_trim_end);
            self.refresh_unsaved_changes();
        }
        changed
    }

    // -------------------------------------------------------------------------
    // Clip Sequence Mutators (Split, Delete, Move, Trim, Insert, Cut Range)
    // -------------------------------------------------------------------------

    /// Splits the clip under `self.playhead` into two clips at that timestamp.
    pub fn split_at_playhead(&mut self) -> Option<(Uuid, Uuid)> {
        let res = self.split_clip_at(self.playhead)?;
        self.selected_clip_id = Some(res.1);
        Some(res)
    }

    /// Splits the active clip at structural `timeline_time` (both halves must be `>= 0.1s`).
    pub fn split_clip_at(&mut self, timeline_time: f64) -> Option<(Uuid, Uuid)> {
        if self.is_gif {
            return None;
        }
        let placements = self.placements();
        let placement = TimelineSequence::active_placement_at(timeline_time, &placements)?;
        let original = &placement.clip;
        let cut_point = placement.source_time_at(timeline_time);

        if cut_point - original.source_start < TimelineClip::MIN_DURATION
            || original.source_end - cut_point < TimelineClip::MIN_DURATION
        {
            return None;
        }

        let first = TimelineClip::new(
            original.source.clone(),
            original.source_duration,
            original.source_start,
            Some(cut_point),
            Some(original.slot_start),
            Some(cut_point),
        );
        let second = TimelineClip::new(
            original.source.clone(),
            original.source_duration,
            cut_point,
            Some(original.source_end),
            Some(cut_point),
            Some(original.slot_end),
        );
        let first_id = first.id;
        let second_id = second.id;
        let orig_clone = original.clone();
        let idx = placement.index;

        self.clips
            .splice(idx..=idx, [first.clone(), second.clone()]);
        if self.selected_clip_id == Some(orig_clone.id) {
            self.selected_clip_id = Some(second_id);
        }
        self.on_clips_mutated();
        self.record_action(EditorAction::SplitClip {
            original: orig_clone,
            index: idx,
            first,
            second,
        });
        Some((first_id, second_id))
    }

    /// Removes clip `id` and ripples subsequent clips left; refuses to leave the timeline empty.
    pub fn delete_clip(&mut self, id: Uuid) -> bool {
        if self.is_gif || self.clips.len() <= 1 {
            return false;
        }
        let Some(index) = self.clips.iter().position(|c| c.id == id) else {
            return false;
        };
        let gap_start = self
            .placements()
            .into_iter()
            .find(|p| p.clip.id == id)
            .map_or(0.0, |p| p.start);

        let removed = self.clips.remove(index);
        self.selected_clip_id = self
            .clips
            .get(index)
            .or_else(|| self.clips.last())
            .map(|c| c.id);
        self.on_clips_mutated();
        self.seek(gap_start.min(self.timeline_duration()));
        self.record_action(EditorAction::RemoveClip {
            clip: removed,
            index,
        });
        true
    }

    pub fn delete_selected_clip(&mut self) -> bool {
        let target_id = self
            .selected_clip_id
            .or_else(|| self.source_context_at(self.playhead).map(|(c, _)| c.id));
        let Some(id) = target_id else {
            return false;
        };
        self.delete_clip(id)
    }

    /// Reorders clip `id` to `to_index`, closing any gap.
    pub fn move_clip(&mut self, id: Uuid, to_index: usize) -> bool {
        if self.is_gif || self.clips.is_empty() {
            return false;
        }
        let Some(from_index) = self.clips.iter().position(|c| c.id == id) else {
            return false;
        };
        let target = to_index.min(self.clips.len() - 1);
        if target == from_index {
            return false;
        }
        let clip = self.clips.remove(from_index);
        self.clips.insert(target, clip);
        self.on_clips_mutated();
        self.record_action(EditorAction::MoveClip {
            id,
            from_index,
            to_index: target,
        });
        true
    }

    pub fn begin_clip_trim(&mut self, id: Uuid) {
        self.clip_trim_original = self.clips.iter().find(|c| c.id == id).cloned();
    }

    pub fn end_clip_trim(&mut self) {
        let Some(old) = self.clip_trim_original.take() else {
            return;
        };
        if let Some(new) = self.clips.iter().find(|c| c.id == old.id).cloned()
            && new != old
        {
            self.record_action(EditorAction::UpdateClip { old, new });
        }
    }

    /// Non-destructively adjusts `source_start` and/or `source_end` inside the clip's fixed slot.
    pub fn trim_clip(
        &mut self,
        id: Uuid,
        source_start: Option<f64>,
        source_end: Option<f64>,
    ) -> bool {
        if self.is_gif || (source_start.is_none() && source_end.is_none()) {
            return false;
        }
        let Some(index) = self.clips.iter().position(|c| c.id == id) else {
            return false;
        };
        let old = self.clips[index].clone();
        let new = old.trimmed(source_start, source_end);
        if new == old {
            return false;
        }
        self.clips[index] = new.clone();
        self.on_clips_mutated();
        if self.clip_trim_original.is_none() {
            self.record_action(EditorAction::UpdateClip { old, new });
        }
        true
    }

    pub fn insertion_index_at_playhead(&self) -> usize {
        let placements = self.placements();
        let Some(p) = TimelineSequence::placement_at(self.playhead, &placements) else {
            return self.clips.len();
        };
        if (self.playhead - p.start).abs() < 0.01 {
            p.index
        } else {
            p.index + 1
        }
    }

    /// Probes `file_path` and inserts it into the clip sequence.
    pub fn insert_clip(
        &mut self,
        file_path: impl Into<PathBuf>,
        at_index: Option<usize>,
    ) -> Result<Uuid> {
        if self.is_gif {
            anyhow::bail!("cannot insert video clips in GIF mode");
        }
        let path = file_path.into();
        let probe = MediaProbeInfo::probe(&path)?;
        self.insert_clip_with_duration(path, probe.duration_seconds, at_index)
            .context("inserted clip is shorter than minimum clip duration")
    }

    pub fn insert_clip_with_duration(
        &mut self,
        file_path: PathBuf,
        duration: f64,
        at_index: Option<usize>,
    ) -> Option<Uuid> {
        if self.is_gif || !duration.is_finite() || duration < TimelineClip::MIN_DURATION {
            return None;
        }
        let clip = TimelineClip::from_file(file_path, duration);
        let id = clip.id;
        let target = at_index
            .unwrap_or_else(|| self.insertion_index_at_playhead())
            .min(self.clips.len());
        self.clips.insert(target, clip.clone());
        self.selected_clip_id = Some(id);
        self.on_clips_mutated();
        self.record_action(EditorAction::AddClip {
            clip,
            index: target,
        });
        Some(id)
    }

    /// Cuts `range` from the structural timeline, rippling subsequent clips left.
    /// When `shift_effects` is `true`, zoom and speed segments shift/shrink with the cut
    /// in a single grouped undo step.
    pub fn cut_range(
        &mut self,
        range: impl Into<TimeRange>,
        shift_effects: bool,
    ) -> Option<Vec<TimeRange>> {
        if self.is_gif {
            return None;
        }
        let range = range.into();
        let cut_res = TimelineCut::cut(&self.clips, range)?;
        if cut_res.removed.is_empty() {
            return None;
        }

        self.begin_undo_group();

        let old_clips = self.clips.clone();
        self.clips = cut_res.clips;
        if let Some(sel) = self.selected_clip_id
            && !self.clips.iter().any(|c| c.id == sel)
        {
            self.selected_clip_id = self.clips.first().map(|c| c.id);
        }
        self.record_action(EditorAction::ReplaceClips {
            old: old_clips,
            new: self.clips.clone(),
        });

        let new_struct_dur = self.timeline_duration();
        if shift_effects {
            let old_zooms = self.zoom_segments.clone();
            let shifted_zooms: Vec<ZoomSegment> = old_zooms
                .iter()
                .filter_map(|z| {
                    let r = TimelineCut::shifted_range(
                        z.start_time,
                        z.end_time(),
                        &cut_res.removed,
                        ZoomSegment::MIN_DURATION,
                    )?;
                    let mut copy = z.clone();
                    copy.start_time = r.start;
                    copy.duration = r
                        .duration()
                        .clamp(ZoomSegment::MIN_DURATION, ZoomSegment::MAX_DURATION);
                    Some(copy.clamped_to(new_struct_dur))
                })
                .collect();
            if shifted_zooms != old_zooms {
                self.zoom_segments = shifted_zooms.clone();
                self.record_action(EditorAction::ReplaceZooms {
                    old: old_zooms,
                    new: shifted_zooms,
                    old_motion_blur: None,
                    new_motion_blur: None,
                });
            }

            let existing_speeds = self.speed_segments.clone();
            for old_s in existing_speeds {
                if let Some(r) = TimelineCut::shifted_range(
                    old_s.start_time,
                    old_s.end_time(),
                    &cut_res.removed,
                    SpeedSegment::MIN_DURATION,
                ) {
                    let mut updated = old_s.clone();
                    updated.start_time = r.start;
                    updated.duration = r.duration().max(SpeedSegment::MIN_DURATION);
                    updated = updated.clamped_to(new_struct_dur);
                    if updated != old_s
                        && let Some(slot) =
                            self.speed_segments.iter_mut().find(|s| s.id == old_s.id)
                    {
                        *slot = updated.clone();
                        self.record_action(EditorAction::UpdateSpeed {
                            old: old_s,
                            new: updated,
                        });
                    }
                } else {
                    self.speed_segments.retain(|s| s.id != old_s.id);
                    self.record_action(EditorAction::RemoveSpeed(old_s));
                }
            }
        }

        self.on_clips_mutated();
        self.seek(range.start.min(new_struct_dur));
        self.end_undo_group();
        Some(cut_res.removed)
    }

    // -------------------------------------------------------------------------
    // Zoom Mutators & Camera Lookup
    // -------------------------------------------------------------------------

    pub fn add_zoom(&mut self, at_time: f64) -> Option<Uuid> {
        if self.is_gif {
            return None;
        }
        let dur = self.timeline_duration();
        if dur < ZoomSegment::MIN_DURATION {
            return None;
        }
        let over_primary = self
            .source_context_at(at_time)
            .is_some_and(|(clip, _)| clip.is_primary());
        let zoom_type = if self.has_mouse_tracking_data() && over_primary {
            ZoomType::Auto
        } else {
            ZoomType::Manual
        };
        let seg = ZoomSegment::centered(
            at_time,
            ZoomSegment::DEFAULT_DURATION,
            ZoomSegment::DEFAULT_ZOOM_LEVEL,
            Point::new(0.5, 0.5),
            zoom_type,
        )
        .clamped_to(dur);
        Some(self.add_zoom_segment(seg))
    }

    pub fn add_zoom_segment(&mut self, segment: ZoomSegment) -> Uuid {
        let clamped = segment.clamped_to(self.timeline_duration().max(ZoomSegment::MIN_DURATION));
        let id = clamped.id;
        self.zoom_segments.push(clamped.clone());
        self.selected_zoom_id = Some(id);
        self.rebuild_auto_focus_paths();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::AddZoom(clamped));
        id
    }

    /// Where recording (source) time `source` is on the structural timeline, with the seconds that
    /// remain in its clip. `None` when that part of the recording was cut away.
    pub fn timeline_position_of_source(&self, source: f64) -> Option<(f64, f64)> {
        TimelineSequence::layout(&self.clips)
            .into_iter()
            .filter(|p| p.clip.is_primary())
            .find(|p| source >= p.source_axis_start && source < p.source_axis_end)
            .map(|p| {
                let start = p.start + (source - p.source_axis_start);
                (start, p.end - start)
            })
    }

    /// Adds a follow-the-cursor zoom for each moment of the recording worth zooming into (clicks and
    /// pauses). Moments on parts that were cut away are skipped and zooms never run past the end of
    /// their clip. Returns how many zooms were added; they are one undo step.
    pub fn add_smart_zoom_segments(
        &mut self,
        moments: &[crate::smart_zoom::SmartZoomMoment],
    ) -> usize {
        if self.is_gif {
            return 0;
        }
        let mut planned = Vec::new();
        for m in moments {
            // The lead-in may fall in a cut; start where the recording continues.
            let Some((start, room)) = self
                .timeline_position_of_source(m.start)
                .or_else(|| self.timeline_position_of_source(m.start + 0.3))
            else {
                continue;
            };
            let duration = m.duration.min(room);
            if duration < ZoomSegment::MIN_DURATION {
                continue;
            }
            planned.push(ZoomSegment::new(
                start,
                duration,
                ZoomSegment::DEFAULT_ZOOM_LEVEL,
                m.center,
                ZoomType::Auto,
            ));
        }
        if planned.is_empty() {
            return 0;
        }
        self.begin_undo_group();
        let count = planned.len();
        for seg in planned {
            self.add_zoom_segment(seg);
        }
        self.end_undo_group();
        count
    }

    pub fn remove_zoom(&mut self, id: Uuid) -> bool {
        let Some(pos) = self.zoom_segments.iter().position(|z| z.id == id) else {
            return false;
        };
        let removed = self.zoom_segments.remove(pos);
        if self.selected_zoom_id == Some(id) {
            self.selected_zoom_id = None;
        }
        self.rebuild_auto_focus_paths();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::RemoveZoom(removed));
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_zoom(
        &mut self,
        id: Uuid,
        start_time: Option<f64>,
        duration: Option<f64>,
        zoom_level: Option<f64>,
        zoom_center: Option<Point>,
        zoom_type: Option<ZoomType>,
        follow_speed: Option<f64>,
        focus_margin: Option<f64>,
        is_enabled: Option<bool>,
    ) -> bool {
        let timeline_dur = self.timeline_duration();
        let Some(pos) = self.zoom_segments.iter().position(|z| z.id == id) else {
            return false;
        };
        let old = self.zoom_segments[pos].clone();
        let mut new = old.clone();

        if let Some(st) = start_time {
            new.start_time = st.clamp(0.0, (timeline_dur - ZoomSegment::MIN_DURATION).max(0.0));
        }
        if let Some(d) = duration {
            new.duration = d
                .clamp(ZoomSegment::MIN_DURATION, ZoomSegment::MAX_DURATION)
                .min((timeline_dur - new.start_time).max(ZoomSegment::MIN_DURATION));
        }
        if let Some(zl) = zoom_level {
            let clamped_zl = zl.clamp(ZoomSegment::MIN_ZOOM_LEVEL, ZoomSegment::MAX_ZOOM_LEVEL);
            new.zoom_level = clamped_zl;
            new.auto_focus_settings.zoom_level = clamped_zl;
        }
        if let Some(zc) = zoom_center {
            new.zoom_center = zc.clamped_unit();
        }
        if let Some(zt) = zoom_type {
            if zt == ZoomType::Auto && !self.has_mouse_tracking_data() {
                return false;
            }
            new.zoom_type = zt;
            new.auto_focus_settings.is_enabled = zt == ZoomType::Auto;
        }
        if let Some(fs) = follow_speed {
            new.auto_focus_settings.follow_speed = AutoFocusSettingsCompat::clamp_speed(fs);
            new.smart_keyframes = None;
        }
        if let Some(fm) = focus_margin {
            new.auto_focus_settings.focus_margin = AutoFocusSettingsCompat::clamp_margin(fm);
            new.smart_keyframes = None;
        }
        if let Some(en) = is_enabled {
            new.is_enabled = en;
        }

        if new == old {
            return false;
        }
        self.zoom_segments[pos] = new.clone();
        self.rebuild_auto_focus_paths();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateZoom { old, new });
        true
    }

    pub fn set_zoom_transition_duration(&mut self, duration: f64) -> bool {
        let clamped = ZoomCalculator::clamp_transition_duration(duration);
        if (clamped - self.zoom_transition_duration).abs() <= 0.0001 {
            return false;
        }
        let old = self.zoom_transition_duration;
        self.zoom_transition_duration = clamped;
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateZoomTransitionDuration { old, new: clamped });
        true
    }

    pub fn camera_state_at(&self, timeline_time: f64) -> VideoEditorCameraState {
        VideoEditorAutoFocusEngine::resolved_camera_state(
            timeline_time,
            &self.framed_zoom_segments(),
            &self.mapped_auto_focus_paths,
            self.zoom_transition_duration,
        )
    }

    /// Follow-mouse camera path in source time, expressed in the cropped frame.
    pub fn auto_focus_source_path(&self, zoom_id: Uuid) -> &[AutoFocusCameraSample] {
        self.auto_focus_source_paths
            .get(&zoom_id)
            .map_or(&[], Vec::as_slice)
    }

    // -------------------------------------------------------------------------
    // Speed Mutators (Non-Overlapping Validation)
    // -------------------------------------------------------------------------

    pub fn add_speed(&mut self, at_time: f64) -> Option<Uuid> {
        let half = SpeedSegment::DEFAULT_DURATION * 0.5;
        self.add_speed_range(
            TimeRange::new(at_time - half, at_time + half),
            SpeedSegment::DEFAULT_RATE,
        )
    }

    pub fn add_speed_range(&mut self, range: impl Into<TimeRange>, rate: f64) -> Option<Uuid> {
        if self.is_gif {
            return None;
        }
        let resolved = self.clamped_speed_range(range.into(), None)?;
        let seg = SpeedSegment::new(resolved.start, resolved.duration(), rate);
        let id = seg.id;
        self.speed_segments.push(seg.clone());
        self.selected_speed_id = Some(id);
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::AddSpeed(seg));
        Some(id)
    }

    pub fn remove_speed(&mut self, id: Uuid) -> bool {
        let Some(pos) = self.speed_segments.iter().position(|s| s.id == id) else {
            return false;
        };
        let removed = self.speed_segments.remove(pos);
        if self.selected_speed_id == Some(id) {
            self.selected_speed_id = None;
        }
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::RemoveSpeed(removed));
        true
    }

    pub fn update_speed(
        &mut self,
        id: Uuid,
        rate: Option<f64>,
        start_time: Option<f64>,
        duration: Option<f64>,
    ) -> bool {
        let Some(pos) = self.speed_segments.iter().position(|s| s.id == id) else {
            return false;
        };
        let old = self.speed_segments[pos].clone();
        let mut new = old.clone();

        if let Some(r) = rate {
            new.rate = SpeedSegment::clamp_rate(r);
        }
        if start_time.is_some() || duration.is_some() {
            let req_start = start_time.unwrap_or(old.start_time);
            let req_dur = duration.unwrap_or(old.duration).max(0.0);
            let Some(resolved) =
                self.clamped_speed_range(TimeRange::new(req_start, req_start + req_dur), Some(id))
            else {
                return false;
            };
            new.start_time = resolved.start;
            new.duration = resolved.duration();
        }

        if new == old {
            return false;
        }
        self.speed_segments[pos] = new.clone();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateSpeed { old, new });
        true
    }

    pub fn toggle_speed_enabled(&mut self, id: Uuid) -> bool {
        let Some(pos) = self.speed_segments.iter().position(|s| s.id == id) else {
            return false;
        };
        let old = self.speed_segments[pos].clone();
        if !old.is_enabled {
            // Re-enabling must also satisfy non-overlapping constraint!
            let overlaps_enabled = self
                .speed_segments
                .iter()
                .any(|other| other.id != id && other.is_enabled && other.overlaps(&old));
            if overlaps_enabled {
                return false;
            }
        }
        let mut new = old.clone();
        new.is_enabled = !new.is_enabled;
        self.speed_segments[pos] = new.clone();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateSpeed { old, new });
        true
    }

    /// Validates that no two enabled speed segments overlap.
    pub fn speeds_are_non_overlapping(&self) -> bool {
        let mut enabled: Vec<&SpeedSegment> = self
            .speed_segments
            .iter()
            .filter(|s| s.is_enabled)
            .collect();
        enabled.sort_by(|a, b| a.start_time.total_cmp(&b.start_time));
        enabled
            .windows(2)
            .all(|pair| pair[0].end_time() <= pair[1].start_time + 1e-6)
    }

    fn clamped_speed_range(
        &self,
        range: TimeRange,
        excluding_id: Option<Uuid>,
    ) -> Option<TimeRange> {
        let upper = self.timeline_duration();
        if upper < SpeedSegment::MIN_DURATION {
            return None;
        }
        let mut start = range.start.max(0.0);
        let mut end = range.end.min(upper);
        let desired_mid = (start + end) * 0.5;

        for other in &self.speed_segments {
            if Some(other.id) == excluding_id || !other.is_enabled {
                continue;
            }
            let o_start = other.start_time.max(0.0);
            let o_end = other.end_time().min(upper);
            if o_end <= o_start {
                continue;
            }
            if o_end <= desired_mid {
                start = start.max(o_end);
            } else if o_start >= desired_mid {
                end = end.min(o_start);
            } else {
                return None;
            }
        }

        if end - start >= SpeedSegment::MIN_DURATION {
            Some(TimeRange::new(start, end))
        } else {
            None
        }
    }

    // -------------------------------------------------------------------------
    // Background / CanvasEffects, Studio, Export, and GIF Settings
    // -------------------------------------------------------------------------

    pub fn set_canvas_effects(&mut self, effects: CanvasEffects) {
        if self.canvas_effects == effects {
            return;
        }
        let old = std::mem::replace(&mut self.canvas_effects, effects.clone());
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateCanvasEffects { old, new: effects });
    }

    pub fn set_export_settings(&mut self, settings: ExportSettings) {
        if self.export_settings == settings {
            return;
        }
        let old = std::mem::replace(&mut self.export_settings, settings.clone());
        self.is_muted = self.export_settings.audio_mode == AudioMode::Mute;
        if self.is_gif {
            let sz = self.export_settings.export_size(self.content_size());
            self.gif_target_dimensions = (sz.width.round() as u32, sz.height.round() as u32);
        }
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateExportSettings { old, new: settings });
    }

    pub fn toggle_mute(&mut self) {
        let old = self.is_muted;
        let new = !old;
        self.is_muted = new;
        self.export_settings.audio_mode = if new {
            AudioMode::Mute
        } else {
            AudioMode::KeepOriginal
        };
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::ToggleMute { old, new });
    }

    pub fn set_cursor_settings(&mut self, settings: VideoEditorCursorSettings) {
        let clamped = settings.clamped();
        if self.cursor_settings == clamped {
            return;
        }
        let old = std::mem::replace(&mut self.cursor_settings, clamped.clone());
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateCursor { old, new: clamped });
    }

    pub fn set_camera_settings(&mut self, settings: VideoEditorCameraSettings) {
        let clamped = settings.clamped();
        if self.camera_settings == clamped {
            return;
        }
        let old = std::mem::replace(&mut self.camera_settings, clamped.clone());
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateCamera { old, new: clamped });
    }

    pub fn hide_camera_at(&mut self, sequence_time: Option<f64>) -> Option<Uuid> {
        let seq_t = sequence_time.unwrap_or(self.playhead);
        let placements = self.placements();
        let placement = TimelineSequence::active_placement_at(seq_t, &placements)?;
        if !placement.clip.is_primary() {
            return None;
        }
        let start = placement.source_time_at(seq_t);
        let end = (start + CameraHiddenRange::DEFAULT_DURATION).min(placement.clip.source_end);
        if end - start < CameraHiddenRange::MIN_DURATION {
            return None;
        }
        let range = CameraHiddenRange::new(start, end);
        let updated = self.camera_settings.adding_hidden_range(range);
        let merged_id = updated
            .hidden_ranges
            .iter()
            .find(|r| r.start <= start && r.end >= end)
            .map(|r| r.id);
        self.set_camera_settings(updated);
        merged_id
    }

    pub fn remove_camera_hidden_range(&mut self, id: Uuid) -> bool {
        let mut copy = self.camera_settings.clone();
        let before = copy.hidden_ranges.len();
        copy.hidden_ranges.retain(|r| r.id != id);
        if copy.hidden_ranges.len() == before {
            return false;
        }
        self.set_camera_settings(copy);
        true
    }

    pub fn set_motion_blur_settings(&mut self, settings: VideoEditorMotionBlurSettings) {
        let clamped = VideoEditorMotionBlurSettings::new(
            settings.is_enabled,
            settings.shutter_strength,
            settings.cursor_blur_enabled,
        );
        if self.motion_blur_settings == clamped {
            return;
        }
        let old = std::mem::replace(&mut self.motion_blur_settings, clamped);
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateMotionBlur { old, new: clamped });
    }

    pub fn set_captions(&mut self, mut captions: VideoEditorCaptions) {
        captions
            .segments
            .sort_by(|a, b| a.start_source.total_cmp(&b.start_source));
        if self.captions == captions {
            return;
        }
        let old = std::mem::replace(&mut self.captions, captions.clone());
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateCaptions { old, new: captions });
    }

    pub fn add_caption(
        &mut self,
        start_source: f64,
        end_source: f64,
        text: impl Into<String>,
    ) -> Uuid {
        let seg = CaptionSegment::new(start_source, end_source, text);
        let id = seg.id;
        let mut next = self.captions.clone();
        next.segments.push(seg);
        self.set_captions(next);
        id
    }

    pub fn update_caption_text(&mut self, id: Uuid, text: impl Into<String>) -> bool {
        let text = text.into();
        let mut next = self.captions.clone();
        let Some(seg) = next.segments.iter_mut().find(|s| s.id == id) else {
            return false;
        };
        if seg.text == text {
            return false;
        }
        seg.text = text;
        self.set_captions(next);
        true
    }

    pub fn delete_caption(&mut self, id: Uuid) -> bool {
        let mut next = self.captions.clone();
        let before = next.segments.len();
        next.segments.retain(|s| s.id != id);
        if next.segments.len() == before {
            return false;
        }
        self.set_captions(next);
        true
    }

    pub fn generate_captions(&mut self) -> Result<usize> {
        if self.is_gif {
            anyhow::bail!("captions are not supported in GIF mode");
        }
        let segments = VideoEditorTranscriptService::transcribe_media(
            &self.editing_source_path,
            &self.captions.settings,
        )?;
        let count = segments.len();
        let mut next = self.captions.clone();
        next.segments = segments;
        self.set_captions(next);
        Ok(count)
    }

    pub fn output_subtitle_cues(&self) -> Vec<SubtitleCue> {
        VideoEditorCaptionResolver::output_cues(
            &self.captions.segments,
            &self.playable_placements(),
            &self.sequence_map(),
        )
    }

    pub fn export_srt(&self) -> String {
        SubtitleWriter::srt(
            &self.output_subtitle_cues(),
            self.captions.settings.max_chars_per_line,
        )
    }

    pub fn export_vtt(&self) -> String {
        SubtitleWriter::vtt(
            &self.output_subtitle_cues(),
            self.captions.settings.max_chars_per_line,
        )
    }

    // -------------------------------------------------------------------------
    // Crop
    // -------------------------------------------------------------------------

    /// Kept part of the picture (normalized full-frame coordinates), `None` when uncropped.
    pub fn crop(&self) -> Option<Rect> {
        self.crop
    }

    /// Active crop as even source pixels.
    pub fn crop_pixels(&self) -> Option<CropPixels> {
        let full = VideoEditorExportLayout::even_size(self.natural_size);
        self.crop
            .map(|c| VideoCrop::pixels(c, full.width as u32, full.height as u32))
    }

    /// Size of the picture after cropping: what export presets and zooms work on.
    pub fn content_size(&self) -> Size {
        self.crop_pixels().map_or(self.natural_size, |c| {
            Size::new(f64::from(c.width), f64::from(c.height))
        })
    }

    /// Crops the picture (`None` or a full-frame rectangle removes the crop). Returns `true` when
    /// anything changed.
    pub fn set_crop(&mut self, crop: Option<Rect>) -> bool {
        if crop.is_some_and(|c| !VideoCrop::is_finite(c)) {
            return false;
        }
        let new = crop.and_then(|c| VideoCrop::normalized(c, self.natural_size));
        if new == self.crop {
            return false;
        }
        let old_content = self.content_size();
        let old_gif_size = self.gif_target_dimensions;
        let old = std::mem::replace(&mut self.crop, new);
        if self.is_gif {
            self.set_gif_size(self.gif_size_after_crop(old_content));
        }
        self.rebuild_auto_focus_paths();
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateCrop {
            old,
            new,
            old_gif_size,
            new_gif_size: self.gif_target_dimensions,
        });
        true
    }

    fn gif_size_after_crop(&self, old_content: Size) -> (u32, u32) {
        let content = self.content_size();
        let size = match self.export_settings.dimension_preset {
            ExportDimensionPreset::Original => content,
            // A typed-in size keeps its scale instead of stretching the cropped picture.
            ExportDimensionPreset::Custom => {
                let (w, h) = self.gif_target_dimensions;
                Size::new(
                    f64::from(w) * content.width / old_content.width.max(1.0),
                    f64::from(h) * content.height / old_content.height.max(1.0),
                )
            }
            _ => self.export_settings.export_size(content),
        };
        (
            size.width.round().max(1.0) as u32,
            size.height.round().max(1.0) as u32,
        )
    }

    fn set_gif_size(&mut self, (width, height): (u32, u32)) {
        self.gif_target_dimensions = (width, height);
        if self.export_settings.dimension_preset == ExportDimensionPreset::Custom {
            self.export_settings.custom_width = width;
            self.export_settings.custom_height = height;
        }
    }

    /// Zoom segments with their focus points expressed in the cropped frame.
    pub fn framed_zoom_segments(&self) -> Vec<ZoomSegment> {
        match self.crop {
            Some(crop) => self
                .zoom_segments
                .iter()
                .map(|z| VideoCrop::map_zoom(z, crop))
                .collect(),
            None => self.zoom_segments.clone(),
        }
    }

    pub fn set_gif_target_dimensions(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.gif_target_dimensions == (w, h) {
            return;
        }
        let (old_width, old_height) = self.gif_target_dimensions;
        self.gif_target_dimensions = (w, h);
        self.export_settings.dimension_preset = ExportDimensionPreset::Custom;
        self.export_settings.custom_width = w;
        self.export_settings.custom_height = h;
        self.refresh_unsaved_changes();
        self.record_action(EditorAction::UpdateGifDimensions {
            old_width,
            old_height,
            new_width: w,
            new_height: h,
        });
    }

    pub fn click_sound_output_times(&self) -> Vec<f64> {
        if self.is_gif
            || !self.has_editable_cursor()
            || !self.cursor_settings.click_sound
            || !self.export_settings.should_include_audio()
        {
            return Vec::new();
        }
        let Some(clicks) = self
            .recording_metadata
            .as_ref()
            .and_then(|m| m.cursor_capture.as_ref())
            .map(|c| c.clicks.as_slice())
        else {
            return Vec::new();
        };
        ClickSoundSynthesizer::output_times(
            clicks,
            &self.playable_placements(),
            &self.sequence_map(),
        )
    }

    /// Estimates the exported output file size in bytes (minimum 1024 bytes when `source_file_size > 0`).
    pub fn estimated_output_file_size(&self) -> u64 {
        if self.source_file_size == 0 {
            return 0;
        }
        let orig_pixels = (self.natural_size.width * self.natural_size.height).max(1.0);

        if self.is_gif {
            let (gw, gh) = self.gif_target_dimensions;
            let new_pixels = f64::from(gw) * f64::from(gh);
            let est = (self.source_file_size as f64) * (new_pixels / orig_pixels);
            return (est.round() as u64).max(1024);
        }

        if self.duration <= 0.0 {
            return 0;
        }
        let trim_ratio = self.output_duration() / self.duration;
        let content_size = self.export_settings.export_size(self.content_size());
        let has_bg = !matches!(
            self.canvas_effects.background,
            snapshotty_annotate::BackgroundStyle::None
        );
        let padding = if has_bg {
            self.canvas_effects.padding.max(0.0)
        } else {
            0.0
        };
        let total_canvas = self.canvas_effects.aspect_ratio.canvas_size(
            content_size,
            padding,
            0.0,
            self.canvas_effects.orientation,
        );
        let canvas_pixels = total_canvas.width * total_canvas.height;
        let dim_ratio = canvas_pixels / orig_pixels;
        let quality_mult = self.export_settings.quality.bitrate_multiplier();
        let audio_mult = match self.export_settings.audio_mode {
            AudioMode::Mute => 0.9,
            AudioMode::KeepOriginal | AudioMode::CustomVolume => 1.0,
        };

        let estimated =
            (self.source_file_size as f64) * trim_ratio * dim_ratio * quality_mult * audio_mult;
        (estimated.round() as u64).max(1024)
    }

    // -------------------------------------------------------------------------
    // 50-Entry Undo / Redo Stack & Nestable Undo Groups
    // -------------------------------------------------------------------------

    pub fn can_undo(&self) -> bool {
        self.undo_group_depth == 0 && !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        self.undo_group_depth == 0 && !self.redo_stack.is_empty()
    }

    pub fn undo_stack_len(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn is_undo_group_open(&self) -> bool {
        self.undo_group_depth > 0
    }

    /// Opens a nestable undo group; all mutations until matching [`Self::end_undo_group`]
    /// collapse into a single undo entry.
    pub fn begin_undo_group(&mut self) {
        if self.undo_group_depth == 0 {
            self.end_clip_trim();
            self.undo_group_buffer.clear();
        }
        self.undo_group_depth += 1;
    }

    /// Closes one undo group nesting level; when outermost closes, pushes `None` (empty),
    /// the unwrapped single action (`len == 1`), or `EditorAction::Group` (`len >= 2`).
    pub fn end_undo_group(&mut self) -> Option<EditorAction> {
        if self.undo_group_depth == 0 {
            return None;
        }
        self.undo_group_depth -= 1;
        if self.undo_group_depth > 0 {
            return None;
        }
        let mut actions = std::mem::take(&mut self.undo_group_buffer);
        let entry = match actions.len() {
            0 => None,
            1 => actions.pop(),
            _ => Some(EditorAction::Group(actions)),
        };
        if let Some(ref e) = entry {
            self.push_undo_entry(e.clone());
        }
        entry
    }

    pub fn record_action(&mut self, action: EditorAction) {
        if self.is_undoing_or_redoing {
            return;
        }
        if self.undo_group_depth > 0 {
            self.undo_group_buffer.push(action);
            self.redo_stack.clear();
            return;
        }
        self.push_undo_entry(action);
    }

    fn push_undo_entry(&mut self, action: EditorAction) {
        self.undo_stack.push(action);
        if self.undo_stack.len() > Self::MAX_UNDO_STACK_SIZE {
            let excess = self.undo_stack.len() - Self::MAX_UNDO_STACK_SIZE;
            self.undo_stack.drain(0..excess);
        }
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        if self.undo_group_depth > 0 {
            return false;
        }
        self.end_clip_trim();
        let Some(action) = self.undo_stack.pop() else {
            return false;
        };
        self.is_undoing_or_redoing = true;
        let inverse = self.revert_action(action, false);
        self.is_undoing_or_redoing = false;
        self.redo_stack.push(inverse);
        self.refresh_unsaved_changes();
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.undo_group_depth > 0 {
            return false;
        }
        self.end_clip_trim();
        let Some(action) = self.redo_stack.pop() else {
            return false;
        };
        self.is_undoing_or_redoing = true;
        let inverse = self.revert_action(action, true);
        self.is_undoing_or_redoing = false;
        self.undo_stack.push(inverse);
        if self.undo_stack.len() > Self::MAX_UNDO_STACK_SIZE {
            self.undo_stack.remove(0);
        }
        self.refresh_unsaved_changes();
        true
    }

    fn revert_action(&mut self, action: EditorAction, is_redo: bool) -> EditorAction {
        match action {
            EditorAction::TrimStart { old, new } => {
                self.gif_trim_start = old;
                EditorAction::TrimStart { old: new, new: old }
            }
            EditorAction::TrimEnd { old, new } => {
                self.gif_trim_end = old;
                EditorAction::TrimEnd { old: new, new: old }
            }
            EditorAction::AddZoom(seg) => {
                self.zoom_segments.retain(|z| z.id != seg.id);
                if self.selected_zoom_id == Some(seg.id) {
                    self.selected_zoom_id = None;
                }
                self.rebuild_auto_focus_paths();
                EditorAction::RemoveZoom(seg)
            }
            EditorAction::RemoveZoom(seg) => {
                self.zoom_segments.push(seg.clone());
                self.rebuild_auto_focus_paths();
                EditorAction::AddZoom(seg)
            }
            EditorAction::UpdateZoom { old, new } => {
                if let Some(slot) = self.zoom_segments.iter_mut().find(|z| z.id == new.id) {
                    *slot = old.clone();
                }
                self.rebuild_auto_focus_paths();
                EditorAction::UpdateZoom { old: new, new: old }
            }
            EditorAction::ReplaceZooms {
                old,
                new,
                old_motion_blur,
                new_motion_blur,
            } => {
                self.zoom_segments = old.clone();
                if let Some(mb) = old_motion_blur {
                    self.motion_blur_settings = mb;
                }
                self.rebuild_auto_focus_paths();
                EditorAction::ReplaceZooms {
                    old: new,
                    new: old,
                    old_motion_blur: new_motion_blur,
                    new_motion_blur: old_motion_blur,
                }
            }
            EditorAction::UpdateMotionBlur { old, new } => {
                self.motion_blur_settings = old;
                EditorAction::UpdateMotionBlur { old: new, new: old }
            }
            EditorAction::UpdateZoomTransitionDuration { old, new } => {
                self.zoom_transition_duration = old;
                EditorAction::UpdateZoomTransitionDuration { old: new, new: old }
            }
            EditorAction::AddSpeed(seg) => {
                self.speed_segments.retain(|s| s.id != seg.id);
                if self.selected_speed_id == Some(seg.id) {
                    self.selected_speed_id = None;
                }
                EditorAction::RemoveSpeed(seg)
            }
            EditorAction::RemoveSpeed(seg) => {
                self.speed_segments.push(seg.clone());
                EditorAction::AddSpeed(seg)
            }
            EditorAction::UpdateSpeed { old, new } => {
                if let Some(slot) = self.speed_segments.iter_mut().find(|s| s.id == new.id) {
                    *slot = old.clone();
                }
                EditorAction::UpdateSpeed { old: new, new: old }
            }
            EditorAction::ToggleMute { old, new } => {
                self.is_muted = old;
                self.export_settings.audio_mode = if old {
                    AudioMode::Mute
                } else {
                    AudioMode::KeepOriginal
                };
                EditorAction::ToggleMute { old: new, new: old }
            }
            EditorAction::UpdateCanvasEffects { old, new } => {
                self.canvas_effects = old.clone();
                EditorAction::UpdateCanvasEffects { old: new, new: old }
            }
            EditorAction::AddClip { clip, index } => {
                self.clips.retain(|c| c.id != clip.id);
                if self.selected_clip_id == Some(clip.id) {
                    self.selected_clip_id = self.clips.first().map(|c| c.id);
                }
                self.on_clips_mutated();
                EditorAction::RemoveClip { clip, index }
            }
            EditorAction::RemoveClip { clip, index } => {
                let target = index.min(self.clips.len());
                self.clips.insert(target, clip.clone());
                self.on_clips_mutated();
                EditorAction::AddClip { clip, index }
            }
            EditorAction::UpdateClip { old, new } => {
                if let Some(slot) = self.clips.iter_mut().find(|c| c.id == new.id) {
                    *slot = old.clone();
                }
                self.on_clips_mutated();
                EditorAction::UpdateClip { old: new, new: old }
            }
            EditorAction::MoveClip {
                id,
                from_index,
                to_index,
            } => {
                if let Some(cur) = self.clips.iter().position(|c| c.id == id) {
                    let clip = self.clips.remove(cur);
                    let target = from_index.min(self.clips.len());
                    self.clips.insert(target, clip);
                }
                self.on_clips_mutated();
                EditorAction::MoveClip {
                    id,
                    from_index: to_index,
                    to_index: from_index,
                }
            }
            EditorAction::SplitClip {
                original,
                index,
                first,
                second,
            } => {
                if is_redo {
                    self.clips.retain(|c| c.id != original.id);
                    let ins = index.min(self.clips.len());
                    self.clips.insert(ins, first.clone());
                    self.clips
                        .insert((ins + 1).min(self.clips.len()), second.clone());
                } else {
                    self.clips.retain(|c| c.id != first.id && c.id != second.id);
                    let ins = index.min(self.clips.len());
                    self.clips.insert(ins, original.clone());
                }
                self.on_clips_mutated();
                EditorAction::SplitClip {
                    original,
                    index,
                    first,
                    second,
                }
            }
            EditorAction::ReplaceClips { old, new } => {
                self.clips = old.clone();
                self.on_clips_mutated();
                EditorAction::ReplaceClips { old: new, new: old }
            }
            EditorAction::UpdateExportSettings { old, new } => {
                self.export_settings = old.clone();
                self.is_muted = self.export_settings.audio_mode == AudioMode::Mute;
                EditorAction::UpdateExportSettings { old: new, new: old }
            }
            EditorAction::UpdateCursor { old, new } => {
                self.cursor_settings = old.clone();
                EditorAction::UpdateCursor { old: new, new: old }
            }
            EditorAction::UpdateCamera { old, new } => {
                self.camera_settings = old.clone();
                EditorAction::UpdateCamera { old: new, new: old }
            }
            EditorAction::UpdateCaptions { old, new } => {
                self.captions = old.clone();
                EditorAction::UpdateCaptions { old: new, new: old }
            }
            EditorAction::UpdateGifDimensions {
                old_width,
                old_height,
                new_width,
                new_height,
            } => {
                self.gif_target_dimensions = (old_width, old_height);
                self.export_settings.custom_width = old_width;
                self.export_settings.custom_height = old_height;
                EditorAction::UpdateGifDimensions {
                    old_width: new_width,
                    old_height: new_height,
                    new_width: old_width,
                    new_height: old_height,
                }
            }
            EditorAction::UpdateCrop {
                old,
                new,
                old_gif_size,
                new_gif_size,
            } => {
                self.crop = old;
                if self.is_gif {
                    self.set_gif_size(old_gif_size);
                }
                self.rebuild_auto_focus_paths();
                EditorAction::UpdateCrop {
                    old: new,
                    new: old,
                    old_gif_size: new_gif_size,
                    new_gif_size: old_gif_size,
                }
            }
            EditorAction::Group(actions) => {
                let reverted: Vec<EditorAction> = actions
                    .into_iter()
                    .rev()
                    .map(|a| self.revert_action(a, is_redo))
                    .collect();
                EditorAction::Group(reverted)
            }
        }
    }

    pub fn mark_as_saved(&mut self) {
        self.baseline = self.current_snapshot();
        self.has_unsaved_changes = false;
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    fn current_snapshot(&self) -> BaselineSnapshot {
        BaselineSnapshot {
            clips: self.clips.clone(),
            zoom_segments: self.zoom_segments.clone(),
            zoom_transition_duration: self.zoom_transition_duration,
            speed_segments: self.speed_segments.clone(),
            canvas_effects: self.canvas_effects.clone(),
            export_settings: self.export_settings.clone(),
            is_muted: self.is_muted,
            cursor_settings: self.cursor_settings.clone(),
            camera_settings: self.camera_settings.clone(),
            motion_blur_settings: self.motion_blur_settings,
            captions: self.captions.clone(),
            gif_target_dimensions: self.gif_target_dimensions,
            gif_trim: (self.gif_trim_start, self.gif_trim_end),
            crop: self.crop,
        }
    }

    fn refresh_unsaved_changes(&mut self) {
        if self.is_gif {
            self.has_unsaved_changes = self.gif_target_dimensions
                != self.baseline.gif_target_dimensions
                || (self.gif_trim_start, self.gif_trim_end) != self.baseline.gif_trim
                || self.crop != self.baseline.crop;
            return;
        }
        self.has_unsaved_changes = self.current_snapshot() != self.baseline;
    }

    fn on_clips_mutated(&mut self) {
        self.sync_viewport_duration();
        self.remap_auto_focus_paths();
        self.refresh_unsaved_changes();
    }

    fn sync_viewport_duration(&mut self) {
        let dur = self.timeline_duration();
        self.timeline_viewport
            .set_geometry(self.timeline_viewport.viewport_width, dur);
    }

    fn rebuild_auto_focus_paths(&mut self) {
        self.auto_focus_source_paths.clear();
        if let Some(meta) = &self.recording_metadata
            && self.zoom_segments.iter().any(ZoomSegment::is_auto_mode)
        {
            let cropped = self.crop.map(|c| VideoCrop::map_mouse_metadata(meta, c));
            let meta = cropped.as_ref().unwrap_or(meta);
            for seg in &self.framed_zoom_segments() {
                if seg.is_auto_mode() {
                    let path = VideoEditorAutoFocusEngine::build_path(meta, seg);
                    self.auto_focus_source_paths.insert(seg.id, path);
                }
            }
        }
        self.remap_auto_focus_paths();
    }

    fn remap_auto_focus_paths(&mut self) {
        self.mapped_auto_focus_paths.clear();
        let placements = self.placements();
        for (id, src_path) in &self.auto_focus_source_paths {
            let mapped = VideoEditorAutoFocusEngine::remap_to_timeline(src_path, &placements);
            self.mapped_auto_focus_paths.insert(*id, mapped);
        }
    }
}

struct AutoFocusSettingsCompat;

impl AutoFocusSettingsCompat {
    fn clamp_speed(v: f64) -> f64 {
        crate::zoom_autofocus::AutoFocusSettings::clamp_follow_speed(v)
    }

    fn clamp_margin(v: f64) -> f64 {
        crate::zoom_autofocus::AutoFocusSettings::clamp_focus_margin(v)
    }
}
