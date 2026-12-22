use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

use anyhow::{Context, Result};
use image::RgbaImage;
use rayon::prelude::*;
use snapshotty_annotate::background::{
    BackgroundStyle, CanvasEffects, ImageAlignment, cairo_rounded_rect_path, cairo_surface_to_rgba,
    render_background_and_frame, rgba_to_cairo_surface,
};
use snapshotty_core::{Color, Rect, Size, SnapshottyPaths};
use snapshotty_db::{RecordingMetadata, RecordingMetadataStore, RecordingSidecarKind};
use snapshotty_media::GifResizer;
use uuid::Uuid;

use crate::crop::VideoCrop;
use crate::session_store::{VideoEditorSessionData, VideoEditorSessionStore};
use crate::state::{
    AudioMode, ExportDimensionPreset, ExportQuality, ExportSettings, MediaProbeInfo,
    VideoEditorAudioTrackRole, VideoEditorExportLayout, VideoEditorState,
};
use crate::studio::{
    CameraLayer, CaptionRenderer, ClickSoundSynthesizer, CursorClickEffect, CursorLayer,
    MotionBlurEngine, VideoEditorCameraSettings, VideoEditorCaptionResolver,
    VideoEditorCursorSettings, VideoEditorMotionBlurSettings, VideoEditorSourceTimeMapping,
};
use crate::timeline::{
    ClipSource, TimelineClip, TimelinePlacement, TimelineSequence, TimelineSequenceMap,
};
use crate::zoom_autofocus::{
    AutoFocusCameraSample, VideoEditorAutoFocusEngine, ZoomCalculator, ZoomSegment,
};

fn ffmpeg_bin() -> &'static str {
    if Path::new("/usr/bin/ffmpeg").is_file() {
        "/usr/bin/ffmpeg"
    } else {
        "ffmpeg"
    }
}

// =============================================================================
// 1. RecordingAudioCompatibilityExporter
// =============================================================================

/// Normalizes multi-track recording exports down to a single broadly compatible
/// stereo AAC track via `/usr/bin/ffmpeg`.
pub struct RecordingAudioCompatibilityExporter;

impl RecordingAudioCompatibilityExporter {
    /// Mixes all audio streams in `input` down to a single 2-channel stereo AAC stream
    /// while stream-copying the video track (`+faststart` for MP4/MOV).
    /// Supports in-place normalization (`input == output`) safely via atomic staging.
    pub fn normalize_multitrack_to_stereo_aac(input: &Path, output: &Path) -> Result<()> {
        if !input.is_file() {
            anyhow::bail!("input video does not exist: {}", input.display());
        }
        let probe = MediaProbeInfo::probe(input)?;
        let audio_count = probe.audio_track_count();

        let same_file = VideoEditorSessionStore::normalized_path(input)
            == VideoEditorSessionStore::normalized_path(output);
        let ext = output
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("mp4");

        let staging_temp = if same_file {
            let parent = output.parent().unwrap_or_else(|| Path::new("."));
            Some(parent.join(format!(".snapshotty_norm_{}.{ext}", Uuid::new_v4())))
        } else {
            if let Some(parent) = output.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            None
        };
        let actual_out = staging_temp.as_deref().unwrap_or(output);

        let mut cmd = Command::new(ffmpeg_bin());
        cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(input);

        if audio_count == 0 {
            cmd.args(["-map", "0:v:0", "-c:v", "copy", "-an"]);
        } else if audio_count == 1 {
            cmd.args([
                "-map", "0:v:0", "-map", "0:a:0", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
                "-ac", "2",
            ]);
        } else {
            let inputs: String = (0..audio_count).map(|i| format!("[0:a:{i}]")).collect();
            let filter = format!(
                "{inputs}amix=inputs={audio_count}:duration=longest:dropout_transition=0,aformat=channel_layouts=stereo[aout]"
            );
            cmd.args(["-filter_complex", &filter]).args([
                "-map", "0:v:0", "-map", "[aout]", "-c:v", "copy", "-c:a", "aac", "-b:a", "192k",
                "-ac", "2",
            ]);
        }

        if matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "mov" | "m4v") {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(actual_out);

        let status = cmd
            .output()
            .context("failed to execute ffmpeg for multitrack audio normalization")?;
        if !status.status.success() {
            if let Some(ref tmp) = staging_temp {
                let _ = fs::remove_file(tmp);
            }
            let stderr = String::from_utf8_lossy(&status.stderr);
            anyhow::bail!("audio normalization failed: {}", stderr.trim());
        }

        if let Some(tmp) = staging_temp {
            fs::rename(&tmp, output)?;
        }
        Ok(())
    }

    /// Normalizes `video_path` in-place only when it contains more than 1 audio track.
    pub fn normalize_if_needed(video_path: &Path) -> Result<bool> {
        let probe = MediaProbeInfo::probe(video_path)?;
        if probe.audio_track_count() <= 1 {
            return Ok(false);
        }
        Self::normalize_multitrack_to_stereo_aac(video_path, video_path)?;
        Ok(true)
    }
}

// =============================================================================
// 2. Streaming Clip Video Decoder
// =============================================================================

struct StreamingClipDecoder {
    child: Child,
    stdout: ChildStdout,
    width: u32,
    height: u32,
    fps: f64,
    clip_source_start: f64,
    current_index: usize,
    current_frame: RgbaImage,
    reached_eof: bool,
}

