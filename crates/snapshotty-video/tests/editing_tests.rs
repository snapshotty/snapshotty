//! Trim / cut / playback-clock regressions for the Video Studio.

use std::path::{Path, PathBuf};
use std::process::Command;

use snapshotty_core::Size;
use snapshotty_video::{
    MediaProbeInfo, TimeRange, TimelineSequence, VideoEditorExporter, VideoEditorState,
};

fn generate_synthetic_mp4(path: &Path, duration_sec: f64) {
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=duration={duration_sec}:size=320x240:rate=20"),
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
        ])
        .arg(path)
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        out.status.success(),
        "synthetic mp4 generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ten_second_state() -> VideoEditorState {
    let probe = MediaProbeInfo {
        duration_seconds: 10.0,
        natural_size: Size::new(1280.0, 720.0),
        frame_rate: 30.0,
        audio_track_ids: vec![1],
        is_gif: false,
        gif_frame_count: 0,
        file_size_bytes: 1_000_000,
    };
    VideoEditorState::from_probe(PathBuf::from("/tmp/primary.mp4"), probe, None)
}

/// Mirrors the editor's playback pump: advance the output clock, map back to the timeline.
fn play_through(state: &mut VideoEditorState, dt: f64) -> Vec<f64> {
    let mut visited = vec![state.playhead];
    let end = state.output_duration();
    for _ in 0..10_000 {
        // Exactly like the window's pump: recompute the clock from the playhead every tick.
        let out = state.output_time_at(state.playhead) + dt;
        if out >= end {
            break;
        }
        let t = state.timeline_time_at_output(out);
        state.seek(t);
        visited.push(state.playhead);
    }
    visited
}

#[test]
fn playback_clock_skips_trimmed_footage_instead_of_sticking() {
    let mut state = ten_second_state();
    let (first, second) = state.split_clip_at(4.0).unwrap();
    // Keep [1.0, 3.0] of the first clip and [6.0, 10.0] of the second.
    assert!(state.trim_clip(first, Some(1.0), Some(3.0)));
    assert!(state.trim_clip(second, Some(6.0), None));
    assert!((state.output_duration() - 6.0).abs() < 1e-6);

    state.seek(0.0);
    let visited = play_through(&mut state, 1.0 / 30.0);
    let last = *visited.last().unwrap();
    assert!(last > 9.8, "playback must reach the end, stopped at {last}");
    // Never shows trimmed-out footage.
    let placements = state.placements();
    for t in &visited {
        assert!(
            TimelineSequence::active_placement_at(*t, &placements).is_some(),
            "playhead {t} landed on trimmed-out footage"
        );
        assert!(
            !(3.0..6.0).contains(t),
            "playhead {t} inside the removed gap"
        );
    }

    // Round trip and clock values.
    assert!((state.output_time_at(1.0) - 0.0).abs() < 1e-3);
    assert!((state.output_time_at(6.0) - 2.0).abs() < 1e-3);
    assert!((state.timeline_time_at_output(2.5) - 6.5).abs() < 1e-3);
    assert!((state.output_time_at(state.timeline_time_at_output(4.2)) - 4.2).abs() < 1e-3);
}

#[test]
fn playback_clock_follows_speed_segments() {
    let mut state = ten_second_state();
    state
        .add_speed_range(2.0..=6.0, 2.0)
        .expect("speed segment");
    // [2, 6] at 2x -> 2 s of output; total 6 + 2 = 8 s.
    assert!((state.output_duration() - 8.0).abs() < 1e-3);
    assert!((state.playback_rate_at(3.0) - 2.0).abs() < 1e-6);
    assert!((state.playback_rate_at(7.0) - 1.0).abs() < 1e-6);
    assert!((state.timeline_time_at_output(3.0) - 4.0).abs() < 1e-3);
    assert!((state.output_time_at(6.0) - 4.0).abs() < 1e-3);
}

