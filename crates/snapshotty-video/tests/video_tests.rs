use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use image::{Rgba, RgbaImage};
use snapshotty_annotate::{BackgroundStyle, CanvasEffects, GradientPreset};
use snapshotty_core::{Color, Point, Rect, Size, SnapshottyPaths};
use snapshotty_db::{
    MouseSample, RecordedClick, RecordedClickButton, RecordedClickPhase, RecordedCursorChange,
    RecordingCameraSource, RecordingCoordinateSpace, RecordingCursorCapture, RecordingMetadata,
    RecordingMetadataStore, RecordingSidecarKind, RecordingTimeRange,
};
use snapshotty_video::{
    AudioMode, AutoFocusSettings, CameraHiddenRange, CameraLayer, CameraShape, CaptionPosition,
    CaptionRenderer, CaptionSegment, ClipSource, CursorClickEffect, CursorLayer, EditorAction,
    ExportQuality, ExportSettings, MediaProbeInfo, MotionBlurEngine,
    RecordingAudioCompatibilityExporter, SpeedSegment, StudioFlattenExporter, TimelineClip,
    TimelineSequence, TimelineViewport, VideoEditorAudioTrackRole, VideoEditorAutoFocusEngine,
    VideoEditorCameraSettings, VideoEditorCaptionSettings, VideoEditorCaptions,
    VideoEditorCursorResolver, VideoEditorCursorSettings, VideoEditorExporter,
    VideoEditorMotionBlurSettings, VideoEditorSessionStore, VideoEditorSourceTimeMapping,
    VideoEditorState, ZoomCalculator, ZoomSegment, ZoomType,
};