impl StreamingClipDecoder {
    fn open(
        path: &Path,
        source_start: f64,
        duration: f64,
        width: u32,
        height: u32,
        fps: f64,
    ) -> Result<Self> {
        let w = width.max(2);
        let h = height.max(2);
        let vf = format!("fps={fps:.4},scale={w}:{h}:flags=bilinear");
        let mut child = Command::new(ffmpeg_bin())
            .args(["-hide_banner", "-loglevel", "error"])
            .arg("-ss")
            .arg(format!("{:.6}", source_start.max(0.0)))
            .arg("-t")
            .arg(format!("{:.6}", (duration + 0.15).max(0.1)))
            .arg("-i")
            .arg(path)
            .args(["-vf", &vf, "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("failed to spawn ffmpeg decoder for {}", path.display()))?;

        let mut stdout = child.stdout.take().context("missing decoder stdout")?;
        let frame_bytes = (w as usize) * (h as usize) * 4;
        let mut buf = vec![0u8; frame_bytes];
        let reached_eof = read_exact_or_eof(&mut stdout, &mut buf)?;
        let initial_frame = RgbaImage::from_raw(w, h, buf).unwrap_or_else(|| RgbaImage::new(w, h));

        Ok(Self {
            child,
            stdout,
            width: w,
            height: h,
            fps,
            clip_source_start: source_start.max(0.0),
            current_index: 0,
            current_frame: initial_frame,
            reached_eof,
        })
    }

    fn frame_at_source_time(&mut self, source_time: f64) -> Result<&RgbaImage> {
        let rel = (source_time - self.clip_source_start).max(0.0);
        let target_idx = (rel * self.fps).floor() as usize;
        let frame_bytes = (self.width as usize) * (self.height as usize) * 4;

        while self.current_index < target_idx && !self.reached_eof {
            let mut next_buf = vec![0u8; frame_bytes];
            let eof = read_exact_or_eof(&mut self.stdout, &mut next_buf)?;
            if eof {
                self.reached_eof = true;
                break;
            }
            if let Some(img) = RgbaImage::from_raw(self.width, self.height, next_buf) {
                self.current_frame = img;
            }
            self.current_index += 1;
        }

        Ok(&self.current_frame)
    }
}

impl Drop for StreamingClipDecoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_exact_or_eof(reader: &mut impl Read, mut buf: &mut [u8]) -> Result<bool> {
    let mut read_any = false;
    while !buf.is_empty() {
        let n = reader.read(buf)?;
        if n == 0 {
            return Ok(true);
        }
        read_any = true;
        buf = &mut buf[n..];
    }
    Ok(!read_any)
}

// =============================================================================
// 3. VideoEditorExporter
// =============================================================================

/// Routes video and GIF exports across GIF resize, fast FFmpeg stream/trim export,
/// and the full Cairo + Shutter Motion Blur + Studio + Multi-lane Audio compositor.
pub struct VideoEditorExporter;

impl VideoEditorExporter {
    /// Exports `state` in place to `state.original_path`, preserving the unrendered original
    /// source snapshot and recipe inside `session_store` so reopening edits the clean master.
    pub fn save_in_place_with_session(
        state: &mut VideoEditorState,
        session_store: &VideoEditorSessionStore,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<()> {
        let target_path = state.original_path.clone();
        let prepared =
            session_store.prepare_source_snapshot(&state.editing_source_path, &target_path)?;

        let parent = target_path.parent().unwrap_or_else(|| Path::new("."));
        let ext = target_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(if state.is_gif { "gif" } else { "mp4" });
        let staging_out = parent.join(format!(".snapshotty_export_{}.{ext}", Uuid::new_v4()));

        if let Err(err) = Self::export(state, &staging_out, progress_cb) {
            let _ = fs::remove_file(&staging_out);
            session_store.discard_prepared_source_snapshot(&prepared);
            return Err(err);
        }

        if let Err(err) = fs::rename(&staging_out, &target_path) {
            let _ = fs::remove_file(&staging_out);
            session_store.discard_prepared_source_snapshot(&prepared);
            return Err(err.into());
        }

        let session_data = VideoEditorSessionData::from_state(state, prepared.source_path.clone());
        let committed_snapshot =
            session_store.persist(&session_data, &target_path, Some(&prepared))?;
        state.editing_source_path = committed_snapshot;
        state.mark_as_saved();
        Ok(())
    }

    /// Main export entry point supporting GIF resizing, fast standard FFmpeg export,
    /// and full frame-by-frame Cairo/Studio/Zoom/MotionBlur/Audio composition.
    pub fn export(
        state: &VideoEditorState,
        output_path: &Path,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<()> {
        if let Some(parent) = output_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        // 1. GIF path -> GifResizer::resize_gif
        if state.is_gif {
            let (w, h) = state.gif_target_dimensions;
            let (start, end) = state.gif_trim();
            let range = (start > 0.0005 || end < state.duration - 0.0005).then_some((start, end));
            GifResizer::resize_gif_range(
                &state.editing_source_path,
                output_path,
                w,
                h,
                state.crop_pixels().map(|c| (c.x, c.y, c.width, c.height)),
                range,
                progress_cb,
            )
            .map_err(|e| anyhow::anyhow!("GIF export failed: {e}"))?;
            return Ok(());
        }

        let has_zooms = state.zoom_segments.iter().any(|z| z.is_enabled);
        let has_speed = state.has_speed_segments();
        let has_multi_clip = state.clips.len() > 1 || state.has_inserted_clips();
        let has_background = !matches!(state.canvas_effects.background, BackgroundStyle::None)
            || state.canvas_effects.corner_radius > 0.0;
        let has_studio_cursor = state.has_editable_cursor() && state.cursor_settings.show;
        let has_studio_camera = state.has_editable_camera() && state.camera_settings.show;
        let has_captions =
            state.captions.settings.show_on_video && !state.captions.segments.is_empty();
        let click_times = state.click_sound_output_times();
        let has_click_sound = !click_times.is_empty();

        // 2. Fast / Standard FFmpeg path when no visual effects, speed, multi-clip, or Studio layers
        if !has_zooms
            && !has_speed
            && !has_multi_clip
            && !has_background
            && !has_studio_cursor
            && !has_studio_camera
            && !has_captions
            && !has_click_sound
        {
            Self::export_fast_or_standard(state, output_path, progress_cb)?;
            let _ = RecordingAudioCompatibilityExporter::normalize_if_needed(output_path)?;
            return Ok(());
        }

        // 3. Full Frame-by-Frame Cairo + Zoom + MotionBlur + Background + Studio + Audio Mix
        Self::export_composited(state, output_path, &click_times, progress_cb)
    }

    fn export_fast_or_standard(
        state: &VideoEditorState,
        output_path: &Path,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<()> {
        let Some(clip) = state.clips.first() else {
            anyhow::bail!("cannot export empty clip sequence");
        };
        if let Some(cb) = progress_cb {
            cb(0.05);
        }

        // Compare against the source file, not the clip's slot: after "split + delete first half" the
        // remaining clip has no slot-relative trim yet still starts mid-recording.
        let is_untouched_trim =
            clip.source_start <= 0.001 && (state.duration - clip.source_end).abs() <= 0.01;
        let same_ext = state
            .editing_source_path
            .extension()
            .and_then(|a| output_path.extension().map(|b| a.eq_ignore_ascii_case(b)))
            .unwrap_or(false);
        let crop = state.crop_pixels();
        let can_stream_copy = is_untouched_trim
            && crop.is_none()
            && same_ext
            && state.export_settings.dimension_preset == ExportDimensionPreset::Original
            && state.export_settings.quality == ExportQuality::High
            && matches!(
                state.export_settings.audio_mode,
                AudioMode::KeepOriginal | AudioMode::Mute
            );

        let ext = output_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_ascii_lowercase();

        let mut cmd = Command::new(ffmpeg_bin());
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);

        // Trims re-encode from the keyframe before the in point (`-noaccurate_seek`) and cut on the
        // output side after converting to a constant frame rate. Screen recordings are
        // variable-frame-rate: a plain `-ss/-to` cut drops the frame that is on screen at the in point
        // and ends at the last *written* frame, shortening the clip whenever the screen was still.
        let trim_duration = clip.duration();
        if !is_untouched_trim {
            cmd.arg("-noaccurate_seek")
                .arg("-ss")
                .arg(format!("{:.6}", clip.source_start));
        }
        cmd.arg("-i").arg(&state.editing_source_path);
        if !is_untouched_trim {
            cmd.arg("-ss")
                .arg("0")
                .arg("-t")
                .arg(format!("{trim_duration:.6}"));
        }

        if can_stream_copy {
            // ffmpeg keeps only one audio stream unless told otherwise; keep them all so the
            // multi-track normalization after the export can mix the microphone in.
            cmd.args(["-map", "0:v:0", "-c:v", "copy"]);
            if state.export_settings.audio_mode == AudioMode::Mute {
                cmd.arg("-an");
            } else {
                cmd.args(["-map", "0:a?", "-c:a", "copy"]);
            }
        } else {
            let content_size = state.content_size();
            let target_size = state.export_settings.export_size(content_size);
            let fitted = state.export_settings.video_content_rect(content_size);
            let (tw, th) = (
                VideoEditorExportLayout::even_dimension(target_size.width),
                VideoEditorExportLayout::even_dimension(target_size.height),
            );
            let (fw, fh) = (
                VideoEditorExportLayout::even_dimension(fitted.width).min(tw),
                VideoEditorExportLayout::even_dimension(fitted.height).min(th),
            );
            let px = ((tw - fw) / 2) * 2 / 2;
            let py = ((th - fh) / 2) * 2 / 2;

            let mut filters = Vec::new();
            if !is_untouched_trim {
                filters.push(format!(
                    "fps={:.4},tpad=stop_mode=clone:stop_duration={trim_duration:.6}",
                    state.output_frame_rate()
                ));
            }
            if let Some(c) = crop {
                filters.push(format!("crop={}:{}:{}:{}", c.width, c.height, c.x, c.y));
            }
            if state.export_settings.dimension_preset != ExportDimensionPreset::Original {
                filters.push(format!("scale={fw}:{fh},pad={tw}:{th}:{px}:{py}:black"));
            }
            if !filters.is_empty() {
                cmd.arg("-vf").arg(filters.join(","));
            }
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                &state.export_settings.quality.x264_crf().to_string(),
                "-pix_fmt",
                "yuv420p",
            ]);

            match state.export_settings.audio_mode {
                AudioMode::Mute => {
                    cmd.arg("-an");
                }
                AudioMode::KeepOriginal | AudioMode::CustomVolume => {
                    // Recordings with system audio and a microphone carry one track each; all of
                    // them are mixed (per-role volume in Custom mode, unity otherwise). Without
                    // explicit mapping ffmpeg would silently keep only the first track.
                    if state.audio_track_roles.is_empty() {
                        // No audio in the source.
                    } else if state.audio_track_roles.len() == 1 {
                        if state.export_settings.audio_mode == AudioMode::CustomVolume {
                            let vol = state
                                .export_settings
                                .effective_volume_for_role(&VideoEditorAudioTrackRole::Mixed);
                            cmd.arg("-af")
                                .arg(format!("volume={vol:.4}"))
                                .args(["-c:a", "aac", "-b:a", "192k", "-ac", "2"]);
                        } else {
                            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
                        }
                    } else {
                        let n = state.audio_track_roles.len();
                        let mut parts = Vec::with_capacity(n);
                        let mut labels = String::new();
                        for (i, role) in state.audio_track_roles.iter().enumerate() {
                            let vol = state.export_settings.effective_volume_for_role(role);
                            parts.push(format!("[0:a:{i}]volume={vol:.4}[a{i}]"));
                            labels.push_str(&format!("[a{i}]"));
                        }
                        let fc = format!(
                            "{};{labels}amix=inputs={n}:duration=longest:dropout_transition=0,aformat=channel_layouts=stereo[aout]",
                            parts.join(";")
                        );
                        cmd.args([
                            "-filter_complex",
                            &fc,
                            "-map",
                            "0:v:0",
                            "-map",
                            "[aout]",
                            "-c:a",
                            "aac",
                            "-b:a",
                            "192k",
                            "-ac",
                            "2",
                        ]);
                    }
                }
            }
        }

        if matches!(ext.as_str(), "mp4" | "mov" | "m4v") {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(output_path);

        let out = cmd
            .output()
            .context("failed to execute standard ffmpeg export")?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            anyhow::bail!("ffmpeg standard export failed: {}", stderr.trim());
        }

        if let Some(cb) = progress_cb {
            cb(1.0);
        }
        Ok(())
    }

    fn export_composited(
        state: &VideoEditorState,
        output_path: &Path,
        click_times: &[f64],
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<()> {
        let structural_placements = state.placements();
        let playable_placements = state.playable_placements();
        let sequence_map = state.sequence_map();

        if playable_placements.is_empty() || sequence_map.output_duration <= 0.0001 {
            anyhow::bail!("timeline has no active playable footage to export");
        }

        if let Some(cb) = progress_cb {
            cb(0.02);
        }

        // 1. Remap ZoomSegments & AutoFocus paths from structural -> playable -> output time
        let output_duration = sequence_map.output_duration;
        let framed_zooms = state.framed_zoom_segments();
        let adjusted_zooms: Vec<ZoomSegment> = framed_zooms
            .iter()
            .filter(|z| z.is_enabled)
            .filter_map(|seg| {
                let pieces = TimelineSequence::project(
                    seg.start_time..=seg.end_time(),
                    &structural_placements,
                    &playable_placements,
                );
                let first = pieces.first()?;
                let last = pieces.last()?;
                let out_start = sequence_map.to_output(first.start);
                let out_end = sequence_map.to_output(last.end);
                let out_dur = (out_end - out_start).max(0.0);
                if out_dur <= 0.01 {
                    return None;
                }
                let mut adjusted = seg.clone();
                adjusted.start_time = out_start;
                // Preserve exact scaled duration even if speed-up compressed it below 0.5s!
                adjusted.duration = out_dur;
                Some(adjusted)
            })
            .filter(|z| z.end_time() > 0.0 && z.start_time < output_duration)
            .collect();

        let mut adjusted_auto_paths: HashMap<Uuid, Vec<AutoFocusCameraSample>> = HashMap::new();
        if let Some(meta) = &state.recording_metadata {
            let cropped_meta = state.crop().map(|c| VideoCrop::map_mouse_metadata(meta, c));
            let meta = cropped_meta.as_ref().unwrap_or(meta);
            for z in &adjusted_zooms {
                if z.is_auto_mode() {
                    let src_path = framed_zooms
                        .iter()
                        .find(|orig| orig.id == z.id)
                        .map(|orig| {
                            let cached = state.auto_focus_source_path(orig.id);
                            if cached.is_empty() {
                                VideoEditorAutoFocusEngine::build_path(meta, orig)
                            } else {
                                cached.to_vec()
                            }
                        })
                        .unwrap_or_default();
                    let seq_path = VideoEditorAutoFocusEngine::remap_to_playable_sequence(
                        &src_path,
                        &playable_placements,
                    );
                    let out_path = if sequence_map.is_identity() {
                        seq_path
                    } else {
                        VideoEditorAutoFocusEngine::scaled_path(&seq_path, &sequence_map)
                    };
                    adjusted_auto_paths.insert(z.id, out_path);
                }
            }
        }

        // 2. Prepare Studio layers (Cursor in source space; Camera & Captions in canvas space)
        let source_mapping =
            VideoEditorSourceTimeMapping::new(sequence_map.clone(), &playable_placements);

        let cursor_layer = if state.has_editable_cursor() && state.cursor_settings.show {
            if let Some(meta) = &state.recording_metadata {
                Some(CursorLayer::from_metadata(
                    meta,
                    state.cursor_settings.clone(),
                    source_mapping.clone(),
                    state.motion_blur_settings,
                    state.snapshotty_paths.as_ref(),
                )?)
            } else {
                None
            }
        } else {
            None
        };

        let camera_layer = if state.has_editable_camera() && state.camera_settings.show {
            state
                .recording_metadata
                .as_ref()
                .and_then(|m| m.camera_source.clone())
                .map(|src| {
                    CameraLayer::new(state.camera_settings.clone(), src, source_mapping.clone())
                })
        } else {
            None
        };

        let caption_resolver = (state.captions.settings.show_on_video
            && !state.captions.segments.is_empty())
        .then(|| VideoEditorCaptionResolver::new(&state.captions));
        let mut caption_renderer = CaptionRenderer::new();

        // 3. Build speed-scaled multi-lane stereo audio WAV (if audio enabled)
        let audio_wav_temp = Self::build_mixed_output_audio_wav(state, &sequence_map, click_times)?;
        if let Some(cb) = progress_cb {
            cb(0.15);
        }

        // 4. Compute exact video & canvas layout + pre-render static background/shadow template once
        let src_w = VideoEditorExportLayout::even_dimension(state.natural_size.width);
        let src_h = VideoEditorExportLayout::even_dimension(state.natural_size.height);
        let crop = state.crop_pixels();
        let content_size = state.content_size();
        let content_export_size = state.export_settings.export_size(content_size);
        let content_w = VideoEditorExportLayout::even_dimension(content_export_size.width);
        let content_h = VideoEditorExportLayout::even_dimension(content_export_size.height);
        let fg_size = Size::new(f64::from(content_w), f64::from(content_h));

        let has_bg = !matches!(state.canvas_effects.background, BackgroundStyle::None);
        let bg_template: Option<(RgbaImage, Rect)> =
            if has_bg || state.canvas_effects.corner_radius > 0.0 {
                let dummy_transparent = RgbaImage::new(content_w, content_h);
                let mut template =
                    render_background_and_frame(&dummy_transparent, &state.canvas_effects, None)?;
                let even_cw = VideoEditorExportLayout::even_dimension(f64::from(template.width()));
                let even_ch = VideoEditorExportLayout::even_dimension(f64::from(template.height()));
                if template.width() != even_cw || template.height() != even_ch {
                    template = image::imageops::resize(
                        &template,
                        even_cw,
                        even_ch,
                        image::imageops::FilterType::Triangle,
                    );
                }
                let origin = state
                    .canvas_effects
                    .alignment
                    .destination_origin(fg_size, Size::new(f64::from(even_cw), f64::from(even_ch)));
                let video_rect = Rect::new(origin.x, origin.y, fg_size.width, fg_size.height);
                Some((template, video_rect))
            } else {
                None
            };

        let (out_w, out_h, video_rect) = match &bg_template {
            Some((tpl, vrect)) => (tpl.width(), tpl.height(), *vrect),
            None => (
                content_w,
                content_h,
                Rect::new(0.0, 0.0, f64::from(content_w), f64::from(content_h)),
            ),
        };

        // 5. Spawn rawvideo -> H.264 (+ AAC audio) FFmpeg muxer
        let fps = state.output_frame_rate();
        let frame_duration = 1.0 / fps;
        let total_frames = ((output_duration * fps).round() as usize).max(1);
        let ext = output_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_ascii_lowercase();

        let mut enc_cmd = Command::new(ffmpeg_bin());
        enc_cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-video_size",
            &format!("{out_w}x{out_h}"),
            "-framerate",
            &format!("{fps:.4}"),
            "-i",
            "pipe:0",
        ]);

        if let Some(ref wav) = audio_wav_temp {
            enc_cmd.arg("-i").arg(wav.path());
        }

        enc_cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            &state.export_settings.quality.x264_crf().to_string(),
            "-pix_fmt",
            "yuv420p",
        ]);