#[test]
fn export_after_deleting_the_first_part_drops_that_footage() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    generate_synthetic_mp4(&src, 4.0);

    let mut state = VideoEditorState::open(&src, None).unwrap();
    let (first, _) = state.split_clip_at(1.5).unwrap();
    assert!(state.delete_clip(first));
    assert_eq!(state.clips.len(), 1);

    let out = dir.path().join("out.mp4");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    let probe = MediaProbeInfo::probe(&out).unwrap();
    assert!(
        (probe.duration_seconds - 2.5).abs() < 0.2,
        "expected ~2.5 s, got {}",
        probe.duration_seconds
    );
}

#[test]
fn export_of_a_trimmed_recording_keeps_only_the_trimmed_range() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    generate_synthetic_mp4(&src, 4.0);

    let mut state = VideoEditorState::open(&src, None).unwrap();
    let id = state.clips[0].id;
    assert!(state.trim_clip(id, Some(0.5), Some(2.0)));
    let out = dir.path().join("out.mp4");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    let probe = MediaProbeInfo::probe(&out).unwrap();
    assert!(
        (probe.duration_seconds - 1.5).abs() < 0.2,
        "expected ~1.5 s, got {}",
        probe.duration_seconds
    );
}

#[test]
fn gif_trim_exports_only_the_kept_frames_and_undoes() {
    let dir = tempfile::tempdir().unwrap();
    let src_mp4 = dir.path().join("src.mp4");
    generate_synthetic_mp4(&src_mp4, 2.0);
    let src_gif = dir.path().join("anim.gif");
    snapshotty_media::GifConverter::convert_video_to_gif(
        &src_mp4,
        &src_gif,
        Some(10),
        Some(160),
        None,
    )
    .unwrap();

    let mut state = VideoEditorState::open(&src_gif, None).unwrap();
    assert!(state.is_gif);
    let full = state.duration;
    assert!(state.set_gif_trim(Some(0.5), Some(1.5)));
    assert!(state.has_unsaved_changes);
    assert_eq!(state.gif_trim(), (0.5, 1.5));
    assert!((state.output_duration() - 1.0).abs() < 1e-6);
    // In point can never pass the out point.
    assert!(state.set_gif_trim(Some(5.0), None));
    assert!((state.gif_trim().0 - (1.5 - VideoEditorState::MIN_GIF_TRIM_DURATION)).abs() < 1e-6);
    assert!(state.undo());
    assert_eq!(state.gif_trim(), (0.5, 1.5));

    let out = dir.path().join("trimmed.gif");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    let probe = MediaProbeInfo::probe(&out).unwrap();
    assert!(probe.is_gif);
    assert!(
        (probe.duration_seconds - 1.0).abs() < 0.15,
        "expected ~1.0 s GIF, got {}",
        probe.duration_seconds
    );
    assert!(probe.gif_frame_count < state.gif_frame_count);

    // Undo everything -> untrimmed again.
    assert!(state.undo());
    assert!(state.undo());
    assert_eq!(state.gif_trim(), (0.0, full));
    assert!(!state.has_unsaved_changes);
}

