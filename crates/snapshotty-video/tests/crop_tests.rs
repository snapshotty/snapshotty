//! Crop regressions for the Video Studio: geometry, every export path, zoom, undo, and sessions.

use std::path::{Path, PathBuf};
use std::process::Command;

use snapshotty_core::{Point, Rect, Size};
use snapshotty_db::{MouseSample, RecordingCoordinateSpace, RecordingMetadata};
use snapshotty_video::{
    CropHandle, ExportDimensionPreset, MediaProbeInfo, TimeRange, VideoCrop, VideoEditorExporter,
    VideoEditorSessionStore, VideoEditorState, ZoomSegment, ZoomType,
};

const HD: Size = Size {
    width: 1920.0,
    height: 1080.0,
};
const BOTTOM_RIGHT: Rect = Rect {
    x: 0.5,
    y: 0.5,
    width: 0.5,
    height: 0.5,
};

fn ffmpeg(args: &[&str], out: &Path) {
    let res = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(out)
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        res.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
}

/// 320×240 source: red top-left, green top-right, blue bottom-left, white bottom-right.
const QUADRANTS: &str = "color=red:size=320x240:rate=20:duration=2,\
    drawbox=x=160:y=0:w=160:h=120:color=lime:t=fill,\
    drawbox=x=0:y=120:w=160:h=120:color=blue:t=fill,\
    drawbox=x=160:y=120:w=160:h=120:color=white:t=fill";

fn quadrant_mp4(path: &Path) {
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            QUADRANTS,
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ],
        path,
    );
}

/// RGB of one pixel (fractions of the frame) half a second into the file.
fn pixel(path: &Path, fx: f64, fy: f64) -> [u8; 3] {
    let dir = tempfile::tempdir().unwrap();
    let png = dir.path().join("frame.png");
    ffmpeg(
        &["-i", path.to_str().unwrap(), "-ss", "0.5", "-frames:v", "1"],
        &png,
    );
    let img = image::open(&png).unwrap().to_rgb8();
    let x = (f64::from(img.width() - 1) * fx) as u32;
    let y = (f64::from(img.height() - 1) * fy) as u32;
    img.get_pixel(x, y).0
}

fn assert_color(path: &Path, fx: f64, fy: f64, want: [u8; 3]) {
    let got = pixel(path, fx, fy);
    assert!(
        got.iter().zip(want).all(|(g, w)| g.abs_diff(w) < 40),
        "{}: expected about {want:?} at ({fx}, {fy}), got {got:?}",
        path.display()
    );
}

fn size_of(path: &Path) -> (f64, f64) {
    let s = MediaProbeInfo::probe(path).unwrap().natural_size;
    (s.width, s.height)
}

const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const WHITE: [u8; 3] = [255, 255, 255];