        if audio_wav_temp.is_some() {
            enc_cmd.args(["-c:a", "aac", "-b:a", "192k", "-ac", "2", "-shortest"]);
        } else {
            enc_cmd.arg("-an");
        }

        if matches!(ext.as_str(), "mp4" | "mov" | "m4v") {
            enc_cmd.args(["-movflags", "+faststart"]);
        }
        enc_cmd
            .arg(output_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut encoder_child = enc_cmd
            .spawn()
            .context("failed to spawn ffmpeg rawvideo encoder")?;
        let mut encoder_stdin = encoder_child
            .stdin
            .take()
            .context("missing encoder stdin")?;
        let mut encoder_stderr = encoder_child
            .stderr
            .take()
            .context("missing encoder stderr")?;

        let stderr_handle = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = encoder_stderr.read_to_string(&mut s);
            s
        });

        // 6. Stream frame-by-frame through playable placements in O(1) memory
        let render_res = (|| -> Result<()> {
            let mut active_placement_idx: Option<usize> = None;
            let mut screen_decoder: Option<StreamingClipDecoder> = None;
            let mut cam_decoder: Option<StreamingClipDecoder> = None;

            let cam_probe = state
                .camera_source_path
                .as_deref()
                .and_then(|p| MediaProbeInfo::probe(p).ok());

            for frame_idx in 0..total_frames {
                let output_time =
                    ((frame_idx as f64) * frame_duration).min((output_duration - 0.0001).max(0.0));
                let seq_time = sequence_map.to_sequence(output_time);
                let placement = TimelineSequence::placement_at(seq_time, &playable_placements)
                    .context("missing playable placement for frame")?;

                if active_placement_idx != Some(placement.index) {
                    let clip_path = match &placement.clip.source {
                        ClipSource::Primary => state.editing_source_path.as_path(),
                        ClipSource::File(p) => p.as_path(),
                    };
                    screen_decoder = Some(StreamingClipDecoder::open(
                        clip_path,
                        placement.clip.source_start,
                        placement.clip.duration(),
                        src_w,
                        src_h,
                        fps,
                    )?);

                    cam_decoder = if camera_layer.is_some() && placement.clip.is_primary() {
                        if let (Some(cam_path), Some(cp)) =
                            (state.camera_source_path.as_deref(), cam_probe.as_ref())
                        {
                            if placement.clip.source_start < cp.duration_seconds {
                                let cw = VideoEditorExportLayout::even_dimension(
                                    cp.natural_size.width.min(640.0),
                                );
                                let ch = VideoEditorExportLayout::even_dimension(
                                    cp.natural_size.height.min(480.0),
                                );
                                StreamingClipDecoder::open(
                                    cam_path,
                                    placement.clip.source_start,
                                    placement.clip.duration(),
                                    cw,
                                    ch,
                                    fps,
                                )
                                .ok()
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    active_placement_idx = Some(placement.index);
                }

                let clip_source_time = placement.source_time_at(seq_time);
                let raw_screen = screen_decoder
                    .as_mut()
                    .expect("screen decoder initialized")
                    .frame_at_source_time(clip_source_time)?;

                // Step A: Source-space Studio layers (Cursor + Ripples + Held Rings)
                let source_with_cursor = if let Some(ref c_layer) = cursor_layer
                    && c_layer.is_active()
                    && placement.clip.is_primary()
                {
                    c_layer.render_onto_rgba(raw_screen, output_time, frame_duration)?
                } else {
                    raw_screen.clone()
                };

                // Crop after the cursor (it is drawn in full-frame coordinates), before the zoom.
                let source_with_cursor = match crop {
                    Some(c) => {
                        image::imageops::crop_imm(&source_with_cursor, c.x, c.y, c.width, c.height)
                            .to_image()
                    }
                    None => source_with_cursor,
                };

                // Step B: Zoom + Shutter-angle Motion Blur (into `content_w x content_h`)
                let src_size = Size::new(
                    f64::from(source_with_cursor.width()),
                    f64::from(source_with_cursor.height()),
                );
                let shutter_plan = MotionBlurEngine::shutter_plan(
                    output_time,
                    frame_duration,
                    src_size,
                    &adjusted_zooms,
                    &adjusted_auto_paths,
                    state.zoom_transition_duration,
                    &state.motion_blur_settings,
                );
                let cam_state = VideoEditorAutoFocusEngine::resolved_camera_state(
                    output_time,
                    &adjusted_zooms,
                    &adjusted_auto_paths,
                    state.zoom_transition_duration,
                );

                let fitted_in_content = state.export_settings.video_content_rect(content_size);
                let target_fg_w = (fitted_in_content.width.round() as u32).clamp(2, content_w);
                let target_fg_h = (fitted_in_content.height.round() as u32).clamp(2, content_h);

                let zoomed_fg = if shutter_plan.is_active() {
                    MotionBlurEngine::render_zoomed_with_shutter_blur(
                        &source_with_cursor,
                        (target_fg_w, target_fg_h),
                        &shutter_plan,
                    )
                } else if cam_state.zoom_level > 1.0001 {
                    let crop = ZoomCalculator::crop_rect_for_camera(
                        cam_state.center,
                        cam_state.zoom_level,
                        src_size,
                    );
                    crop_and_scale_rgba(&source_with_cursor, crop, target_fg_w, target_fg_h)
                } else if source_with_cursor.width() != target_fg_w
                    || source_with_cursor.height() != target_fg_h
                {
                    image::imageops::resize(
                        &source_with_cursor,
                        target_fg_w,
                        target_fg_h,
                        image::imageops::FilterType::Triangle,
                    )
                } else {
                    source_with_cursor
                };

                let content_frame = if target_fg_w != content_w || target_fg_h != content_h {
                    let mut letterbox =
                        RgbaImage::from_pixel(content_w, content_h, image::Rgba([0, 0, 0, 255]));
                    let ox = i64::from((content_w - target_fg_w) / 2);
                    let oy = i64::from((content_h - target_fg_h) / 2);
                    image::imageops::overlay(&mut letterbox, &zoomed_fg, ox, oy);
                    letterbox
                } else {
                    zoomed_fg
                };

                // Step C: Background / Padding / Corner Radius + Canvas-space Studio layers (Camera, Captions)
                let needs_canvas_cairo =
                    bg_template.is_some() || camera_layer.is_some() || caption_resolver.is_some();

                let final_rgba = if needs_canvas_cairo {
                    let mut canvas_surf = if let Some((ref tpl, _)) = bg_template {
                        rgba_to_cairo_surface(tpl)?
                    } else {
                        rgba_to_cairo_surface(&content_frame)?
                    };

                    {
                        let cr = cairo::Context::new(&canvas_surf)
                            .map_err(|e| anyhow::anyhow!("canvas cairo context failed: {e}"))?;

                        if bg_template.is_some() {
                            cr.save()?;
                            if state.canvas_effects.corner_radius > 0.0 {
                                cairo_rounded_rect_path(
                                    &cr,
                                    video_rect,
                                    state.canvas_effects.corner_radius,
                                );
                                cr.clip();
                            }
                            let fg_surf = rgba_to_cairo_surface(&content_frame)?;
                            cr.set_source_surface(&fg_surf, video_rect.x, video_rect.y)?;
                            cr.paint()?;
                            cr.restore()?;
                        }

                        // Studio Camera overlay (canvas space, never zoomed)
                        if let (Some(cam_l), Some(cam_dec)) =
                            (camera_layer.as_ref(), cam_decoder.as_mut())
                            && let Ok(cam_frame) = cam_dec.frame_at_source_time(clip_source_time)
                        {
                            cam_l.draw_at_output_time(&cr, cam_frame, output_time, video_rect)?;
                        }

                        // Studio Captions overlay (canvas space, on top of camera)
                        if let Some(ref cap_res) = caption_resolver
                            && let Some(src_t) = source_mapping.source_time(output_time)
                        {
                            let rate = sequence_map.rate_at_sequence(seq_time);
                            if let Some(seg) = cap_res.segment_at_source(src_t, rate) {
                                caption_renderer.draw_caption_onto_cairo(
                                    &cr,
                                    &seg.text,
                                    &state.captions.settings,
                                    video_rect,
                                )?;
                            }
                        }
                    }

                    cairo_surface_to_rgba(&mut canvas_surf)?
                } else {
                    content_frame
                };

                encoder_stdin
                    .write_all(final_rgba.as_raw())
                    .context("failed writing raw RGBA frame to ffmpeg encoder")?;

                if let Some(cb) = progress_cb {
                    let frac = 0.15 + 0.83 * ((frame_idx + 1) as f64 / (total_frames as f64));
                    cb(frac);
                }
            }
            Ok(())
        })();

        drop(encoder_stdin);
        let enc_status = encoder_child.wait()?;
        let stderr_text = stderr_handle.join().unwrap_or_default();

        render_res?;
        if !enc_status.success() {
            anyhow::bail!("ffmpeg compositor encode failed: {}", stderr_text.trim());
        }

        if let Some(cb) = progress_cb {
            cb(1.0);
        }
        Ok(())
    }

    fn build_mixed_output_audio_wav(
        state: &VideoEditorState,
        sequence_map: &TimelineSequenceMap,
        click_times: &[f64],
    ) -> Result<Option<tempfile::NamedTempFile>> {
        if !state.export_settings.should_include_audio() {
            return Ok(None);
        }

        let sr = 48_000usize;
        let mut primary_lanes: Vec<Vec<[f32; 2]>> = Vec::new();
        for lane_idx in 0..state.audio_track_roles.len() {
            if let Ok(samples) = decode_audio_lane_f32_stereo(&state.editing_source_path, lane_idx)
            {
                primary_lanes.push(samples);
            }
        }

        let mut inserted_audio_cache: HashMap<PathBuf, Vec<[f32; 2]>> = HashMap::new();
        for clip in &state.clips {
            if let ClipSource::File(path) = &clip.source
                && !inserted_audio_cache.contains_key(path)
            {
                let samples = decode_audio_lane_f32_stereo(path, 0).unwrap_or_default();
                inserted_audio_cache.insert(path.clone(), samples);
            }
        }

        let has_clip_audio =
            !primary_lanes.is_empty() || inserted_audio_cache.values().any(|v| !v.is_empty());
        if !has_clip_audio && click_times.is_empty() {
            return Ok(None);
        }

        // Assemble compact playable-sequence stereo PCM buffer
        let total_seq_samples = (sequence_map.sequence_duration * (sr as f64)).round() as usize;
        let mut playable_pcm: Vec<[f32; 2]> = Vec::with_capacity(total_seq_samples + 64);

        for clip in &state.clips {
            let clip_frames = (clip.duration() * (sr as f64)).round() as usize;
            let src_offset = (clip.source_start * (sr as f64)).round() as usize;
            let mut segment_buf = vec![[0.0f32; 2]; clip_frames];

            match &clip.source {
                ClipSource::Primary => {
                    for (lane_idx, lane_samples) in primary_lanes.iter().enumerate() {
                        let role = state
                            .audio_track_roles
                            .get(lane_idx)
                            .cloned()
                            .unwrap_or(VideoEditorAudioTrackRole::Mixed);
                        let vol = state.export_settings.effective_volume_for_role(&role) as f32;
                        if vol <= 0.0001 {
                            continue;
                        }
                        for (i, dst) in segment_buf.iter_mut().enumerate() {
                            if let Some(&src_lr) = lane_samples.get(src_offset + i) {
                                dst[0] = (dst[0] + src_lr[0] * vol).clamp(-1.0, 1.0);
                                dst[1] = (dst[1] + src_lr[1] * vol).clamp(-1.0, 1.0);
                            }
                        }
                    }
                }
                ClipSource::File(path) => {
                    let vol = state
                        .export_settings
                        .effective_volume_for_role(&VideoEditorAudioTrackRole::Mixed)
                        as f32;
                    if vol > 0.0001
                        && let Some(file_samples) = inserted_audio_cache.get(path)
                    {
                        for (i, dst) in segment_buf.iter_mut().enumerate() {
                            if let Some(&src_lr) = file_samples.get(src_offset + i) {
                                dst[0] = (src_lr[0] * vol).clamp(-1.0, 1.0);
                                dst[1] = (src_lr[1] * vol).clamp(-1.0, 1.0);
                            }
                        }
                    }
                }
            }
            playable_pcm.extend_from_slice(&segment_buf);
        }

        // Apply pitch-preserving speed scaling (`atempo`) span-by-span
        let mut output_pcm: Vec<[f32; 2]> = if sequence_map.is_identity() {
            playable_pcm
        } else {
            let mut scaled = Vec::new();
            for span in &sequence_map.spans {
                let s0 = ((span.seq_start * (sr as f64)).round() as usize).min(playable_pcm.len());
                let s1 = ((span.seq_end() * (sr as f64)).round() as usize).min(playable_pcm.len());
                let slice = &playable_pcm[s0..s1];
                if slice.is_empty() {
                    continue;
                }
                if (span.rate - 1.0).abs() <= 1e-4 {
                    scaled.extend_from_slice(slice);
                } else {
                    let stretched = pitch_preserving_atempo_stereo(slice, span.rate)?;
                    scaled.extend_from_slice(&stretched);
                }
            }
            scaled
        };

        // Mix Studio synthesized click sound lane (already mapped to output time)
        if !click_times.is_empty() && state.cursor_settings.click_volume > 0.001 {
            let target_len = ((sequence_map.output_duration * (sr as f64)).round() as usize)
                .max(output_pcm.len());
            if output_pcm.len() < target_len {
                output_pcm.resize(target_len, [0.0, 0.0]);
            }
            let click_mono = ClickSoundSynthesizer::synthesize_mono_samples(
                click_times,
                sequence_map.output_duration,
                state.cursor_settings.click_volume,
            );
            for (dst, &c) in output_pcm.iter_mut().zip(click_mono.iter()) {
                if c.abs() > 1e-6 {
                    dst[0] = (dst[0] + c).clamp(-1.0, 1.0);
                    dst[1] = (dst[1] + c).clamp(-1.0, 1.0);
                }
            }
        }

        if output_pcm.is_empty() {
            return Ok(None);
        }

        let mut wav_file = tempfile::Builder::new()
            .prefix("snapshotty_audio_mix_")
            .suffix(".wav")
            .tempfile()?;
        let wav_bytes = encode_pcm_s16le_wav_stereo(&output_pcm, sr as u32);
        wav_file.write_all(&wav_bytes)?;
        wav_file.flush()?;
        Ok(Some(wav_file))
    }
}

// =============================================================================
// 4. StudioFlattenExporter (Post-Recording Flatten Pass)
// =============================================================================

/// Post-recording flatten pass that keeps the unflattened recording in `StudioSources`
/// (for future non-destructive Video Editor edits) and renders recorded Studio cursor
/// and camera layers onto the user-facing video file.
pub struct StudioFlattenExporter;

impl StudioFlattenExporter {
    pub fn needs_flatten(metadata: Option<&RecordingMetadata>) -> bool {
        let Some(meta) = metadata else {
            return false;
        };
        (!meta.is_cursor_baked && meta.cursor_capture.is_some()) || meta.camera_source.is_some()
    }

    pub fn flatten(
        source_path: &Path,
        output_path: &Path,
        metadata: &RecordingMetadata,
        paths: Option<&SnapshottyPaths>,
        highlight_clicks: bool,
        click_color: Color,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<()> {
        let probe = MediaProbeInfo::probe(source_path)?;
        let mut state =
            VideoEditorState::from_probe(source_path.to_path_buf(), probe, Some(metadata.clone()));
        state.snapshotty_paths = paths.cloned();
        state.cursor_settings = VideoEditorCursorSettings::recorded(
            if highlight_clicks {
                CursorClickEffect::Ripple
            } else {
                CursorClickEffect::None
            },
            click_color,
        );
        state.motion_blur_settings = VideoEditorMotionBlurSettings::disabled();
        if let Some(cam_src) = &metadata.camera_source {
            state.camera_settings = VideoEditorCameraSettings::from_recorded(cam_src);
            state.camera_source_path = paths
                .and_then(|p| {
                    RecordingMetadataStore::sidecar_path(
                        &cam_src.file_name,
                        RecordingSidecarKind::Camera,
                        p,
                    )
                })
                .filter(|p| p.is_file());
        }
        state.export_settings = ExportSettings {
            quality: ExportQuality::High,
            dimension_preset: ExportDimensionPreset::Original,
            audio_mode: AudioMode::KeepOriginal,
            ..ExportSettings::default()
        };
        state.canvas_effects = CanvasEffects::default();

        VideoEditorExporter::export(&state, output_path, progress_cb)
    }

    /// Preserves the cursor-less original inside `RecordingMetadata/StudioSources/`, renders
    /// the flattened Studio video in place, and re-associates `RecordingMetadataStore`.
    pub fn flatten_in_place(
        video_path: &Path,
        paths: &SnapshottyPaths,
        highlight_clicks: bool,
        click_color: Color,
        progress_cb: Option<&dyn Fn(f64)>,
    ) -> Result<bool> {
        let Some(mut metadata) = RecordingMetadataStore::load(video_path, paths)? else {
            return Ok(false);
        };
        if !Self::needs_flatten(Some(&metadata)) {
            return Ok(false);
        }

        if metadata.studio_source_file_name.is_none() && metadata.audio_source_file.is_none() {
            let stored = RecordingMetadataStore::store_sidecar(
                video_path,
                RecordingSidecarKind::StudioSource,
                paths,
            )?;
            if let Some(fname) = stored.file_name().and_then(|n| n.to_str()) {
                metadata.studio_source_file_name = Some(fname.to_string());
                RecordingMetadataStore::save(&metadata, video_path, paths)?;
            }
        }

        let parent = video_path.parent().unwrap_or_else(|| Path::new("."));
        let ext = video_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4");
        let temp_out = parent.join(format!(".snapshotty_flatten_{}.{ext}", Uuid::new_v4()));

        if let Err(err) = Self::flatten(
            video_path,
            &temp_out,
            &metadata,
            Some(paths),
            highlight_clicks,
            click_color,
            progress_cb,
        ) {
            let _ = fs::remove_file(&temp_out);
            return Err(err);
        }

        fs::rename(&temp_out, video_path)?;
        RecordingMetadataStore::save(&metadata, video_path, paths)?;
        Ok(true)
    }
}

// =============================================================================
// Internal Audio & Pixel Helpers
// =============================================================================

fn crop_and_scale_rgba(src: &RgbaImage, crop: Rect, out_w: u32, out_h: u32) -> RgbaImage {
    let sw = src.width() as i32;
    let sh = src.height() as i32;
    if sw <= 0 || sh <= 0 || out_w == 0 || out_h == 0 {
        return RgbaImage::new(out_w.max(1), out_h.max(1));
    }

    let raw = src.as_raw();
    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    let scale_x = crop.width / f64::from(out_w);
    let scale_y = crop.height / f64::from(out_h);

    // Output rows are independent, so they are rendered in parallel (this step dominated the time
    // of a composited export and used a single core). Every pixel is computed exactly as before.
    out.par_chunks_mut((out_w * 4) as usize)
        .enumerate()
        .for_each(|(oy, row)| {
            let oy = oy as u32;
            let v = (crop.min_y() + (f64::from(oy) + 0.5) * scale_y - 0.5) as f32;
            for ox in 0..out_w {
                let u = (crop.min_x() + (f64::from(ox) + 0.5) * scale_x - 0.5) as f32;
                let x0 = u.floor() as i32;
                let y0 = v.floor() as i32;
                let fx = u - (x0 as f32);
                let fy = v - (y0 as f32);

                let get = |x: i32, y: i32| -> [f32; 4] {
                    let cx = x.clamp(0, sw - 1) as usize;
                    let cy = y.clamp(0, sh - 1) as usize;
                    let idx = (cy * (sw as usize) + cx) * 4;
                    [
                        f32::from(raw[idx]),
                        f32::from(raw[idx + 1]),
                        f32::from(raw[idx + 2]),
                        f32::from(raw[idx + 3]),
                    ]
                };

                let c00 = get(x0, y0);
                let c10 = get(x0 + 1, y0);
                let c01 = get(x0, y0 + 1);
                let c11 = get(x0 + 1, y0 + 1);

                let dst_idx = (ox * 4) as usize;
                for ch in 0..4 {
                    let top = c00[ch] * (1.0 - fx) + c10[ch] * fx;
                    let bot = c01[ch] * (1.0 - fx) + c11[ch] * fx;
                    row[dst_idx + ch] =
                        (top * (1.0 - fy) + bot * fy).clamp(0.0, 255.0).round() as u8;
                }
            }
        });
    RgbaImage::from_raw(out_w, out_h, out).unwrap_or_else(|| RgbaImage::new(out_w, out_h))
}

fn decode_audio_lane_f32_stereo(path: &Path, lane_idx: usize) -> Result<Vec<[f32; 2]>> {
    let out = Command::new(ffmpeg_bin())
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-map",
            &format!("0:a:{lane_idx}"),
            "-vn",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-f",
            "f32le",
            "pipe:1",
        ])
        .output()?;
    if !out.status.success() {
        anyhow::bail!("audio stream 0:a:{lane_idx} not decodable");
    }
    Ok(bytes_to_stereo_f32(&out.stdout))
}