fn generate_synthetic_mp4(path: &Path, duration_sec: f64, width: u32, height: u32, fps: u32) {
    let status = Command::new("/usr/bin/ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={duration_sec}:size={width}x{height}:rate={fps}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:duration={duration_sec}:sample_rate=48000"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-movflags",
            "+faststart",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        status.status.success(),
        "synthetic mp4 generation failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn generate_multitrack_mov(path: &Path, duration_sec: f64) {
    let status = Command::new("/usr/bin/ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={duration_sec}:size=320x240:rate=30"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=330:duration={duration_sec}:sample_rate=48000"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=660:duration={duration_sec}:sample_rate=48000"),
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        status.status.success(),
        "multitrack mov generation failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

fn make_studio_metadata(duration_sec: f64) -> RecordingMetadata {
    let steps = (duration_sec * 60.0).round() as usize;
    let mut mouse_samples = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = (i as f64) / 60.0;
        let progress = (t / duration_sec.max(0.1)).clamp(0.0, 1.0);
        mouse_samples.push(MouseSample {
            time: t,
            normalized_x: 0.15 + 0.70 * progress,
            normalized_y: 0.25 + 0.50 * (progress * std::f64::consts::PI).sin(),
            is_inside_capture: true,
        });
    }

    let mut meta = RecordingMetadata::new(Size::new(320.0, 240.0), 60, mouse_samples);
    meta.is_cursor_baked = false;
    meta.cursor_capture = Some(RecordingCursorCapture {
        images_folder_name: None,
        images: Vec::new(),
        appearance: vec![RecordedCursorChange {
            time: 0.0,
            image_id: None,
            is_hidden: false,
        }],
        clicks: vec![
            RecordedClick {
                time: 0.35,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Down,
                normalized_x: 0.25,
                normalized_y: 0.45,
            },
            RecordedClick {
                time: 0.45,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Up,
                normalized_x: 0.25,
                normalized_y: 0.45,
            },
            // Rapid second click 30ms later (< 60ms) to verify click-sound merging
            RecordedClick {
                time: 0.38,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Down,
                normalized_x: 0.26,
                normalized_y: 0.46,
            },
            RecordedClick {
                time: 0.48,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Up,
                normalized_x: 0.26,
                normalized_y: 0.46,
            },
        ],
    });
    meta
}

#[test]
fn three_axis_timeline_split_trim_delete_reorder_project_speed_and_subtitles() {
    let probe = MediaProbeInfo {
        duration_seconds: 10.0,
        natural_size: Size::new(1280.0, 720.0),
        frame_rate: 30.0,
        audio_track_ids: vec![1],
        is_gif: false,
        gif_frame_count: 0,
        file_size_bytes: 1_000_000,
    };
    let mut state = VideoEditorState::from_probe(PathBuf::from("/tmp/primary.mp4"), probe, None);
    assert_eq!(state.clips.len(), 1);
    let initial_id = state.clips[0].id;
    assert!(!state.delete_clip(initial_id), "never leave timeline empty");

    // Split at 4.0s and 7.0s -> 3 clips: [0..4], [4..7], [7..10]
    let (c0, c1_before_second_split) = state.split_clip_at(4.0).expect("split at 4s");
    let (c1, c2) = state.split_clip_at(7.0).expect("split at 7s");
    assert_ne!(c1_before_second_split, c1);
    assert_eq!(c0, state.clips[0].id);
    assert_eq!(c1, state.clips[1].id);
    assert_eq!(c2, state.clips[2].id);
    assert_eq!(state.clips.len(), 3);

    // Non-destructive trim of first clip [0..4] -> active [1.0..3.5], slot stays [0..4]
    assert!(state.trim_clip(c0, Some(1.0), Some(3.5)));
    assert!((state.clips[0].slot_duration() - 4.0).abs() < 1e-6);
    assert!((state.clips[0].duration() - 2.5).abs() < 1e-6);
    assert!((state.clips[0].leading_trim() - 1.0).abs() < 1e-6);
    assert!((state.clips[0].trailing_trim() - 0.5).abs() < 1e-6);

    // Structural duration remains 10.0s, while compact playable duration is 2.5 + 3.0 + 3.0 = 8.5s
    assert!((state.timeline_duration() - 10.0).abs() < 1e-6);
    assert!((state.playable_duration() - 8.5).abs() < 1e-6);

    // Snapping & inward 600-timescale quantization across trimmed-out edges
    let placements = state.placements();
    let snapped_lead = TimelineSequence::normalized_timeline_time(0.2, &placements);
    assert!(
        (1.0..3.5).contains(&snapped_lead),
        "snapped leading trim {snapped_lead} must land inside active material"
    );
    let snapped_gap = TimelineSequence::normalized_timeline_time(3.6, &placements);
    assert!(
        TimelineSequence::active_placement_at(snapped_gap, &placements).is_some(),
        "snapped gap {snapped_gap} must land on active material"
    );

    // Off-grid trim point quantization check (e.g. 1.0009s must never round below 1.0009s)
    state.trim_clip(c0, Some(1.0009), Some(3.5));
    let placements_offgrid = state.placements();
    let q = TimelineSequence::active_timeline_time(1.0009, &placements_offgrid);
    assert!(
        TimelineSequence::active_placement_at(q, &placements_offgrid).is_some(),
        "600-timescale inward quantization landed outside active material: {q}"
    );
    state.trim_clip(c0, Some(1.0), Some(3.5));

    // Structural -> Playable projection skips trimmed-out slot [3.5..4.0] and [0..1.0]!
    // Structural [0.5..5.0] covers active [1.0..3.5] of c0 (playable [0.0..2.5])
    // AND active [4.0..5.0] of c1 (playable [2.5..3.5]), abutting into [0.0..3.5]!
    let projected = TimelineSequence::project_clips(0.5..=5.0, &state.clips);
    assert_eq!(projected.len(), 1);
    assert!((projected[0].start - 0.0).abs() < 1e-4);
    assert!((projected[0].end - 3.5).abs() < 1e-4);

    // Delete middle clip c1 [4..7] -> ripples c2 left! Now clips are [c0 (slot 4s, play 2.5s), c2 (slot 3s, play 3.0s)]
    assert!(state.delete_clip(c1));
    assert_eq!(state.clips.len(), 2);
    assert!((state.timeline_duration() - 7.0).abs() < 1e-6);
    assert!((state.playable_duration() - 5.5).abs() < 1e-6);

    // Reorder: move c2 before c0 -> [c2 (source 7..10), c0 (source 1.0..3.5)]
    assert!(state.move_clip(c2, 0));
    assert_eq!(state.clips[0].id, c2);
    assert_eq!(state.clips[1].id, c0);

    // Add non-overlapping SpeedSegment at structural [0.0..2.0] @ 2.0x (playable [0.0..2.0] -> 1.0s output)
    let sp1 = state.add_speed_range(0.0..=2.0, 2.0).expect("speed 1");
    // Overlapping midpoint is rejected or clamped so segments never overlap
    let sp2 = state
        .add_speed_range(1.5..=3.5, 4.0)
        .expect("speed 2 clamped");
    assert!(state.speeds_are_non_overlapping());
    let _ = (sp1, sp2);

    // Reset speeds to test exact TimelineSequenceMap math with one 2x block on [0..2.0]
    state.speed_segments = vec![SpeedSegment::new(0.0, 2.0, 2.0)];
    let seq_map = state.sequence_map();
    // Playable = 5.5s; [0..2.0] @ 2x -> 1.0s, [2.0..5.5] @ 1x -> 3.5s => total output = 4.5s
    assert!((seq_map.sequence_duration - 5.5).abs() < 1e-4);
    assert!((seq_map.output_duration - 4.5).abs() < 1e-4);
    assert!((seq_map.to_output(2.0) - 1.0).abs() < 1e-4);
    assert!((seq_map.to_sequence(1.0) - 2.0).abs() < 1e-4);
    assert!((seq_map.rate_at_sequence(1.0) - 2.0).abs() < 1e-4);
    assert!((seq_map.rate_at_sequence(3.0) - 1.0).abs() < 1e-4);

    // Subtitle cue mapping across cuts, reorders, and speeds:
    // Current playable order:
    //   placement 0: c2 = source [7.0..10.0] -> playable [0.0..3.0] -> output [0.0..2.0] (first 2s @ 2x = 1s, next 1s @ 1x = 1s)
    //   placement 1: c0 = source [1.0..3.5]  -> playable [3.0..5.5] -> output [2.0..4.5]
    // Source captions:
    //   1) [4.5..6.5] "Dropped in cut" -> completely inside deleted c1 -> DROPPED!
    //   2) [2.0..8.0] "Bisected across cut & reorder" -> appears in c2 [7..8] (output [0.0..0.5]) AND c0 [2..3.5] (output [3.0..4.5]) -> 2 CUES!
    state.set_captions(VideoEditorCaptions::new(
        vec![
            CaptionSegment::new(4.5, 6.5, "Dropped in cut"),
            CaptionSegment::new(2.0, 8.0, "Bisected <cue> & test"),
        ],
        VideoEditorCaptionSettings::default(),
    ));
    let cues = state.output_subtitle_cues();
    assert_eq!(cues.len(), 2, "expected 2 cues, got {cues:?}");
    assert!((cues[0].start - 0.0).abs() < 1e-3);
    assert!((cues[0].end - 0.5).abs() < 1e-3);
    assert!((cues[1].start - 3.0).abs() < 1e-3);
    assert!((cues[1].end - 4.5).abs() < 1e-3);

    let srt = state.export_srt();
    assert!(srt.contains("00:00:00,000 --> 00:00:00,500"));
    assert!(srt.contains("00:00:03,000 --> 00:00:04,500"));
    assert!(!srt.contains("Dropped in cut"));

    let vtt = state.export_vtt();
    assert!(vtt.starts_with("WEBVTT\n\n"));
    assert!(vtt.contains("00:00:00.000 --> 00:00:00.500"));
    assert!(vtt.contains("Bisected &lt;cue> &amp; test"));

    // Also verify back-to-back cue merging across an untouched split!
    let mut split_state = VideoEditorState::from_probe(
        PathBuf::from("/tmp/merge_sub.mp4"),
        MediaProbeInfo {
            duration_seconds: 6.0,
            natural_size: Size::new(640.0, 360.0),
            frame_rate: 30.0,
            audio_track_ids: vec![1],
            is_gif: false,
            gif_frame_count: 0,
            file_size_bytes: 500_000,
        },
        None,
    );
    split_state.split_clip_at(3.0).expect("split at 3s");
    split_state.add_caption(1.0, 5.0, "Continuous sentence across split");
    let merged_cues = split_state.output_subtitle_cues();
    assert_eq!(
        merged_cues.len(),
        1,
        "abutting split halves of the same caption must merge back into 1 cue"
    );
    assert!((merged_cues[0].start - 1.0).abs() < 1e-3);
    assert!((merged_cues[0].end - 5.0).abs() < 1e-3);

    // Verify TimelineViewport zoom/pan/render_range
    let mut vp = TimelineViewport::new(500.0, 10.0);
    assert_eq!(vp.effective_max_zoom(), 10.0); // min 1s visible -> max 10x on 10s video
    vp.zoom_in(5.0);
    assert!((vp.zoom_level - 1.5).abs() < 1e-6);
    vp.zoom_at_cursor(2.0, 250.0);
    assert!((vp.zoom_level - 3.0).abs() < 1e-6);
    let rr = vp.render_range();
    assert!(*rr.start() <= vp.scroll_offset);
    assert!(*rr.end() >= (vp.scroll_offset + vp.viewport_width).min(vp.content_width()));
}

#[test]
fn autofocus_engine_smoothing_outside_capture_fallback_quality_and_cut_remapping() {
    let samples = vec![
        MouseSample {
            time: 0.0,
            normalized_x: 0.20,
            normalized_y: 0.20,
            is_inside_capture: true,
        },
        MouseSample {
            time: 0.5,
            normalized_x: 0.22,
            normalized_y: 0.22,
            is_inside_capture: true,
        },
        // Cursor leaves capture bounds wildly toward bottom-right -> must hold last visible (0.22, 0.22)!
        MouseSample {
            time: 1.0,
            normalized_x: 0.99,
            normalized_y: 0.99,
            is_inside_capture: false,
        },
        MouseSample {
            time: 1.5,
            normalized_x: 0.99,
            normalized_y: 0.99,
            is_inside_capture: false,
        },
        // Cursor re-enters capture at (0.80, 0.75)
        MouseSample {
            time: 2.0,
            normalized_x: 0.80,
            normalized_y: 0.75,
            is_inside_capture: true,
        },
        MouseSample {
            time: 3.0,
            normalized_x: 0.80,
            normalized_y: 0.75,
            is_inside_capture: true,
        },
    ];
    let metadata = RecordingMetadata {
        version: RecordingMetadata::CURRENT_VERSION,
        coordinate_space: RecordingCoordinateSpace::TopLeftNormalized,
        capture_size: Size::new(1920.0, 1080.0),
        samples_per_second: 60,
        mouse_samples: samples,
        audio_source_file: None,
        audio_source_track_roles: Vec::new(),
        audio_source_tracks: Vec::new(),
        cursor_capture: None,
        is_cursor_baked: true,
        camera_source: None,
        studio_source_file_name: None,
    };

    let seg = ZoomSegment::new(0.0, 3.0, 2.0, Point::new(0.5, 0.5), ZoomType::Auto)
        .with_auto_focus(
            AutoFocusSettings::DEFAULT_FOLLOW_SPEED,
            AutoFocusSettings::DEFAULT_FOCUS_MARGIN,
        );

    let path = VideoEditorAutoFocusEngine::build_path(&metadata, &seg);
    assert!(
        path.len() >= 100,
        "expected >=60Hz resampled path, got {}",
        path.len()
    );

    // At t = 1.4s (while outside capture), center must stay anchored near (0.25, 0.25), NOT drift toward (0.75, 0.75)!
    let (outside_center, _) = VideoEditorAutoFocusEngine::sample_state(1.4, &path);
    assert!(
        outside_center.x < 0.35 && outside_center.y < 0.35,
        "outside-capture fallback failed: center drifted to {outside_center:?}"
    );

    // By t = 3.0s (after re-entering at (0.80, 0.75)), center must settle near clamped (0.75, 0.75)
    let (end_center, _) = VideoEditorAutoFocusEngine::sample_state(3.0, &path);
    assert!(
        end_center.x > 0.60 && end_center.y > 0.60,
        "camera did not follow re-entered cursor: {end_center:?}"
    );

    let quality = VideoEditorAutoFocusEngine::evaluate_path_quality(&metadata, &seg, &path, 0.25);
    assert_eq!(quality.sample_count, 6);
    assert!(quality.visibility_rate > 0.5);
    assert!(quality.mean_error.is_finite());

    // Verify transition duration clamping (0.15..=0.75, max 45% of segment)
    assert!((ZoomCalculator::transition_duration(0.90, 4.0) - 0.75).abs() < 1e-6);
    assert!((ZoomCalculator::transition_duration(0.60, 1.0) - 0.45).abs() < 1e-6);
    assert!((ZoomCalculator::ease_in_out_cubic(0.5) - 0.5).abs() < 1e-6);

    // Verify clip-order remapping does NOT interpolate across reordered seams or inserted clips!
    let clip_late = TimelineClip::new(ClipSource::Primary, 3.0, 2.5, Some(3.0), None, None);
    let clip_inserted = TimelineClip::from_file(PathBuf::from("/tmp/ext.mp4"), 1.0);
    let clip_early = TimelineClip::new(ClipSource::Primary, 3.0, 0.0, Some(0.5), None, None);
    let playable = TimelineSequence::playable_layout(&[clip_late, clip_inserted, clip_early]);
    let remapped = VideoEditorAutoFocusEngine::remap_to_playable_sequence(&path, &playable);

    // During clip_late [0.0..0.5], camera is near (0.75, 0.75)
    // During clip_inserted [0.5..1.5], camera holds clip_late's end center (~0.75, 0.75) without interpolating to (0.25, 0.25)!
    // Immediately at clip_early [1.5..2.0], camera steps cleanly to (~0.25, 0.25)!
    let (mid_inserted, _) = VideoEditorAutoFocusEngine::sample_state(1.0, &remapped);
    let (after_seam, _) = VideoEditorAutoFocusEngine::sample_state(1.55, &remapped);
    assert!(
        mid_inserted.x > 0.60,
        "inserted clip should hold last primary center, got {mid_inserted:?}"
    );
    assert!(
        after_seam.x < 0.35,
        "primary clip after seam should immediately adopt its own source path, got {after_seam:?}"
    );
}

#[test]
fn studio_cursor_smoothing_idle_fade_ripple_camera_hidden_fade_and_motion_blur() {
    // 1. Bidirectional zero-lag cursor smoothing: symmetric triangle peak at t = 0.50s stays centered at t = 0.50s!
    let mut raw_samples = Vec::new();
    for i in 0..=50 {
        let t = (i as f64) * 0.02; // 0.0 .. 1.0s
        let x = 1.0 - ((t - 0.5).abs() * 2.0); // peak 1.0 at t = 0.50s
        raw_samples.push(MouseSample {
            time: t,
            normalized_x: x,
            normalized_y: 0.5,
            is_inside_capture: true,
        });
    }
    // Hold idle from 1.0s to 4.0s
    for i in 51..=200 {
        let t = (i as f64) * 0.02;
        raw_samples.push(MouseSample {
            time: t,
            normalized_x: 0.0,
            normalized_y: 0.5,
            is_inside_capture: true,
        });
    }

    let capture = RecordingCursorCapture {
        images_folder_name: None,
        images: Vec::new(),
        appearance: Vec::new(),
        clicks: vec![
            RecordedClick {
                time: 0.20,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Down,
                normalized_x: 0.4,
                normalized_y: 0.5,
            },
            RecordedClick {
                time: 0.30,
                button: RecordedClickButton::Left,
                phase: RecordedClickPhase::Up,
                normalized_x: 0.4,
                normalized_y: 0.5,
            },
        ],
    };
    let cursor_settings = VideoEditorCursorSettings {
        show: true,
        size: 1.5,
        smoothing: 1.0, // max tau = 120ms
        hide_when_idle: true,
        idle_delay: 1.0, // idle after 1.0s -> fades over [2.0s .. 2.2s]
        always_use_arrow: true,
        click_effect: CursorClickEffect::Ripple,
        click_color: Color::rgba(1.0, 0.2, 0.2, 0.8),
        click_sound: true,
        click_volume: 0.8,
    };

    let resolver = VideoEditorCursorResolver::new(raw_samples, capture, cursor_settings.clone());
    // Find peak time in smoothed samples: zero-lag forward-backward filter keeps peak right at index 25 (t = 0.50s)!
    let (peak_idx, peak_sample) = resolver
        .samples
        .iter()
        .take(51)
        .enumerate()
        .max_by(|a, b| a.1.normalized_x.total_cmp(&b.1.normalized_x))
        .unwrap();
    assert_eq!(
        peak_idx, 25,
        "zero-lag filter shifted peak index to {peak_idx}"
    );
    assert!(
        peak_sample.normalized_x < 0.99,
        "smoothing should attenuate sharp cusp"
    );

    // Idle fade check: last movement at 1.0s, idle_delay = 1.0s -> fade window [2.0s, 2.2s]
    assert!((resolver.idle_opacity(1.95) - 1.0).abs() < 1e-4);
    assert!((resolver.idle_opacity(2.10) - 0.5).abs() < 1e-2);
    assert!((resolver.idle_opacity(2.25) - 0.0).abs() < 1e-4);

    // Click ripple active at t = 0.30s (0.10s into 0.45s pulse)
    let resolved_at_click = resolver.resolve(0.30).expect("cursor visible at 0.30s");
    assert_eq!(resolved_at_click.pulses.len(), 1);
    assert!((resolved_at_click.pulses[0].progress - (0.10 / 0.45)).abs() < 1e-3);

    // Render CursorLayer via Cairo onto transparent RGBA canvas and confirm pixels are drawn
    let mut meta = RecordingMetadata::new(Size::new(320.0, 240.0), 50, resolver.samples.clone());
    meta.is_cursor_baked = false;
    meta.cursor_capture = Some(resolver.capture.clone());
    let cursor_layer = CursorLayer::from_metadata(
        &meta,
        cursor_settings,
        VideoEditorSourceTimeMapping::identity(),
        VideoEditorMotionBlurSettings::default(),
        None,
    )
    .expect("cursor layer");
    let blank = RgbaImage::new(320, 240);
    let rendered_cursor = cursor_layer
        .render_onto_rgba(&blank, 0.30, 1.0 / 30.0)
        .expect("render cursor");
    let non_zero = snapshotty_video::studio::count_non_transparent_pixels(&rendered_cursor);
    assert!(
        non_zero > 50,
        "expected cursor + ripple pixels, got {non_zero}"
    );

    // 2. Camera 0.2s hidden-range fade & 9-anchor 32pt snap + gap skipping
    let cam_src = RecordingCameraSource {
        file_name: "cam.mp4".into(),
        natural_size: Size::new(640.0, 360.0),
        is_mirrored: true,
        shape: "circle".into(),
        normalized_frame: Rect::new(0.75, 0.70, 0.20, 0.20),
        point_size: Size::new(200.0, 200.0),
        gaps: vec![RecordingTimeRange {
            start: 4.0,
            end: 4.5,
        }],
    };
    let cam_settings = VideoEditorCameraSettings::from_recorded(&cam_src)
        .adding_hidden_range(CameraHiddenRange::new(1.0, 2.0));
    assert!((cam_settings.visibility_at_source(0.5) - 1.0).abs() < 1e-6);
    assert!((cam_settings.visibility_at_source(0.9) - 0.5).abs() < 1e-6); // 0.1s before 1.0 -> 50%
    assert!((cam_settings.visibility_at_source(1.5) - 0.0).abs() < 1e-6); // inside [1.0, 2.0) -> 0%
    assert!((cam_settings.visibility_at_source(2.1) - 0.5).abs() < 1e-6); // 0.1s after 2.0 -> 50%
    assert!((cam_settings.visibility_at_source(2.3) - 1.0).abs() < 1e-6);
    assert!(VideoEditorCameraSettings::is_in_recorded_gap(&cam_src, 4.2));

    let (_, snapped_anchor) = VideoEditorCameraSettings::dragged_placement(
        Point::new(0.85, 0.85),
        Point::new(120.0, 120.0),
        Size::new(1000.0, 600.0),
        Size::new(160.0, 160.0),
        VideoEditorCameraSettings::DEFAULT_EDGE_INSET_FRACTION,
        VideoEditorCameraSettings::SNAP_THRESHOLD_PT,
    );
    assert_eq!(snapped_anchor, Some(Point::new(1.0, 1.0)));

    let cam_layer = CameraLayer::new(
        cam_settings,
        cam_src,
        VideoEditorSourceTimeMapping::identity(),
    );
    let mut cam_canvas = cairo::ImageSurface::create(cairo::Format::ARgb32, 320, 240).unwrap();
    {
        let cr = cairo::Context::new(&cam_canvas).unwrap();
        let green_cam = RgbaImage::from_pixel(120, 120, Rgba([20, 220, 80, 255]));
        // Hidden at 1.5s -> draws nothing
        cam_layer
            .draw_at_source_time(&cr, &green_cam, 1.5, Rect::new(0.0, 0.0, 320.0, 240.0))
            .unwrap();
    }
    let hidden_out =
        snapshotty_annotate::background::cairo_surface_to_rgba(&mut cam_canvas).unwrap();
    assert_eq!(
        snapshotty_video::studio::count_non_transparent_pixels(&hidden_out),
        0
    );

    // 3. Motion blur directional velocity kernel & shutter blur
    let mb = VideoEditorMotionBlurSettings::default();
    assert!((mb.effective_camera_strength() - 0.65).abs() < 1e-6);
    assert!((mb.effective_cursor_strength() - 0.65).abs() < 1e-6);

    let kernel = MotionBlurEngine::directional_velocity_kernel(Point::new(24.0, 0.0), 0.8);
    assert!(kernel.len() >= 5);
    let weight_sum: f64 = kernel.iter().map(|t| t.weight).sum();
    assert!((weight_sum - 1.0).abs() < 1e-5);

    let mut sharp_dot = RgbaImage::new(64, 32);
    sharp_dot.put_pixel(32, 16, Rgba([255, 255, 255, 255]));
    let blurred_dot =
        MotionBlurEngine::apply_directional_velocity_blur(&sharp_dot, Point::new(20.0, 0.0), 0.8);
    assert!(
        blurred_dot.get_pixel(29, 16)[3] > 0 && blurred_dot.get_pixel(35, 16)[3] > 0,
        "directional velocity blur must spread horizontal streak across neighboring pixels"
    );

    // 4. Caption outline vs pill mode
    let mut cap_renderer = CaptionRenderer::new();
    let outline_settings = VideoEditorCaptionSettings {
        background_opacity: 0.10, // < 0.20 -> outline mode!
        ..Default::default()
    };
    assert!(outline_settings.uses_text_outline());
    let cap_img = cap_renderer
        .render_caption_box(
            "Outline Caption Test",
            &outline_settings,
            Size::new(640.0, 360.0),
        )
        .unwrap()
        .expect("rendered caption box");
    assert!(cap_img.width() > 20 && cap_img.height() > 10);
}

#[test]
fn undo_redo_50_entry_cap_and_nested_undo_groups() {
    let probe = MediaProbeInfo {
        duration_seconds: 20.0,
        natural_size: Size::new(1280.0, 720.0),
        frame_rate: 30.0,
        audio_track_ids: vec![1],
        is_gif: false,
        gif_frame_count: 0,
        file_size_bytes: 2_000_000,
    };
    let mut state = VideoEditorState::from_probe(PathBuf::from("/tmp/undo.mp4"), probe, None);
    assert!(!state.has_unsaved_changes);

    // Empty group pushes nothing
    state.begin_undo_group();
    assert!(state.end_undo_group().is_none());
    assert_eq!(state.undo_stack_len(), 0);

    // Nested group combining split + zoom + speed + background into ONE EditorAction::Group
    state.begin_undo_group();
    state.split_clip_at(10.0).expect("split");
    state.begin_undo_group(); // nested level 2
    state.add_zoom_segment(ZoomSegment::new(
        2.0,
        3.0,
        2.5,
        Point::new(0.4, 0.6),
        ZoomType::Manual,
    ));
    state.add_speed_range(12.0..=16.0, 2.0).expect("speed");
    let fx = CanvasEffects {
        background: BackgroundStyle::Gradient(GradientPreset::BluePurple),
        padding: 24.0,
        ..Default::default()
    };
    state.set_canvas_effects(fx);
    // While group is open, undo() must be ignored!
    assert!(!state.undo());
    assert!(state.end_undo_group().is_none(), "inner end returns None");
    let grouped = state.end_undo_group().expect("outer end returns Group");
    assert!(matches!(grouped, EditorAction::Group(_)));
    assert_eq!(state.undo_stack_len(), 1);
    assert!(state.has_unsaved_changes);
    assert_eq!(state.clips.len(), 2);
    assert_eq!(state.zoom_segments.len(), 1);
    assert_eq!(state.speed_segments.len(), 1);

    // Single undo reverts ALL 4 edits atomically back to clean baseline!
    assert!(state.undo());
    assert_eq!(state.clips.len(), 1);
    assert!(state.zoom_segments.is_empty());
    assert!(state.speed_segments.is_empty());
    assert_eq!(state.canvas_effects.background, BackgroundStyle::None);
    assert!(!state.has_unsaved_changes);

    // Single redo restores ALL 4 edits!
    assert!(state.redo());
    assert_eq!(state.clips.len(), 2);
    assert_eq!(state.zoom_segments.len(), 1);
    assert_eq!(state.speed_segments.len(), 1);
    assert!(state.has_unsaved_changes);

    // Push 60 individual actions and verify 50-entry stack cap
    for i in 0..60 {
        state.add_caption(
            f64::from(i) * 0.2,
            f64::from(i) * 0.2 + 0.15,
            format!("Cap {i}"),
        );
    }
    assert_eq!(
        state.undo_stack_len(),
        VideoEditorState::MAX_UNDO_STACK_SIZE
    );
}

#[test]
fn session_store_round_trip_private_snapshot_and_promotion_move() {
    let dir = tempfile::tempdir().unwrap();
    let sessions_root = dir.path().join("VideoEditorSessions");
    let store = VideoEditorSessionStore::new(sessions_root);

    let temp_capture_path = dir.path().join("temp_capture.mp4");
    generate_synthetic_mp4(&temp_capture_path, 2.0, 320, 240, 30);
    let original_master_bytes = std::fs::read(&temp_capture_path).unwrap();

    let mut state =
        VideoEditorState::open_with_session_store(&temp_capture_path, Some(&store), None).unwrap();
    let clip0 = state.clips[0].id;
    assert!(state.trim_clip(clip0, Some(0.2), Some(1.4)));
    state.add_zoom_segment(ZoomSegment::new(
        0.3,
        0.8,
        2.0,
        Point::new(0.5, 0.5),
        ZoomType::Manual,
    ));
    state.add_caption(0.2, 1.2, "Persisted session caption");

    // In-place save exports the trimmed/zoomed video to `temp_capture_path` AND stores
    // the untouched original 2.0s master inside `VideoEditorSessions/<sha256>/source.mp4`!
    VideoEditorExporter::save_in_place_with_session(&mut state, &store, None).unwrap();
    assert!(!state.has_unsaved_changes);

    let rendered_probe = MediaProbeInfo::probe(&temp_capture_path).unwrap();
    assert!(
        (rendered_probe.duration_seconds - 1.2).abs() < 0.25,
        "rendered file should be ~1.2s, got {}",
        rendered_probe.duration_seconds
    );

    // Reopen `temp_capture_path` -> restores 100% of recipe + 2.0s unrendered private master!
    let reopened =
        VideoEditorState::open_with_session_store(&temp_capture_path, Some(&store), None).unwrap();
    assert_eq!(reopened.zoom_segments.len(), 1);
    assert_eq!(reopened.captions.segments.len(), 1);
    assert!((reopened.duration - 2.0).abs() < 0.2);
    let saved_snapshot_bytes = std::fs::read(&reopened.editing_source_path).unwrap();
    assert_eq!(
        saved_snapshot_bytes, original_master_bytes,
        "private source snapshot must be byte-identical to original unrendered recording"
    );

    // Promote `temp_capture_path` -> `final_export.mp4` and move session association
    let promoted_path = dir.path().join("final_export.mp4");
    std::fs::rename(&temp_capture_path, &promoted_path).unwrap();
    assert!(
        store
            .move_session(&temp_capture_path, &promoted_path)
            .unwrap()
    );
    assert!(store.load(&temp_capture_path).is_none());

    let loaded_promoted = store
        .load(&promoted_path)
        .expect("session moved to promoted path");
    assert_eq!(loaded_promoted.zoom_segments.len(), 1);
    assert!(loaded_promoted.source_snapshot_path.is_file());

    // Cleanup keeps active `promoted_path` and removes nothing; then empty active set sweeps it
    let mut active = HashSet::new();
    active.insert(promoted_path.clone());
    assert_eq!(store.cleanup_keeping(&active).unwrap(), 0);
    assert!(store.load(&promoted_path).is_some());

    assert_eq!(store.cleanup_keeping(&HashSet::new()).unwrap(), 1);
    assert!(store.load(&promoted_path).is_none());
}

#[test]
fn end_to_end_exporter_mp4_with_splits_zoom_speed_background_cursor_caption_and_audio_compat() {
    let dir = tempfile::tempdir().unwrap();
    let paths = SnapshottyPaths::from_roots(
        dir.path().join("config"),
        dir.path().join("data"),
        dir.path().join("state"),
    );

    let input_mp4 = dir.path().join("studio_input.mp4");
    generate_synthetic_mp4(&input_mp4, 2.4, 320, 240, 30);

    // Also create a camera sidecar video so Studio camera overlay + 0.2s hidden fade is exercised end-to-end!
    let raw_cam_mp4 = dir.path().join("raw_cam.mp4");
    generate_synthetic_mp4(&raw_cam_mp4, 2.4, 160, 120, 30);
    let stored_cam =
        RecordingMetadataStore::store_sidecar(&raw_cam_mp4, RecordingSidecarKind::Camera, &paths)
            .unwrap();

    let mut studio_meta = make_studio_metadata(2.4);
    studio_meta.camera_source = Some(RecordingCameraSource {
        file_name: stored_cam
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string(),
        natural_size: Size::new(160.0, 120.0),
        is_mirrored: true,
        shape: "circle".into(),
        normalized_frame: Rect::new(0.72, 0.68, 0.22, 0.22),
        point_size: Size::new(70.0, 70.0),
        gaps: Vec::new(),
    });
    RecordingMetadataStore::save(&studio_meta, &input_mp4, &paths).unwrap();

    let mut state = VideoEditorState::open(&input_mp4, Some(&paths)).unwrap();
    assert!(state.has_editable_cursor());
    assert!(state.has_editable_camera());

    // 1. Offline transcript fallback smoke check on the synthetic 440Hz sine audio!
    let generated_caps = state.generate_captions().unwrap();
    assert!(
        generated_caps >= 1,
        "audio energy fallback must detect active sine audio"
    );

    // 2. Configure split clips + trim: split at 1.2s, trim first clip to [0.2..1.2] (1.0s) + second [1.2..2.2] (1.0s) => 2.0s playable
    let (c0, c1) = state.split_clip_at(1.2).expect("split at 1.2s");
    assert!(state.trim_clip(c0, Some(0.2), Some(1.2)));
    assert!(state.trim_clip(c1, Some(1.2), Some(2.2)));
    assert!((state.playable_duration() - 2.0).abs() < 1e-3);

    // 3. Add Auto Follow-Mouse ZoomSegment [0.3..1.5]
    let zoom_seg = ZoomSegment::new(0.3, 1.2, 2.2, Point::new(0.5, 0.5), ZoomType::Auto);
    state.add_zoom_segment(zoom_seg);

    // 4. Add 2.0x SpeedSegment on structural [1.2..2.2] (playable [1.0..2.0] @ 2x -> 0.5s; total output = 1.5s!)
    state.add_speed_range(1.2..=2.2, 2.0).expect("add 2x speed");
    assert!((state.output_duration() - 1.5).abs() < 1e-2);

    // 5. Add Gradient Background + 20px Padding + 12px Corner Radius
    let effects = CanvasEffects {
        background: BackgroundStyle::Gradient(GradientPreset::PinkOrange),
        padding: 20.0,
        corner_radius: 12.0,
        shadow: 0.25,
        ..Default::default()
    };
    state.set_canvas_effects(effects);

    // 6. Enable Studio cursor + ripple + synthesized click sound, camera hidden range, and custom caption
    let mut cur_settings = state.cursor_settings.clone();
    cur_settings.show = true;
    cur_settings.click_effect = CursorClickEffect::Ripple;
    cur_settings.click_sound = true;
    cur_settings.click_volume = 0.7;
    state.set_cursor_settings(cur_settings);
    assert_eq!(
        state.click_sound_output_times().len(),
        1,
        "two clicks 30ms apart (< 60ms) must merge into 1 click sound event"
    );

    let mut cam_settings = state.camera_settings.clone();
    cam_settings.shape = CameraShape::Circle;
    cam_settings = cam_settings.adding_hidden_range(CameraHiddenRange::new(0.8, 1.1));
    state.set_camera_settings(cam_settings);

    state.set_captions(VideoEditorCaptions::new(
        vec![CaptionSegment::new(
            0.25,
            1.8,
            "Hello from Snapshotty Studio Compositor!",
        )],
        VideoEditorCaptionSettings {
            show_on_video: true,
            position: CaptionPosition::Bottom,
            background_opacity: 0.65,
            ..VideoEditorCaptionSettings::default()
        },
    ));

    // Set custom audio volume (120%)
    let mut exp_settings = ExportSettings {
        quality: ExportQuality::High,
        audio_mode: AudioMode::CustomVolume,
        ..Default::default()
    };
    exp_settings.set_volume_for_role(VideoEditorAudioTrackRole::Mixed, 1.2);
    state.set_export_settings(exp_settings);
    assert!(state.estimated_output_file_size() >= 1024);

    // 7. Run full end-to-end export!
    let output_mp4 = dir.path().join("exported_full.mp4");
    let progress_ticks: Mutex<Vec<f64>> = Mutex::new(Vec::new());
    VideoEditorExporter::export(
        &state,
        &output_mp4,
        Some(&|p| {
            progress_ticks.lock().unwrap().push(p);
        }),
    )
    .expect("end-to-end VideoEditorExporter::export must succeed");

    let ticks = progress_ticks.lock().unwrap();
    assert!(!ticks.is_empty());
    assert!((*ticks.last().unwrap() - 1.0).abs() < 1e-6);

    // Verify exported MP4 via ffprobe + full frame decode via ffmpeg!
    // With AspectRatioOption::Auto on 320x240 (4:3) + 20px padding -> min 360x280 expanded to 4:3 = 374x280
    let out_probe = MediaProbeInfo::probe(&output_mp4).expect("probe exported mp4");
    assert_eq!(out_probe.natural_size, Size::new(374.0, 280.0));
    assert_eq!(out_probe.audio_track_count(), 1);
    assert!(
        (out_probe.duration_seconds - 1.5).abs() < 0.25,
        "expected ~1.5s output duration, got {}",
        out_probe.duration_seconds
    );

    // Decode exported MP4 completely with ffmpeg `-f null -` to prove zero stream corruption
    let decode_check = Command::new("/usr/bin/ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&output_mp4)
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert!(
        decode_check.status.success(),
        "exported mp4 failed full decode check: {}",
        String::from_utf8_lossy(&decode_check.stderr)
    );

    // 8. Also test RecordingAudioCompatibilityExporter on a real 2-audio-track MOV -> 1 stereo AAC MP4
    let multitrack_mov = dir.path().join("multitrack.mov");
    generate_multitrack_mov(&multitrack_mov, 1.0);
    let pre_probe = MediaProbeInfo::probe(&multitrack_mov).unwrap();
    assert_eq!(pre_probe.audio_track_count(), 2);

    let compat_mp4 = dir.path().join("compat_stereo.mp4");
    RecordingAudioCompatibilityExporter::normalize_multitrack_to_stereo_aac(
        &multitrack_mov,
        &compat_mp4,
    )
    .unwrap();
    let post_probe = MediaProbeInfo::probe(&compat_mp4).unwrap();
    assert_eq!(post_probe.audio_track_count(), 1);

    // 9. Also test StudioFlattenExporter::flatten_in_place preserving StudioSources sidecar!
    let flatten_target = dir.path().join("to_flatten.mp4");
    std::fs::copy(&input_mp4, &flatten_target).unwrap();
    RecordingMetadataStore::save(&studio_meta, &flatten_target, &paths).unwrap();
    assert!(
        StudioFlattenExporter::flatten_in_place(
            &flatten_target,
            &paths,
            true,
            Color::rgba(0.2, 0.55, 1.0, 0.6),
            None,
        )
        .unwrap()
    );
    let post_meta = RecordingMetadataStore::load(&flatten_target, &paths)
        .unwrap()
        .unwrap();
    assert!(
        post_meta.studio_source_file_name.is_some(),
        "StudioFlattenExporter must archive unflattened original in StudioSources"
    );
}

#[test]
fn gif_mode_resize_export_and_inserted_clip_cut_range_workflow() {
    let dir = tempfile::tempdir().unwrap();
    let src_mp4 = dir.path().join("src_a.mp4");
    let extra_mp4 = dir.path().join("src_b.mp4");
    generate_synthetic_mp4(&src_mp4, 2.0, 320, 240, 20);
    generate_synthetic_mp4(&extra_mp4, 1.0, 320, 240, 20);

    // 1. Test GIF mode open + dimension resize export via GifResizer
    let src_gif = dir.path().join("anim.gif");
    snapshotty_media::GifConverter::convert_video_to_gif(
        &src_mp4,
        &src_gif,
        Some(10),
        Some(160),
        None,
    )
    .unwrap();

    let mut gif_state = VideoEditorState::open(&src_gif, None).unwrap();
    assert!(gif_state.is_gif);
    assert!(gif_state.gif_frame_count >= 5);
    assert!(!gif_state.has_unsaved_changes);

    gif_state.set_gif_target_dimensions(80, 60);
    assert!(gif_state.has_unsaved_changes);

    let resized_gif = dir.path().join("resized.gif");
    VideoEditorExporter::export(&gif_state, &resized_gif, None).unwrap();
    let resized_probe = MediaProbeInfo::probe(&resized_gif).unwrap();
    assert!(resized_probe.is_gif);
    assert_eq!(resized_probe.natural_size, Size::new(80.0, 60.0));
    assert_eq!(resized_probe.gif_frame_count, gif_state.gif_frame_count);

    // 2. Test insert_clip + cut_range(shift_effects = true) + multi-clip export
    let mut vid_state = VideoEditorState::open(&src_mp4, None).unwrap();
    vid_state.seek(2.0);
    let inserted_id = vid_state.insert_clip(&extra_mp4, None).unwrap();
    assert!(vid_state.has_inserted_clips());
    assert_eq!(vid_state.clips.len(), 2);
    let _ = inserted_id;

    let z_id = vid_state.add_zoom_segment(ZoomSegment::new(
        1.6,
        1.0,
        1.8,
        Point::new(0.5, 0.5),
        ZoomType::Manual,
    ));
    // Cut [0.5..1.5] (1.0s removed) with shift_effects = true -> zoom at 1.6s shifts left to 0.6s!
    let removed = vid_state.cut_range(0.5..=1.5, true).expect("cut_range");
    assert_eq!(removed.len(), 1);
    let shifted_zoom = vid_state
        .zoom_segments
        .iter()
        .find(|z| z.id == z_id)
        .expect("zoom survives cut");
    assert!(
        (shifted_zoom.start_time - 0.6).abs() < 1e-3,
        "expected zoom shifted to 0.6s, got {}",
        shifted_zoom.start_time
    );

    let multi_out = dir.path().join("multi_clip_out.mp4");
    VideoEditorExporter::export(&vid_state, &multi_out, None).unwrap();
    let multi_probe = MediaProbeInfo::probe(&multi_out).unwrap();
    assert!(
        (multi_probe.duration_seconds - 2.0).abs() < 0.3,
        "expected ~2.0s after cutting 1s from (2s + 1s), got {}",
        multi_probe.duration_seconds
    );
}

#[test]
fn smart_auto_zoom_v2_spline_and_shutter_motion_blur_pipeline() {
    use snapshotty_video::studio::make_solid_rgba;
    use snapshotty_video::{
        AutoFocusCameraSample, MotionBlurEngine, VideoEditorAutoFocusEngine,
        VideoEditorMotionBlurSettings, ZoomSegment, ZoomType,
    };

    let keyframes = vec![
        AutoFocusCameraSample::with_multiplier(0.0, Point::new(0.2, 0.2), 1.0),
        AutoFocusCameraSample::with_multiplier(1.0, Point::new(0.8, 0.75), 1.2),
        AutoFocusCameraSample::with_multiplier(2.5, Point::new(0.8, 0.75), 1.0),
    ];
    let spline = VideoEditorAutoFocusEngine::build_smart_spline_path(&keyframes, 2.4);
    assert!(spline.len() > 20);

    let mut seg = ZoomSegment::new(0.0, 4.0, 2.4, Point::new(0.2, 0.2), ZoomType::Auto);
    seg.smart_keyframes = Some(spline.clone());
    let mut paths = std::collections::HashMap::new();
    paths.insert(seg.id, spline);

    let plan = MotionBlurEngine::shutter_plan(
        0.45,
        1.0 / 30.0,
        Size::new(256.0, 144.0),
        std::slice::from_ref(&seg),
        &paths,
        0.4,
        &VideoEditorMotionBlurSettings::default(),
    );
    assert!(plan.is_active());
    assert!(plan.taps.len() >= 7);

    let src = make_solid_rgba(256, 144, snapshotty_core::Color::rgb(0.1, 0.45, 0.92));
    let rendered = MotionBlurEngine::render_zoomed_with_shutter_blur(&src, (256, 144), &plan);
    assert_eq!(rendered.dimensions(), (256, 144));
    assert_eq!(rendered.get_pixel(2, 2)[3], 255);

    let manual = ZoomSegment::new(1.0, 3.0, 2.2, Point::new(0.4, 0.4), ZoomType::Manual);
    let stationary = MotionBlurEngine::shutter_plan(
        2.5,
        1.0 / 30.0,
        Size::new(1920.0, 1080.0),
        &[manual],
        &std::collections::HashMap::new(),
        0.4,
        &VideoEditorMotionBlurSettings::default(),
    );
    assert!(!stationary.is_active());
    assert!(stationary.taps.is_empty());
}