#[test]
fn every_export_path_keeps_exactly_the_cropped_picture() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    quadrant_mp4(&src);

    let mut plain = VideoEditorState::open(&src, None).unwrap();
    assert!(plain.set_crop(Some(BOTTOM_RIGHT)));

    let mut trimmed = plain.clone();
    let id = trimmed.clips[0].id;
    assert!(trimmed.trim_clip(id, Some(0.5), Some(1.5)));

    // Cutting out the middle goes through the frame-by-frame compositor.
    let mut cut = plain.clone();
    cut.cut_range(TimeRange::new(0.8, 1.2), true).expect("cut");

    for (name, state, secs) in [
        ("plain", &plain, 2.0),
        ("trimmed", &trimmed, 1.0),
        ("cut", &cut, 1.6),
    ] {
        let out = dir.path().join(format!("{name}.mp4"));
        VideoEditorExporter::export(state, &out, None).unwrap();
        assert_eq!(size_of(&out), (160.0, 120.0), "{name}");
        for (x, y) in [(0.05, 0.05), (0.95, 0.05), (0.05, 0.95), (0.95, 0.95)] {
            assert_color(&out, x, y, WHITE);
        }
        let probe = MediaProbeInfo::probe(&out).unwrap();
        assert!(
            (probe.duration_seconds - secs).abs() < 0.15,
            "{name}: expected ~{secs} s, got {}",
            probe.duration_seconds
        );
        assert_eq!(probe.audio_track_count(), 1, "{name} lost its audio");
    }

    // A crop across the middle keeps the layout: nothing is shifted or mirrored.
    let mut centered = VideoEditorState::open(&src, None).unwrap();
    assert!(centered.set_crop(Some(Rect::new(0.25, 0.25, 0.5, 0.5))));
    let mut centered_cut = centered.clone();
    centered_cut
        .cut_range(TimeRange::new(1.2, 1.6), true)
        .expect("cut");
    for (name, state) in [("fast", &centered), ("composited", &centered_cut)] {
        let out = dir.path().join(format!("centered_{name}.mp4"));
        VideoEditorExporter::export(state, &out, None).unwrap();
        assert_color(&out, 0.2, 0.2, RED);
        assert_color(&out, 0.8, 0.2, GREEN);
        assert_color(&out, 0.2, 0.8, BLUE);
        assert_color(&out, 0.8, 0.8, WHITE);
    }
}

#[test]
fn size_presets_apply_to_the_cropped_picture() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    quadrant_mp4(&src);
    let mut state = VideoEditorState::open(&src, None).unwrap();
    let before = state.estimated_output_file_size();
    state.set_crop(Some(BOTTOM_RIGHT));
    assert!(state.estimated_output_file_size() < before);

    let mut settings = state.export_settings.clone();
    settings.dimension_preset = ExportDimensionPreset::Percent50;
    state.set_export_settings(settings);
    let out = dir.path().join("half.mp4");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    assert_eq!(size_of(&out), (80.0, 60.0));
    assert_color(&out, 0.5, 0.5, WHITE);
}

#[test]
fn gif_crop_exports_the_cropped_picture_and_undoes() {
    let dir = tempfile::tempdir().unwrap();
    let mp4 = dir.path().join("src.mp4");
    quadrant_mp4(&mp4);
    let gif = dir.path().join("anim.gif");
    snapshotty_media::GifConverter::convert_video_to_gif(&mp4, &gif, Some(10), Some(320), None)
        .unwrap();

    let mut state = VideoEditorState::open(&gif, None).unwrap();
    let full = state.gif_target_dimensions;
    assert!(state.set_crop(Some(BOTTOM_RIGHT)));
    assert!(state.has_unsaved_changes);
    assert_eq!(state.gif_target_dimensions, (160, 120));
    assert!(state.set_gif_trim(Some(0.4), Some(1.4)));

    let out = dir.path().join("cropped.gif");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    assert_eq!(size_of(&out), (160.0, 120.0));
    assert_color(&out, 0.05, 0.05, WHITE);
    assert_color(&out, 0.95, 0.95, WHITE);
    let secs = MediaProbeInfo::probe(&out).unwrap().duration_seconds;
    assert!((secs - 1.0).abs() < 0.15, "trim still applies, got {secs}");

    // Trim end, trim start, crop.
    for _ in 0..3 {
        assert!(state.undo());
    }
    assert_eq!(state.crop(), None);
    assert_eq!(state.gif_target_dimensions, full);
    assert!(!state.has_unsaved_changes);

    // A typed-in size is scaled with the crop, not stretched.
    state.set_gif_target_dimensions(160, 120);
    assert!(state.set_crop(Some(Rect::new(0.0, 0.0, 0.5, 1.0))));
    assert_eq!(state.gif_target_dimensions, (80, 120));
    assert_eq!(state.export_settings.custom_width, 80);
    assert!(state.undo());
    assert_eq!(state.gif_target_dimensions, (160, 120));
    assert_eq!(state.export_settings.custom_width, 160);
}