/// Builds a chained FFmpeg `atempo` filter string where every stage stays inside `[0.5, 2.0]`.
pub fn build_atempo_filter_chain(rate: f64) -> String {
    let mut rem = SpeedSegment::clamp_rate(rate);
    let mut stages = Vec::new();
    while rem > 2.0 + 1e-6 {
        stages.push("atempo=2.0".to_string());
        rem *= 0.5;
    }
    while rem < 0.5 - 1e-6 {
        stages.push("atempo=0.5".to_string());
        rem *= 2.0;
    }
    if (rem - 1.0).abs() > 1e-4 || stages.is_empty() {
        stages.push(format!("atempo={rem:.6}"));
    }
    stages.join(",")
}

use crate::studio::SpeedSegment;

fn pitch_preserving_atempo_stereo(samples: &[[f32; 2]], rate: f64) -> Result<Vec<[f32; 2]>> {
    let af = build_atempo_filter_chain(rate);
    let mut raw_in = Vec::with_capacity(samples.len() * 8);
    for &[l, r] in samples {
        raw_in.extend_from_slice(&l.to_le_bytes());
        raw_in.extend_from_slice(&r.to_le_bytes());
    }

    let mut child = Command::new(ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            "pipe:0",
            "-af",
            &af,
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn ffmpeg atempo filter")?;

    let mut stdin = child.stdin.take().context("missing atempo stdin")?;
    let mut stdout = child.stdout.take().context("missing atempo stdout")?;

    let mut out_bytes = Vec::new();
    std::thread::scope(|s| {
        s.spawn(|| {
            let _ = stdin.write_all(&raw_in);
            drop(stdin);
        });
        let _ = stdout.read_to_end(&mut out_bytes);
    });

    let status = child.wait()?;
    if !status.success() {
        anyhow::bail!("ffmpeg atempo exited with non-zero status");
    }
    Ok(bytes_to_stereo_f32(&out_bytes))
}

fn bytes_to_stereo_f32(bytes: &[u8]) -> Vec<[f32; 2]> {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|chunk| {
            let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            [l, r]
        })
        .collect()
}