/// Screen recordings only write frames when the screen changes; this builds one with a 2.5 s gap.
fn generate_sparse_vfr_mp4(path: &Path) {
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=4:size=320x240:rate=30",
            "-vf",
            "select='lt(t\\,1)+gte(t\\,3.5)'",
            "-fps_mode",
            "vfr",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .output()
        .expect("ffmpeg must be installed");
    assert!(
        out.status.success(),
        "sparse mp4 generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn trimming_a_variable_frame_rate_recording_keeps_the_full_range() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("sparse.mp4");
    generate_sparse_vfr_mp4(&src);

    // Trim ending inside the frame gap: a plain -ss/-to cut used to end at the last written frame.
    let mut state = VideoEditorState::open(&src, None).unwrap();
    let id = state.clips[0].id;
    assert!(state.trim_clip(id, Some(0.5), Some(3.0)));
    let out = dir.path().join("trim.mp4");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    let got = MediaProbeInfo::probe(&out).unwrap().duration_seconds;
    assert!((got - 2.5).abs() < 0.1, "expected ~2.5 s, got {got}");

    // In point inside the gap: the held frame must start the clip, not the next written one.
    let mut state = VideoEditorState::open(&src, None).unwrap();
    let (first, _) = state.split_clip_at(2.0).unwrap();
    assert!(state.delete_clip(first));
    let out = dir.path().join("tail.mp4");
    VideoEditorExporter::export(&state, &out, None).unwrap();
    let got = MediaProbeInfo::probe(&out).unwrap().duration_seconds;
    assert!((got - 2.0).abs() < 0.1, "expected ~2.0 s, got {got}");
}

/// Source with two separate audio tracks like a recording of system audio (440 Hz) plus a
/// microphone (880 Hz).
fn generate_two_track_mp4(path: &Path) {
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=3:size=320x240:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=3",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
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
        out.status.success(),
        "two-track mp4 generation failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Level in dB of the 880 Hz band of the first audio stream. A file that only kept the 440 Hz
/// track measures about -43 dB (filter leakage); with the 880 Hz track mixed in it is about -27 dB.
fn microphone_band_db(path: &Path) -> f64 {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args([
            "-af",
            "bandpass=f=880:width_type=h:w=100,astats=metadata=0:reset=0",
            "-f",
            "null",
            "-",
        ])
        .output()
        .expect("ffmpeg must be installed");
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .rfind(|l| l.contains("RMS level dB"))
        .and_then(|l| l.rsplit(':').next())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(f64::NEG_INFINITY)
}

fn audio_stream_count(path: &Path) -> usize {
    MediaProbeInfo::probe(path).unwrap().audio_track_count()
}

#[test]
fn exports_keep_the_microphone_track_in_every_path() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("two_tracks.mp4");
    generate_two_track_mp4(&src);
    assert_eq!(audio_stream_count(&src), 2);
    assert!(
        microphone_band_db(&src) < -40.0,
        "the 880 Hz mic is only on the second track, so the first one only leaks"
    );

    // Untouched (stream-copy fast path), trimmed (re-encode) and multi-clip (composited) exports.
    let mut untouched = VideoEditorState::open(&src, None).unwrap();
    let out_untouched = dir.path().join("untouched.mp4");
    VideoEditorExporter::export(&untouched, &out_untouched, None).unwrap();

    let id = untouched.clips[0].id;
    let mut trimmed = untouched.clone();
    assert!(trimmed.trim_clip(id, Some(0.5), Some(2.5)));
    let out_trimmed = dir.path().join("trimmed.mp4");
    VideoEditorExporter::export(&trimmed, &out_trimmed, None).unwrap();

    let mut split = untouched.clone();
    split.seek(1.5);
    split.split_at_playhead().unwrap();
    let out_split = dir.path().join("split.mp4");
    VideoEditorExporter::export(&split, &out_split, None).unwrap();
    untouched.seek(0.0);

    for (name, out) in [
        ("untouched", &out_untouched),
        ("trimmed", &out_trimmed),
        ("split", &out_split),
    ] {
        assert_eq!(
            audio_stream_count(out),
            1,
            "{name}: one mixed track expected"
        );
        let level = microphone_band_db(out);
        assert!(
            level > -33.0,
            "{name}: microphone track missing from the export ({level} dB in the 880 Hz band)"
        );
    }
}

#[test]
fn exporting_a_snapshot_never_blocks_the_live_editor_state() {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    generate_synthetic_mp4(&src, 3.0);
    let mut state = VideoEditorState::open(&src, None).unwrap();
    // A split forces the slow frame-by-frame composited exporter.
    state.seek(1.5);
    state.split_at_playhead().unwrap();
    let live = Arc::new(Mutex::new(state));

    // What the Save / Export buttons do: copy the state under a short lock, then work on the copy.
    let snapshot = live.lock().unwrap().clone();
    let out = dir.path().join("out.mp4");
    let out_worker = out.clone();
    let worker = std::thread::spawn(move || {
        VideoEditorExporter::export(&snapshot, &out_worker, None).unwrap();
    });

    // Meanwhile the UI thread keeps locking the live state (draw, hover, playback pump).
    let mut worst = Duration::ZERO;
    let mut locked_while_exporting = 0;
    for _ in 0..200 {
        let started = Instant::now();
        {
            let mut g = live.lock().unwrap();
            g.seek(0.5);
        }
        worst = worst.max(started.elapsed());
        if !worker.is_finished() {
            locked_while_exporting += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    worker.join().unwrap();
    assert!(
        locked_while_exporting > 5,
        "export finished too quickly for the test to prove anything"
    );
    assert!(
        worst < Duration::from_millis(100),
        "the UI thread waited {worst:?} for the editor state during an export"
    );
    assert!(MediaProbeInfo::probe(&out).unwrap().duration_seconds > 2.5);
}

#[test]
fn saving_a_snapshot_and_applying_it_back_keeps_the_live_state_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("rec.mp4");
    generate_synthetic_mp4(&src, 3.0);
    let store = snapshotty_video::VideoEditorSessionStore::new(dir.path().join("sessions"));

    let mut live = VideoEditorState::open_with_session_store(&src, Some(&store), None).unwrap();
    let id = live.clips[0].id;
    assert!(live.trim_clip(id, Some(0.5), Some(2.5)));
    assert!(live.has_unsaved_changes);

    // The UI saves a copy, then copies the new editing source back and marks the state saved.
    let mut snapshot = live.clone();
    VideoEditorExporter::save_in_place_with_session(&mut snapshot, &store, None).unwrap();
    live.editing_source_path = snapshot.editing_source_path.clone();
    live.mark_as_saved();
    assert!(!live.has_unsaved_changes);
    assert_ne!(
        live.editing_source_path, src,
        "edits are rendered from the preserved master"
    );

    // The file on disk is the trimmed result (2.0 s)...
    let saved = MediaProbeInfo::probe(&src).unwrap().duration_seconds;
    assert!((saved - 2.0).abs() < 0.2, "saved file is {saved} s");
    // ...and reopening restores the edit on top of the untouched original.
    let reopened = VideoEditorState::open_with_session_store(&src, Some(&store), None).unwrap();
    assert!((reopened.clips[0].source_start - 0.5).abs() < 1e-6);
    assert!((reopened.clips[0].source_end - 2.5).abs() < 1e-6);
    assert!(
        (reopened.duration - 3.0).abs() < 0.2,
        "master keeps its full length"
    );
}

#[test]
fn smart_zoom_follows_the_edit_not_the_raw_recording() {
    use snapshotty_core::Point;
    use snapshotty_video::SmartZoomMoment;

    let moment = |start: f64| SmartZoomMoment {
        start,
        duration: 3.0,
        center: Point::new(0.5, 0.5),
    };

    // Untouched: a zoom at source 4 s starts at 4 s on the timeline.
    let mut state = ten_second_state();
    assert_eq!(state.add_smart_zoom_segments(&[moment(4.0)]), 1);
    assert!((state.zoom_segments[0].start_time - 4.0).abs() < 1e-6);

    // After cutting 1–3 s out, the same moment of the recording is 2 s earlier on the timeline.
    let mut cut = ten_second_state();
    cut.cut_range(TimeRange::new(1.0, 3.0), false).expect("cut");
    assert_eq!(cut.add_smart_zoom_segments(&[moment(4.0)]), 1);
    assert!(
        (cut.zoom_segments[0].start_time - 2.0).abs() < 1e-6,
        "{}",
        cut.zoom_segments[0].start_time
    );

    // A moment inside the removed part is skipped; one near the end never runs past it.
    let mut cut2 = ten_second_state();
    cut2.cut_range(TimeRange::new(1.0, 3.0), false).unwrap();
    assert_eq!(cut2.add_smart_zoom_segments(&[moment(1.5), moment(9.0)]), 1);
    let end = cut2.timeline_duration();
    assert!(cut2.zoom_segments[0].end_time() <= end + 1e-6);
}