fn hd_state(metadata: Option<RecordingMetadata>) -> VideoEditorState {
    let probe = MediaProbeInfo {
        duration_seconds: 10.0,
        natural_size: HD,
        frame_rate: 30.0,
        audio_track_ids: vec![],
        is_gif: false,
        gif_frame_count: 0,
        file_size_bytes: 1_000_000,
    };
    VideoEditorState::from_probe(PathBuf::from("/tmp/primary.mp4"), probe, metadata)
}

#[test]
fn crop_is_undoable_and_a_full_frame_crop_is_no_crop() {
    let mut state = hd_state(None);
    assert!(!state.set_crop(Some(VideoCrop::FULL)));
    assert!(!state.set_crop(Some(Rect::new(f64::NAN, 0.0, 1.0, 1.0))));
    assert!(!state.can_undo());

    assert!(state.set_crop(Some(BOTTOM_RIGHT)));
    assert_eq!(state.content_size(), Size::new(960.0, 540.0));
    assert!(state.has_unsaved_changes);
    assert!(
        !state.set_crop(Some(BOTTOM_RIGHT)),
        "no change, no undo step"
    );
    assert_eq!(state.undo_stack_len(), 1);

    assert!(state.undo());
    assert_eq!(state.crop(), None);
    assert_eq!(state.content_size(), HD);
    assert!(!state.has_unsaved_changes);
    assert!(state.redo());
    assert_eq!(state.crop(), Some(BOTTOM_RIGHT));

    assert!(
        state.set_crop(Some(VideoCrop::FULL)),
        "full frame clears it"
    );
    assert_eq!(state.crop(), None);
}

#[test]
fn saved_crop_is_restored_on_top_of_the_untouched_original() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    quadrant_mp4(&src);
    let store = VideoEditorSessionStore::new(dir.path().join("sessions"));

    let mut state = VideoEditorState::open_with_session_store(&src, Some(&store), None).unwrap();
    assert!(state.set_crop(Some(BOTTOM_RIGHT)));
    VideoEditorExporter::save_in_place_with_session(&mut state, &store, None).unwrap();
    assert_eq!(size_of(&src), (160.0, 120.0));
    assert!(!state.has_unsaved_changes);

    let mut reopened = VideoEditorState::open_with_session_store(&src, Some(&store), None).unwrap();
    assert_eq!(reopened.crop(), Some(BOTTOM_RIGHT));
    assert_eq!(reopened.natural_size, Size::new(320.0, 240.0));

    // Removing the crop and saving again brings the whole picture back.
    assert!(reopened.set_crop(None));
    VideoEditorExporter::save_in_place_with_session(&mut reopened, &store, None).unwrap();
    assert_eq!(size_of(&src), (320.0, 240.0));
    assert_color(&src, 0.1, 0.1, RED);
}

#[test]
fn zooms_stay_inside_the_crop_and_keep_their_target() {
    // Manual zoom on the point (0.75, 0.75): the middle of a bottom-right crop.
    let mut state = hd_state(None);
    let target = Point::new(0.75, 0.75);
    state.add_zoom_segment(ZoomSegment::new(2.0, 4.0, 2.0, target, ZoomType::Manual));
    state.set_crop(Some(BOTTOM_RIGHT));
    let cam = state.camera_state_at(4.0);
    assert!((cam.zoom_level - 2.0).abs() < 1e-6);
    assert!((cam.center.x - 0.5).abs() < 1e-6 && (cam.center.y - 0.5).abs() < 1e-6);
    // The stored zoom is untouched, so removing the crop restores it exactly.
    assert_eq!(state.zoom_segments[0].zoom_center, target);

    // Follow-mouse zoom: the pointer rests near the left edge of the frame. Planned on the full
    // frame and cropped afterwards, the view would miss it.
    let samples = (0..=100)
        .map(|i| MouseSample {
            time: f64::from(i) * 0.1,
            normalized_x: 0.05,
            normalized_y: 0.5,
            is_inside_capture: true,
        })
        .collect();
    let mut state = hd_state(Some(metadata_with(samples)));
    let middle = Point::new(0.5, 0.5);
    state.add_zoom_segment(ZoomSegment::new(2.0, 4.0, 2.0, middle, ZoomType::Auto));
    state.set_crop(Some(Rect::new(0.0, 0.0, 0.5, 1.0)));
    let cam = state.camera_state_at(4.0);
    let half = 0.5 / cam.zoom_level;
    let pointer = 0.1; // 0.05 of the frame is 0.1 of its left half.
    assert!(
        (cam.center.x - half..=cam.center.x + half).contains(&pointer),
        "pointer at {pointer} is outside the zoomed view {cam:?}"
    );
}