fn encode_pcm_s16le_wav_stereo(samples: &[[f32; 2]], sample_rate: u32) -> Vec<u8> {
    let data_bytes_len = (samples.len() * 4) as u32;
    let riff_len = 36u32.saturating_add(data_bytes_len);
    let byte_rate = sample_rate * 4;
    let mut out = Vec::with_capacity(44 + samples.len() * 4);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // 2 channels
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes()); // block align (2ch * 2B)
    out.extend_from_slice(&16u16.to_le_bytes()); // 16-bit
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes_len.to_le_bytes());
    for &[l, r] in samples {
        let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&li.to_le_bytes());
        out.extend_from_slice(&ri.to_le_bytes());
    }
    out
}

#[allow(dead_code)]
const _: Option<ImageAlignment> = None;
#[allow(dead_code)]
const _: Option<TimelineClip> = None;
#[allow(dead_code)]
const _: Option<TimelinePlacement> = None;

#[cfg(test)]
mod render_tests {
    use super::*;
    use crate::studio::{MotionBlurEngine, ShutterPlan, ShutterTap};
    use snapshotty_core::Point;

    fn noisy(w: u32, h: u32) -> RgbaImage {
        let mut seed = 0x1234_5678_u32;
        RgbaImage::from_fn(w, h, |_, _| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            image::Rgba([seed as u8, (seed >> 8) as u8, (seed >> 16) as u8, 255])
        })
    }

    /// Straightforward single-threaded bilinear crop-and-scale, written independently.
    fn reference_crop_and_scale(src: &RgbaImage, crop: Rect, out_w: u32, out_h: u32) -> RgbaImage {
        RgbaImage::from_fn(out_w, out_h, |ox, oy| {
            let u =
                (crop.min_x() + (f64::from(ox) + 0.5) * crop.width / f64::from(out_w) - 0.5) as f32;
            let v = (crop.min_y() + (f64::from(oy) + 0.5) * crop.height / f64::from(out_h) - 0.5)
                as f32;
            let (x0, y0) = (u.floor() as i32, v.floor() as i32);
            let (fx, fy) = (u - x0 as f32, v - y0 as f32);
            let px = |x: i32, y: i32| {
                let p = src.get_pixel(
                    x.clamp(0, src.width() as i32 - 1) as u32,
                    y.clamp(0, src.height() as i32 - 1) as u32,
                );
                [
                    f32::from(p[0]),
                    f32::from(p[1]),
                    f32::from(p[2]),
                    f32::from(p[3]),
                ]
            };
            let (c00, c10, c01, c11) = (
                px(x0, y0),
                px(x0 + 1, y0),
                px(x0, y0 + 1),
                px(x0 + 1, y0 + 1),
            );
            let mut out = [0u8; 4];
            for ch in 0..4 {
                let top = c00[ch] * (1.0 - fx) + c10[ch] * fx;
                let bot = c01[ch] * (1.0 - fx) + c11[ch] * fx;
                out[ch] = (top * (1.0 - fy) + bot * fy).clamp(0.0, 255.0).round() as u8;
            }
            image::Rgba(out)
        })
    }

    #[test]
    fn parallel_crop_and_scale_matches_the_reference_pixel_for_pixel() {
        let src = noisy(97, 61);
        for (crop, w, h) in [
            (Rect::new(10.0, 5.0, 40.0, 30.0), 80, 60),
            (Rect::new(0.0, 0.0, 97.0, 61.0), 33, 17),
            (Rect::new(60.0, 40.0, 37.0, 21.0), 101, 7),
        ] {
            assert_eq!(
                crop_and_scale_rgba(&src, crop, w, h),
                reference_crop_and_scale(&src, crop, w, h)
            );
        }
    }

    #[test]
    fn shutter_blur_is_deterministic_across_threads() {
        let src = noisy(64, 48);
        let tap = |dx: f32, weight: f32| ShutterTap {
            uv_min_x: dx,
            uv_min_y: 0.0,
            uv_span_x: 1.0,
            uv_span_y: 1.0,
            weight,
        };
        let plan = ShutterPlan {
            taps: vec![tap(-0.01, 1.0), tap(0.0, 1.0), tap(0.01, 1.0)],
            max_corner_travel_px: 5.0,
            pan_velocity_px: Point::new(5.0, 0.0),
            pan_angle_radians: 0.0,
            zoom_delta_ratio: 0.0,
            zoom_center_normalized: Point::new(0.5, 0.5),
        };
        assert!(plan.is_active());
        let a = MotionBlurEngine::render_zoomed_with_shutter_blur(&src, (64, 48), &plan);
        let b = MotionBlurEngine::render_zoomed_with_shutter_blur(&src, (64, 48), &plan);
        assert_eq!(
            a, b,
            "rows are rendered in parallel but the result must not depend on it"
        );
        assert_eq!((a.width(), a.height()), (64, 48));
        assert_ne!(a, src, "the blur actually blurred");
    }
}