fn metadata_with(mouse_samples: Vec<MouseSample>) -> RecordingMetadata {
    let json = serde_json::json!({
        "version": 6,
        "coordinateSpace": serde_json::to_value(RecordingCoordinateSpace::TopLeftNormalized).unwrap(),
        "captureSize": serde_json::to_value(HD).unwrap(),
        "samplesPerSecond": 10,
        "mouseSamples": serde_json::to_value(mouse_samples).unwrap(),
    });
    serde_json::from_value(json).unwrap()
}

#[test]
fn dragging_handles_stays_in_frame_and_respects_aspect_and_minimum() {
    let start = Rect::new(0.25, 0.25, 0.5, 0.5);
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;

    // Moving never leaves the frame or resizes.
    let moved = VideoCrop::drag(start, CropHandle::MOVE, 0.9, -0.9, None, HD);
    assert_eq!(moved, Rect::new(0.5, 0.0, 0.5, 0.5));

    // A free edge moves alone and stops at the frame / the minimum size.
    let left = VideoCrop::drag(start, CropHandle::new(-1, 0), -0.9, 0.4, None, HD);
    assert!(close(left.x, 0.0) && close(left.max_x(), 0.75) && close(left.height, 0.5));
    let tiny = VideoCrop::drag(start, CropHandle::new(1, 1), -0.9, -0.9, None, HD);
    assert!(close(tiny.width * HD.width, VideoCrop::MIN_PIXELS));
    assert!(close(tiny.height * HD.height, VideoCrop::MIN_PIXELS));

    // Aspect lock holds for every handle and any drag, always inside the frame.
    for ratio in [16.0 / 9.0, 9.0 / 16.0, 1.0, 4.0 / 3.0] {
        let locked = VideoCrop::with_aspect(start, ratio, HD);
        for hx in -1..=1 {
            for hy in -1..=1 {
                for d in [-2.0, -0.3, -0.05, 0.05, 0.3, 2.0] {
                    let r =
                        VideoCrop::drag(locked, CropHandle::new(hx, hy), d, -d, Some(ratio), HD);
                    let got = (r.width * HD.width) / (r.height * HD.height);
                    assert!((got - ratio).abs() < 1e-6, "{ratio} {hx} {hy} {d}: {r:?}");
                    assert!(
                        r.x >= -1e-9
                            && r.y >= -1e-9
                            && r.max_x() <= 1.0 + 1e-9
                            && r.max_y() <= 1.0 + 1e-9,
                        "{ratio} {hx} {hy} {d}: {r:?}"
                    );
                }
            }
        }
    }

    // Pixel rectangles are always even and inside the frame.
    for i in 0..50 {
        let v = f64::from(i) / 50.0;
        let px = VideoCrop::pixels(Rect::new(v, v, 0.013, 0.37), 1366, 768);
        for n in [px.x, px.y, px.width, px.height] {
            assert_eq!(n % 2, 0, "{px:?}");
        }
        assert!(px.width >= 2 && px.x + px.width <= 1366, "{px:?}");
        assert!(px.height >= 2 && px.y + px.height <= 768, "{px:?}");
    }
}
