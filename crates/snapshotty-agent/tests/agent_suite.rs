use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use image::{Rgba, RgbaImage};
use snapshotty_agent::*;
use snapshotty_annotate::{
    AnnotateState, AnnotationKind, BackgroundStyle, BlurType, GradientPreset, TextStyle,
    WatermarkStyle,
};
use snapshotty_config::AnnotatePreferences;
use snapshotty_core::{Rect, Size, SnapshottyPaths};
use snapshotty_db::{
    MouseSample, RecordedClick, RecordedClickButton, RecordedClickPhase, RecordingCameraSource,
    RecordingCursorCapture, RecordingMetadata,
};
use snapshotty_media::OcrTextBlock;
use snapshotty_proto::{AgentCallParams, AgentToolsParams, CliErrorCode};
use snapshotty_video::{
    AudioMode, CaptionPosition, CaptionSegment, CursorClickEffect, MediaProbeInfo,
    VideoEditorAudioTrackRole, VideoEditorState,
};
use uuid::Uuid;

// =============================================================================
// Helpers
// =============================================================================

fn sample_annotate_state() -> (AnnotateState, AnnotateAgentImageAnalysis) {
    let mut img = RgbaImage::from_pixel(800, 600, Rgba([248, 250, 252, 255]));
    for y in 40..88 {
        for x in 60..240 {
            img.put_pixel(x, y, Rgba([59, 130, 246, 255]));
        }
    }
    let state = AnnotateState::new(img);

    let text_blocks = vec![
        OcrTextBlock {
            text: "Sign In".to_string(),
            bounds: Rect::new(80.0, 50.0, 120.0, 28.0),
            row_bounds: vec![Rect::new(80.0, 50.0, 120.0, 28.0)],
        },
        OcrTextBlock {
            text: "alice@example.com\ntoken=sk-live-998877".to_string(),
            bounds: Rect::new(80.0, 140.0, 260.0, 52.0),
            row_bounds: vec![
                Rect::new(80.0, 140.0, 220.0, 24.0),
                Rect::new(80.0, 168.0, 260.0, 24.0),
            ],
        },
        OcrTextBlock {
            text: "Save Changes".to_string(),
            bounds: Rect::new(500.0, 460.0, 160.0, 32.0),
            row_bounds: vec![Rect::new(500.0, 460.0, 160.0, 32.0)],
        },
    ];
    let ui_elements = vec![
        Rect::new(60.0, 40.0, 180.0, 48.0),
        Rect::new(480.0, 448.0, 200.0, 56.0),
    ];
    let analysis = AnnotateAgentImageAnalysis::from_parts(text_blocks, ui_elements);
    (state, analysis)
}

fn sample_video_state_with_studio() -> (VideoEditorState, VideoEditorAgentAnalyzer) {
    let probe = MediaProbeInfo {
        duration_seconds: 12.0,
        natural_size: Size::new(1920.0, 1080.0),
        frame_rate: 30.0,
        audio_track_ids: vec![1, 2],
        is_gif: false,
        gif_frame_count: 0,
        file_size_bytes: 4_000_000,
    };

    // Build mouse samples:
    // - 0.0..2.0s: active motion around (0.25, 0.30) -> (0.35, 0.40)
    // - 2.0..6.5s: completely still at (0.35, 0.40)
    // - 6.5..9.0s: active motion + click cluster around (0.75, 0.80)
    // - 9.0..12.0s: still at (0.75, 0.80)
    let mut mouse_samples = Vec::new();
    let mut t = 0.0_f64;
    while t <= 12.0 {
        let (nx, ny) = if t < 2.0 {
            (0.25 + 0.05 * t, 0.30 + 0.05 * t)
        } else if t < 6.5 {
            (0.35, 0.40)
        } else if t < 9.0 {
            let u = (t - 6.5) / 2.5;
            (0.35 + 0.40 * u, 0.40 + 0.40 * u)
        } else {
            (0.75, 0.80)
        };
        mouse_samples.push(MouseSample {
            time: t,
            normalized_x: nx,
            normalized_y: ny,
            is_inside_capture: true,
        });
        t += 0.1;
    }

    let clicks = vec![
        RecordedClick {
            time: 7.2,
            button: RecordedClickButton::Left,
            phase: RecordedClickPhase::Down,
            normalized_x: 0.72,
            normalized_y: 0.78,
        },
        RecordedClick {
            time: 7.3,
            button: RecordedClickButton::Left,
            phase: RecordedClickPhase::Up,
            normalized_x: 0.72,
            normalized_y: 0.78,
        },
        RecordedClick {
            time: 7.9,
            button: RecordedClickButton::Left,
            phase: RecordedClickPhase::Down,
            normalized_x: 0.75,
            normalized_y: 0.80,
        },
    ];

    let mut metadata = RecordingMetadata::new(Size::new(1920.0, 1080.0), 30, mouse_samples);
    metadata.is_cursor_baked = false;
    metadata.cursor_capture = Some(RecordingCursorCapture {
        images_folder_name: None,
        images: Vec::new(),
        appearance: Vec::new(),
        clicks,
    });
    metadata.camera_source = Some(RecordingCameraSource {
        file_name: "cam.mp4".to_string(),
        natural_size: Size::new(1280.0, 720.0),
        is_mirrored: false,
        shape: "rectangle".to_string(),
        normalized_frame: Rect::new(0.74, 0.72, 0.22, 0.22),
        point_size: Size::new(320.0, 180.0),
        gaps: Vec::new(),
    });

    let src_path = PathBuf::from("/tmp/snapshotty_synthetic_recording.mp4");
    let mut state = VideoEditorState::from_probe(src_path.clone(), probe, Some(metadata));
    state.audio_track_roles = vec![
        VideoEditorAudioTrackRole::SystemAudio,
        VideoEditorAudioTrackRole::Microphone,
    ];

    // Synthesize 12s of 16kHz mono PCM:
    // - 0.0..2.2s: speech (440 Hz tone at 0.35 amplitude)
    // - 2.2..6.2s: silence (near-zero noise floor)
    // - 6.2..9.2s: speech
    // - 9.2..12.0s: silence
    let sr = VideoEditorAgentAnalyzer::PCM_SAMPLE_RATE as usize;
    let mut pcm = vec![0.0f32; sr * 12];
    for (idx, sample) in pcm.iter_mut().enumerate() {
        let sec = (idx as f64) / (sr as f64);
        if !(2.2..6.2).contains(&sec) && !(9.2..=12.0).contains(&sec) {
            *sample = ((sec * 440.0 * std::f64::consts::TAU).sin() * 0.35) as f32;
        } else {
            *sample = 0.0001;
        }
    }

    let mut analyzer = VideoEditorAgentAnalyzer::new();
    analyzer.set_cached_pcm(src_path.clone(), pcm);
    analyzer.set_cached_transcript(
        src_path,
        vec![
            CaptionSegment::new(0.2, 2.0, "Welcome to Snapshotty Studio"),
            CaptionSegment::new(6.3, 9.0, "Click Export to finish"),
        ],
    );

    analyzer.frame_extractor_hook = Some(Arc::new(|_path, src_t| {
        let r = ((src_t * 20.0) as u8).wrapping_add(40);
        Some(RgbaImage::from_pixel(1920, 1080, Rgba([r, 90, 160, 255])))
    }));

    // "Deploy Now" appears on screen starting at source_time = 5.4s..8.5s
    analyzer.frame_ocr_hook = Some(Arc::new(|_path, src_t| {
        if (5.4..=8.5).contains(&src_t) {
            vec![OcrTextBlock {
                text: "Deploy Now".to_string(),
                bounds: Rect::new(1340.0, 820.0, 240.0, 60.0),
                row_bounds: vec![Rect::new(1340.0, 820.0, 240.0, 60.0)],
            }]
        } else {
            vec![OcrTextBlock {
                text: "Dashboard Overview".to_string(),
                bounds: Rect::new(100.0, 80.0, 360.0, 48.0),
                row_bounds: vec![Rect::new(100.0, 80.0, 360.0, 48.0)],
            }]
        }
    }));

    (state, analyzer)
}

// =============================================================================
// 1. Annotate Agent: All 17 Tools + Target Resolution + 1-Undo + Inline Canvas Rejection
// =============================================================================

#[test]
fn annotate_catalog_exposes_all_17_tools_and_snapshot() {
    let specs = AnnotateAgentToolCatalog::specs(AgentSurface::Annotate);
    assert_eq!(specs.len(), 17);
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    let expected = [
        "get_scene",
        "find_text",
        "add_box",
        "add_oval",
        "add_arrow",
        "add_line",
        "add_text",
        "add_highlight",
        "add_blur",
        "add_spotlight",
        "add_counter",
        "add_watermark",
        "update_annotation",
        "delete_annotations",
        "arrange",
        "select",
        "set_canvas",
    ];
    assert_eq!(names, expected);

    let snap = AnnotateAgentToolCatalog::snapshot_tool_spec(AgentSurface::Annotate);
    assert_eq!(snap.name, "get_snapshot");
}

#[test]
fn annotate_all_17_tools_target_resolution_and_single_undo_rollback() {
    let (mut state, analysis) = sample_annotate_state();
    assert_eq!(state.undo_stack.len(), 0);

    {
        let mut tb =
            AnnotateAgentToolbox::with_analysis(&mut state, AgentSurface::Annotate, analysis);
        tb.begin_run();

        // 1. get_scene
        let r_scene = tb.call_tool("get_scene", "{}");
        assert!(!r_scene.is_error, "{}", r_scene.text);
        let scene_json: serde_json::Value = serde_json::from_str(&r_scene.text).unwrap();
        assert_eq!(scene_json["texts"].as_array().unwrap().len(), 3);
        assert!(!scene_json["elements"].as_array().unwrap().is_empty());

        // 2. find_text
        let r_find = tb.call_tool("find_text", r#"{"query":"save changes"}"#);
        assert!(!r_find.is_error);
        let find_val: serde_json::Value = serde_json::from_str(&r_find.text).unwrap();
        assert_eq!(find_val["matches"][0]["id"], "t3");

        // 3. add_box targeting OCR text block `t1`
        let r_box = tb.call_tool(
            "add_box",
            r#"{"target":"t1","color":"red","fill":"red","fillOpacity":0.2,"cornerRadius":8}"#,
        );
        assert!(!r_box.is_error, "{}", r_box.text);
        let box_id = serde_json::from_str::<serde_json::Value>(&r_box.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(box_id, "a1");

        // 4. add_oval targeting UI element `e1`
        let r_oval = tb.call_tool(
            "add_oval",
            r#"{"target":"e1","color":"blue","lineStyle":"dashed"}"#,
        );
        assert!(!r_oval.is_error, "{}", r_oval.text);

        // 5. add_arrow targeting `{"text":"Save Changes"}` with auto origin
        let r_arrow = tb.call_tool(
            "add_arrow",
            r#"{"to":{"text":"Save Changes"},"color":"orange","style":"curvedRight"}"#,
        );
        assert!(!r_arrow.is_error, "{}", r_arrow.text);

        // 6. add_line between `{"point":[x,y]}` and annotation `a1`
        let r_line = tb.call_tool(
            "add_line",
            r#"{"from":{"point":[20,20]},"to":"a1","color":"green"}"#,
        );
        assert!(!r_line.is_error, "{}", r_line.text);

        // 7. add_text callout pointing to `t1`
        let r_text = tb.call_tool(
            "add_text",
            r#"{"text":"Primary CTA","style":"callout","target":"t1","position":"below"}"#,
        );
        assert!(!r_text.is_error, "{}", r_text.text);
        let text_id = serde_json::from_str::<serde_json::Value>(&r_text.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 8. add_highlight on multi-row OCR block `t2` -> creates 2 row highlights
        let r_hl = tb.call_tool("add_highlight", r#"{"target":"t2","color":"yellow"}"#);
        assert!(!r_hl.is_error, "{}", r_hl.text);
        let hl_ids = serde_json::from_str::<serde_json::Value>(&r_hl.text).unwrap()["ids"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(hl_ids, 2);

        // 9. add_blur with `{"rect":[x,y,w,h]}` and `t2`
        let r_blur = tb.call_tool(
            "add_blur",
            r#"{"targets":[{"rect":[300,300,90,40]},"t2"],"blurType":"gaussian","intensity":12}"#,
        );
        assert!(!r_blur.is_error, "{}", r_blur.text);

        // 10. add_spotlight
        let r_spot = tb.call_tool("add_spotlight", r#"{"target":"t3","dimOpacity":0.6}"#);
        assert!(!r_spot.is_error, "{}", r_spot.text);
        let spot_id = serde_json::from_str::<serde_json::Value>(&r_spot.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 11. add_counter with pointer arrow
        let r_cnt = tb.call_tool(
            "add_counter",
            r#"{"target":"t1","position":"left","pointToTarget":true,"color":"purple"}"#,
        );
        assert!(!r_cnt.is_error, "{}", r_cnt.text);
        let cnt_val = serde_json::from_str::<serde_json::Value>(&r_cnt.text).unwrap()["value"]
            .as_i64()
            .unwrap();
        assert_eq!(cnt_val, 1);

        // 12. add_watermark
        let r_wm = tb.call_tool(
            "add_watermark",
            r#"{"text":"CONFIDENTIAL","style":"tiled","opacity":0.25}"#,
        );
        assert!(!r_wm.is_error, "{}", r_wm.text);

        // 13. update_annotation
        let r_upd = tb.call_tool(
            "update_annotation",
            &serde_json::json!({
                "id": text_id,
                "text": "Updated Callout",
                "moveBy": [10.0, 5.0],
                "color": "cyan"
            })
            .to_string(),
        );
        assert!(!r_upd.is_error, "{}", r_upd.text);

        // 14. arrange
        let r_arr = tb.call_tool(
            "arrange",
            &serde_json::json!({ "id": box_id, "action": "front" }).to_string(),
        );
        assert!(!r_arr.is_error, "{}", r_arr.text);

        // 15. select
        let r_sel = tb.call_tool(
            "select",
            &serde_json::json!({ "ids": [box_id] }).to_string(),
        );
        assert!(!r_sel.is_error, "{}", r_sel.text);

        // 16. delete_annotations (delete spotlight)
        let r_del = tb.call_tool(
            "delete_annotations",
            &serde_json::json!({ "ids": [spot_id] }).to_string(),
        );
        assert!(!r_del.is_error, "{}", r_del.text);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&r_del.text).unwrap()["deleted"],
            1
        );

        // 17. set_canvas
        let r_canvas = tb.call_tool(
            "set_canvas",
            r#"{"background":"bluePurple","padding":40,"cornerRadius":14,"shadow":0.5,"aspectRatio":"16:9"}"#,
        );
        assert!(!r_canvas.is_error, "{}", r_canvas.text);

        tb.finish_run();
        assert_eq!(
            tb.analysis().text_blocks.len(),
            3,
            "analysis remains intact"
        );
    }

    // Verify mutations took effect AND pushed ONLY ONE undo entry for the entire 15-mutation prompt!
    assert_eq!(state.annotations.len(), 11);
    assert_eq!(
        state.effects.background,
        BackgroundStyle::Gradient(GradientPreset::BluePurple)
    );
    assert_eq!(state.effects.padding, 40.0);
    assert_eq!(
        state.undo_stack.len(),
        1,
        "Entire multi-tool prompt must record exactly 1 undo checkpoint!"
    );

    // Check updated callout text, tiled watermark, gaussian blur, filled box
    assert!(state.annotations.iter().any(|a| matches!(
        &a.kind,
        AnnotationKind::Text(t) if t == "Updated Callout" && a.properties.text_style == TextStyle::Callout
    )));
    assert!(state.annotations.iter().any(|a| matches!(
        &a.kind,
        AnnotationKind::Watermark(w) if w == "CONFIDENTIAL" && a.properties.watermark_style == WatermarkStyle::Tiled
    )));
    assert!(
        state
            .annotations
            .iter()
            .any(|a| matches!(&a.kind, AnnotationKind::Blur(BlurType::Gaussian)))
    );
    assert!(
        state
            .annotations
            .iter()
            .any(|a| matches!(&a.kind, AnnotationKind::FilledRectangle))
    );

    // Single `state.undo()` rolls back ALL 10 annotations to 0!
    assert!(state.undo());
    assert!(state.annotations.is_empty());
    assert!(!state.can_undo());
}

#[test]
fn inline_annotate_rejects_set_canvas_and_omits_canvas_from_scene() {
    let (mut state, analysis) = sample_annotate_state();
    let original_effects = state.effects.clone();

    let mut tb =
        AnnotateAgentToolbox::with_analysis(&mut state, AgentSurface::InlineAnnotate, analysis);
    assert!(!tb.surface().allows_agent_canvas_changes());

    let scene_res = tb.call_tool("get_scene", "{}");
    let scene_val: serde_json::Value = serde_json::from_str(&scene_res.text).unwrap();
    assert!(scene_val.get("canvas").is_none());

    let res = tb.call_tool(
        "set_canvas",
        r#"{"background":"pinkOrange","padding":48,"cornerRadius":16}"#,
    );
    assert!(res.is_error);
    assert!(res.text.contains("not available"));
    drop(tb);

    assert_eq!(state.effects, original_effects);
}

// =============================================================================
// 2. Video Editor Agent: All 31 Tools + Quick Actions + Analyzer + 1-Undo-Group Rollback
// =============================================================================

#[test]
fn video_catalog_exposes_all_31_tools() {
    let specs = VideoEditorAgentToolCatalog::specs();
    assert_eq!(specs.len(), 31);
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    let expected = [
        "get_timeline",
        "seek",
        "get_activity",
        "get_frame",
        "find_on_screen",
        "get_transcript",
        "get_captions",
        "cut_range",
        "trim_clip",
        "split",
        "move_clip",
        "delete_clip",
        "add_zoom",
        "update_zoom",
        "remove_zoom",
        "add_speed",
        "update_speed",
        "remove_speed",
        "set_background",
        "set_audio",
        "set_cursor",
        "set_camera",
        "generate_captions",
        "edit_caption",
        "add_caption",
        "remove_captions",
        "replace_in_captions",
        "translate_captions",
        "remove_silences",
        "speed_up_idle",
        "auto_zoom_activity",
    ];
    assert_eq!(names, expected);
}

#[test]
fn video_all_31_tools_and_single_undo_group_rollback() {
    let (mut state, analyzer) = sample_video_state_with_studio();
    let baseline_duration = state.timeline_duration();
    let baseline_effects = state.canvas_effects.clone();
    let baseline_cursor = state.cursor_settings.clone();
    let baseline_camera = state.camera_settings.clone();
    assert_eq!(state.undo_stack_len(), 0);

    let recorded_steps: Arc<Mutex<Vec<VideoEditorAgentStep>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let mut tb = VideoEditorAgentToolbox::with_analyzer(&mut state, analyzer);
        tb.allows_camera_override_without_file = true;
        tb.caption_translator_hook = Some(Arc::new(|lines, lang| {
            Ok(lines.iter().map(|l| format!("[{lang}] {l}")).collect())
        }));
        let steps_ref = Arc::clone(&recorded_steps);
        tb.on_step = Some(Arc::new(move |step| {
            steps_ref.lock().unwrap().push(step);
        }));

        tb.begin_run();

        // 1. get_timeline
        let r1 = tb.call_tool("get_timeline", "{}");
        assert!(!r1.is_error, "{}", r1.text);

        // 2. seek
        let r2 = tb.call_tool("seek", r#"{"time":"0:05.5"}"#);
        assert!(!r2.is_error, "{}", r2.text);

        // 3. get_activity
        let r3 = tb.call_tool("get_activity", "{}");
        assert!(!r3.is_error, "{}", r3.text);
        let act_json: serde_json::Value = serde_json::from_str(&r3.text).unwrap();
        assert!(!act_json["audio"]["silences"].as_array().unwrap().is_empty());
        assert!(!act_json["idle"].as_array().unwrap().is_empty());
        assert!(!act_json["clickClusters"].as_array().unwrap().is_empty());

        // 4. get_frame (returns <= 1568px JPEG image)
        let r4 = tb.call_tool("get_frame", r#"{"time":1.5}"#);
        assert!(!r4.is_error, "{}", r4.text);
        assert!(r4.image.is_some());
        assert_eq!(r4.image.as_ref().unwrap().mime_type, "image/jpeg");

        // 5. find_on_screen (bisects "Deploy Now" appearance at ~5.4s to <= 0.25s precision!)
        let r5 = tb.call_tool("find_on_screen", r#"{"query":"deploy now"}"#);
        assert!(!r5.is_error, "{}", r5.text);
        let fos: serde_json::Value = serde_json::from_str(&r5.text).unwrap();
        assert_eq!(fos["count"], 1);
        let hit_start = fos["matches"][0]["startTime"].as_f64().unwrap();
        assert!(
            (hit_start - 5.4).abs() <= 0.3,
            "Expected bisected start near 5.4s, got {hit_start}"
        );

        // 6. get_transcript
        let r6 = tb.call_tool("get_transcript", "{}");
        assert!(!r6.is_error, "{}", r6.text);

        // 7. generate_captions
        let r7 = tb.call_tool(
            "generate_captions",
            r#"{"position":"bottom","bold":true,"color":"yellow"}"#,
        );
        assert!(!r7.is_error, "{}", r7.text);
        // Camera is at bottom-right so overlap note should be attached!
        let gen_val: serde_json::Value = serde_json::from_str(&r7.text).unwrap();
        assert_eq!(gen_val["count"], 2);
        assert!(gen_val.get("note").is_some());

        // 8. get_captions
        let r8 = tb.call_tool("get_captions", "{}");
        assert!(!r8.is_error, "{}", r8.text);

        // 9. edit_caption
        let r9 = tb.call_tool(
            "edit_caption",
            r#"{"id":"t1","text":"Welcome to Snapshotty AI","position":"top"}"#,
        );
        assert!(!r9.is_error, "{}", r9.text);

        // 10. add_caption
        let r10 = tb.call_tool(
            "add_caption",
            r#"{"start":3.0,"end":4.5,"text":"Paused section"}"#,
        );
        assert!(!r10.is_error, "{}", r10.text);
        let added_cap = serde_json::from_str::<serde_json::Value>(&r10.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 11. replace_in_captions
        let r11 = tb.call_tool(
            "replace_in_captions",
            r#"{"find":"Export","replace":"Publish"}"#,
        );
        assert!(!r11.is_error, "{}", r11.text);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&r11.text).unwrap()["updated"],
            1
        );

        // 12. translate_captions
        let r12 = tb.call_tool("translate_captions", r#"{"language":"es"}"#);
        assert!(!r12.is_error, "{}", r12.text);

        // 13. remove_captions (delete manual caption)
        let r13 = tb.call_tool(
            "remove_captions",
            &serde_json::json!({ "id": added_cap }).to_string(),
        );
        assert!(!r13.is_error, "{}", r13.text);

        // 14. add_zoom (with on-screen text lookup!)
        let r14 = tb.call_tool(
            "add_zoom",
            r#"{"text":"Deploy Now","level":2.4,"duration":1.5}"#,
        );
        assert!(!r14.is_error, "{}", r14.text);
        let z1 = serde_json::from_str::<serde_json::Value>(&r14.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 15. update_zoom
        let r15 = tb.call_tool(
            "update_zoom",
            &serde_json::json!({ "id": z1, "level": 2.8, "transitionDuration": 0.4 }).to_string(),
        );
        assert!(!r15.is_error, "{}", r15.text);

        // 16. remove_zoom
        let r16 = tb.call_tool("remove_zoom", &serde_json::json!({ "id": z1 }).to_string());
        assert!(!r16.is_error, "{}", r16.text);

        // 17. auto_zoom_activity (clicks mode)
        let r17 = tb.call_tool("auto_zoom_activity", r#"{"on":"clicks","level":2.2}"#);
        assert!(!r17.is_error, "{}", r17.text);
        assert!(
            serde_json::from_str::<serde_json::Value>(&r17.text).unwrap()["added"]
                .as_u64()
                .unwrap()
                >= 1
        );

        // 18. add_speed
        let r18 = tb.call_tool("add_speed", r#"{"start":0.2,"end":1.4,"rate":1.5}"#);
        assert!(!r18.is_error, "{}", r18.text);
        let s1 = serde_json::from_str::<serde_json::Value>(&r18.text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 19. update_speed
        let r19 = tb.call_tool(
            "update_speed",
            &serde_json::json!({ "id": s1, "rate": 1.75 }).to_string(),
        );
        assert!(!r19.is_error, "{}", r19.text);

        // 20. remove_speed
        let r20 = tb.call_tool("remove_speed", &serde_json::json!({ "id": s1 }).to_string());
        assert!(!r20.is_error, "{}", r20.text);

        // 21. speed_up_idle
        let r21 = tb.call_tool("speed_up_idle", r#"{"minDuration":2.0,"rate":3.0}"#);
        assert!(!r21.is_error, "{}", r21.text);
        assert!(
            serde_json::from_str::<serde_json::Value>(&r21.text).unwrap()["added"]
                .as_u64()
                .unwrap()
                >= 1
        );

        // 22. set_background
        let r22 = tb.call_tool(
            "set_background",
            r#"{"background":"cyanBlue","padding":28,"cornerRadius":12,"shadow":0.4}"#,
        );
        assert!(!r22.is_error, "{}", r22.text);

        // 23. set_audio
        let r23 = tb.call_tool(
            "set_audio",
            r#"{"systemVolume":0.5,"microphoneVolume":1.2}"#,
        );
        assert!(!r23.is_error, "{}", r23.text);

        // 24. set_cursor
        let r24 = tb.call_tool(
            "set_cursor",
            r#"{"size":1.6,"smoothing":0.7,"hideWhenIdle":true,"clickEffect":"heldRing","clickSound":true}"#,
        );
        assert!(!r24.is_error, "{}", r24.text);

        // 25. set_camera
        let r25 = tb.call_tool(
            "set_camera",
            r#"{"shape":"circle","size":0.25,"position":"topRight","mirror":true,"hideStart":2.5,"hideEnd":4.0}"#,
        );
        assert!(!r25.is_error, "{}", r25.text);

        // 26. split (splits `c1` into `c1` and `c2`)
        let r26 = tb.call_tool("split", r#"{"time":6.0}"#);
        assert!(!r26.is_error, "{}", r26.text);
        let split_val: serde_json::Value = serde_json::from_str(&r26.text).unwrap();
        assert_eq!(split_val["first"], "c1");
        let second_clip = split_val["second"].as_str().unwrap().to_string();

        // 27. trim_clip
        let r27 = tb.call_tool("trim_clip", r#"{"id":"c1","trimStart":0.2}"#);
        assert!(!r27.is_error, "{}", r27.text);

        // 28. move_clip
        let r28 = tb.call_tool(
            "move_clip",
            &serde_json::json!({ "id": second_clip, "toIndex": 0 }).to_string(),
        );
        assert!(!r28.is_error, "{}", r28.text);
        // Move back so source ordering stays clean before silence cut
        let _ = tb.call_tool(
            "move_clip",
            &serde_json::json!({ "id": second_clip, "toIndex": 1 }).to_string(),
        );

        // 29. split second clip & delete_clip
        let r_split2 = tb.call_tool("split", r#"{"time":11.0}"#);
        assert!(!r_split2.is_error, "{}", r_split2.text);
        let third_clip =
            serde_json::from_str::<serde_json::Value>(&r_split2.text).unwrap()["second"]
                .as_str()
                .unwrap()
                .to_string();
        let r29 = tb.call_tool(
            "delete_clip",
            &serde_json::json!({ "id": third_clip }).to_string(),
        );
        assert!(!r29.is_error, "{}", r29.text);

        // 30. cut_range
        let r30 = tb.call_tool("cut_range", r#"{"start":10.2,"end":10.8}"#);
        assert!(!r30.is_error, "{}", r30.text);

        // 31. remove_silences
        let r31 = tb.call_tool("remove_silences", r#"{"minDuration":0.8,"padding":0.1}"#);
        assert!(!r31.is_error, "{}", r31.text);
        assert!(
            serde_json::from_str::<serde_json::Value>(&r31.text).unwrap()["cuts"]
                .as_u64()
                .unwrap()
                >= 1
        );

        tb.finish_run();
    }

    // Check recorded clickable transcript steps
    let steps = recorded_steps.lock().unwrap();
    assert!(steps.len() >= 30);
    assert!(
        steps
            .iter()
            .any(|s| s.tool_name == "cut_range" && s.time.is_some())
    );

    // Verify mutations were applied
    assert!(state.timeline_duration() < baseline_duration);
    assert_eq!(state.export_settings.audio_mode, AudioMode::CustomVolume);
    assert_eq!(
        state.cursor_settings.click_effect,
        CursorClickEffect::HeldRing
    );
    assert!(state.camera_settings.mirror);
    assert_eq!(state.captions.settings.position, CaptionPosition::Top);
    assert!(state.captions.segments[0].text.starts_with("[es]"));

    // Crucial requirement: ALL 25+ mutations in the turn collapsed into ONE undo group!
    assert_eq!(
        state.undo_stack_len(),
        1,
        "Entire Video Editor agent turn must collapse into 1 undo group!"
    );

    // Rolling back once restores the entire VideoEditorState!
    assert!(state.undo());
    assert_eq!(state.undo_stack_len(), 0);
    assert!((state.timeline_duration() - baseline_duration).abs() < 1e-6);
    assert_eq!(state.clips.len(), 1);
    assert!(state.zoom_segments.is_empty());
    assert!(state.speed_segments.is_empty());
    assert!(state.captions.segments.is_empty());
    assert_eq!(state.canvas_effects, baseline_effects);
    assert_eq!(state.cursor_settings, baseline_cursor);
    assert_eq!(state.camera_settings, baseline_camera);
}

#[test]
fn video_quick_actions_and_real_ffmpeg_pcm_silence_detection() {
    // 1. Test real ffmpeg 16kHz PCM extraction & silence detection on a generated WAV file
    let tmp = tempfile::tempdir().unwrap();
    let wav_path = tmp.path().join("speech_silence_speech.wav");
    {
        // Generate 4.0s 16kHz mono s16le WAV: 0..1s tone, 1..3s silence, 3..4s tone
        let sr = 16_000u32;
        let total = (sr * 4) as usize;
        let data_bytes = (total * 2) as u32;
        let mut buf = Vec::with_capacity(44 + data_bytes as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&sr.to_le_bytes());
        buf.extend_from_slice(&(sr * 2).to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..total {
            let sec = (i as f64) / f64::from(sr);
            let val = if (1.0..3.0).contains(&sec) {
                0i16
            } else {
                ((sec * 400.0 * std::f64::consts::TAU).sin() * 14000.0) as i16
            };
            buf.extend_from_slice(&val.to_le_bytes());
        }
        std::fs::write(&wav_path, buf).unwrap();
    }

    let extracted = VideoEditorAgentAnalyzer::extract_pcm_16k_mono(&wav_path, None).unwrap();
    let act = VideoEditorAgentAnalyzer::analyze_pcm_f32(&extracted, 16_000, 0.6, None);
    assert_eq!(act.silences.len(), 1);
    assert!((act.silences[0].start - 1.0).abs() <= 0.1);
    assert!((act.silences[0].end - 3.0).abs() <= 0.1);
    assert_eq!(act.speech.len(), 2);

    // 2. Test all 4 direct Quick Actions (`RemoveSilences`, `SpeedUpIdle`, `AutoZoomActivity`, `GenerateCaptions`)
    let (mut state, analyzer) = sample_video_state_with_studio();
    let q1 = run_video_quick_action(
        &mut state,
        analyzer.clone(),
        VideoEditorQuickAction::AutoZoomActivity { clicks_only: false },
    )
    .unwrap();
    assert!(q1.changed_count >= 1);
    assert_eq!(state.undo_stack_len(), 1);
    assert!(state.undo());

    let q2 = run_video_quick_action(
        &mut state,
        analyzer.clone(),
        VideoEditorQuickAction::SpeedUpIdle,
    )
    .unwrap();
    assert!(q2.changed_count >= 1);
    assert_eq!(state.undo_stack_len(), 1);
    assert!(state.undo());

    let q3 = run_video_quick_action(
        &mut state,
        analyzer.clone(),
        VideoEditorQuickAction::GenerateCaptions,
    )
    .unwrap();
    assert!(q3.summary.contains("2"));
    assert_eq!(state.undo_stack_len(), 1);
    assert!(state.undo());

    let q4 = run_video_quick_action(&mut state, analyzer, VideoEditorQuickAction::RemoveSilences)
        .unwrap();
    assert!(q4.changed_count >= 1);
    assert!(state.timeline_duration() < 12.0);
    assert_eq!(state.undo_stack_len(), 1);
    assert!(state.undo());
    assert!((state.timeline_duration() - 12.0).abs() < 1e-6);
}

// =============================================================================
// 3. AgentBridge Token Lifecycle, Expiry & `allows_tool_images` Enforcement
// =============================================================================

#[test]
fn agent_bridge_token_lifecycle_expiry_and_image_gating() {
    let bridge = AgentBridge::new();
    let (state, analysis) = sample_annotate_state();
    let shot = AgentToolImage::from_rgba_jpeg(&state.source_image).unwrap();
    let shared_state = Arc::new(Mutex::new(state));
    let tb = Arc::new(Mutex::new(AnnotateAgentToolbox::from_shared(
        Arc::clone(&shared_state),
        AgentSurface::Annotate,
        Some(analysis.clone()),
    )));

    let window_id = Uuid::new_v4();
    let token = bridge.register_session(tb, Some(shot.clone()), true, Some(window_id));
    assert_eq!(token.len(), 64, "256-bit hex token must be 64 hex chars");
    assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
    assert!(bridge.is_session_active(&token));

    // `agent.tools` includes all 17 Annotate tools + `get_snapshot`
    let list = bridge
        .handle_tools(&AgentToolsParams {
            session: token.clone(),
        })
        .unwrap();
    assert_eq!(list.tools.len(), 18);
    assert!(list.tools.iter().any(|t| t.name == "get_snapshot"));

    // `get_snapshot` returns base64 JPEG when `allows_tool_images == true`
    let snap_res = bridge
        .handle_call(&AgentCallParams {
            session: token.clone(),
            name: "get_snapshot".to_string(),
            arguments: "{}".to_string(),
        })
        .unwrap();
    assert!(!snap_res.is_error);
    assert!(snap_res.image.is_some());

    // Mutate via `agent.call`
    let box_res = bridge
        .handle_call(&AgentCallParams {
            session: token.clone(),
            name: "add_box".to_string(),
            arguments: r#"{"target":"t1","color":"green"}"#.to_string(),
        })
        .unwrap();
    assert!(!box_res.is_error);
    assert_eq!(shared_state.lock().unwrap().annotations.len(), 1);

    // Closing the window immediately invalidates the session token!
    assert_eq!(bridge.close_window_sessions(window_id), 1);
    assert!(!bridge.is_session_active(&token));
    let expired_err = bridge
        .handle_tools(&AgentToolsParams {
            session: token.clone(),
        })
        .unwrap_err();
    assert_eq!(expired_err.code, CliErrorCode::NotAuthorized);

    // Test `allows_tool_images == false` (`ai_send_image == false`):
    // `get_snapshot` is hidden & rejected, and tool-returned images (`get_frame`) are stripped!
    let (vstate, vanalyzer) = sample_video_state_with_studio();
    let vtb = Arc::new(Mutex::new(VideoEditorAgentToolbox::owned(
        vstate, vanalyzer,
    )));
    let guard = bridge.open_session(vtb, Some(shot), false, None);
    let no_img_token = guard.token().to_string();

    let vtools = bridge
        .handle_tools(&AgentToolsParams {
            session: no_img_token.clone(),
        })
        .unwrap();
    assert!(!vtools.tools.iter().any(|t| t.name == "get_snapshot"));

    let frame_call = bridge
        .handle_call(&AgentCallParams {
            session: no_img_token.clone(),
            name: "get_frame".to_string(),
            arguments: r#"{"time":1.0}"#.to_string(),
        })
        .unwrap();
    assert!(!frame_call.is_error);
    assert!(
        frame_call.image.is_none(),
        "Tool images must be stripped when allows_tool_images is false!"
    );

    // Dropping `AgentBridgeSessionGuard` immediately invalidates the token!
    drop(guard);
    let after_drop = bridge
        .handle_call(&AgentCallParams {
            session: no_img_token,
            name: "get_timeline".to_string(),
            arguments: "{}".to_string(),
        })
        .unwrap_err();
    assert_eq!(after_drop.code, CliErrorCode::NotAuthorized);
}

// =============================================================================
// 4. AgentRemoteConsent Scope Isolation (`annotate` vs `video-media` vs `automation`)
// =============================================================================

#[test]
fn remote_consent_scope_isolation_and_host_change_invalidation() {
    let model_id = Uuid::new_v4();
    let ep_a = make_endpoint_model(
        model_id,
        "Cloud Vision",
        "https://api.example.com:8443/v1",
        "gpt-4o-mini",
    );
    let dest_ep = AgentRemoteDestination::for_endpoint(&ep_a).unwrap();
    assert_eq!(
        dest_ep.id,
        format!("endpoint:{}@https:api.example.com:8443", model_id)
    );

    // Loopback endpoints never require remote consent
    let loopback = make_endpoint_model(
        Uuid::new_v4(),
        "Local Server",
        "http://127.0.0.1:11434/v1",
        "qwen2.5vl",
    );
    assert!(AgentRemoteDestination::for_endpoint(&loopback).is_none());

    let dest_cli = AgentRemoteDestination::for_cli("claude", "Claude Code");
    assert_eq!(dest_cli.id, "cli:claude");

    let mut consent = AgentRemoteConsent::new();

    // 1. Grant `annotate` -> does NOT cover `video-media` or `automation`
    let k1 = consent.grant(&dest_ep, ConsentScope::Annotate);
    assert!(k1.ends_with("#annotate"));
    assert!(consent.is_consented(&dest_ep, ConsentScope::Annotate));
    assert!(!consent.is_consented(&dest_ep, ConsentScope::VideoMedia));
    assert!(!consent.is_consented(&dest_ep, ConsentScope::Automation));

    // 2. Grant `video-media` on CLI -> does NOT cover `annotate` or `automation`
    let k2 = consent.grant(&dest_cli, ConsentScope::VideoMedia);
    assert_eq!(k2, "cli:claude#video-media");
    assert!(!consent.is_consented(&dest_cli, ConsentScope::Annotate));
    assert!(consent.is_consented(&dest_cli, ConsentScope::VideoMedia));
    assert!(!consent.is_consented(&dest_cli, ConsentScope::Automation));

    // 3. Grant `automation` -> isolated from `annotate` and `video-media`
    consent.grant(&dest_cli, ConsentScope::Automation);
    assert!(consent.is_consented(&dest_cli, ConsentScope::Automation));
    assert!(!consent.is_consented(&dest_cli, ConsentScope::Annotate));

    // 4. Changing endpoint host or port invalidates consent even with identical UUID!
    let mut ep_changed_host = ep_a.clone();
    ep_changed_host.base_url = "https://evil.example.org:8443/v1".to_string();
    let dest_changed = AgentRemoteDestination::for_endpoint(&ep_changed_host).unwrap();
    assert!(!consent.is_consented(&dest_changed, ConsentScope::Annotate));

    // Round-trip via AnnotatePreferences
    let mut prefs = AnnotatePreferences::default();
    consent.apply_to_preferences(&mut prefs);
    let restored = AgentRemoteConsent::from_preferences(&prefs);
    assert_eq!(restored, consent);
}

// =============================================================================
// 5. OpenAI Endpoint Provider: Plan-Mode JSON Fallback, Tools Mode & Capability Probe
// =============================================================================

fn spawn_mock_http_server<F>(
    max_requests: usize,
    handler: F,
) -> (String, std::thread::JoinHandle<()>)
where
    F: Fn(usize, &serde_json::Value) -> (u16, serde_json::Value) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}/v1", addr.port());

    let handle = std::thread::spawn(move || {
        for idx in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(rest) = lower.strip_prefix("content-length:") {
                    content_len = rest.trim().parse::<usize>().unwrap_or(0);
                }
            }
            let mut body_bytes = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body_bytes);
            let req_json: serde_json::Value =
                serde_json::from_slice(&body_bytes).unwrap_or_default();

            let (status, resp_val) = handler(idx, &req_json);
            let resp_body = serde_json::to_vec(&resp_val).unwrap();
            let reason = if status == 200 { "OK" } else { "Bad Request" };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&resp_body);
            let _ = stream.flush();
        }
    });

    (base_url, handle)
}

#[test]
fn openai_endpoint_falls_back_from_tools_to_json_plan_mode_and_caches_capability() {
    let seen_tools_field = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen_tools_field);

    // Request 0: includes `tools` -> mock server returns 400 "This model does not support tools"
    // Request 1: automatic fallback to JSON plan mode (no `tools` field!) -> returns fenced JSON ops
    // Request 2 (second prompt run): cached `supports_tools = Some(false)` -> goes straight to plan mode!
    let (base_url, server_thread) = spawn_mock_http_server(3, move |_idx, req| {
        if req.get("tools").is_some() {
            seen_clone.fetch_add(1, Ordering::SeqCst);
            (
                400,
                serde_json::json!({
                    "error": { "message": "This model does not support tools or function calling." }
                }),
            )
        } else {
            (
                200,
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "```json\n{\"ops\":[{\"tool\":\"add_box\",\"args\":{\"target\":\"t1\",\"color\":\"red\"}},{\"tool\":\"add_blur\",\"args\":{\"target\":\"t2\"}}],\"reply\":\"Boxed Sign In and blurred credentials.\"}\n```"
                        }
                    }]
                }),
            )
        }
    });

    let model = make_endpoint_model(
        Uuid::new_v4(),
        "Local Mock LLM",
        base_url,
        "plan-only-model",
    );
    let cap_store = EndpointCapabilityStore::new_in_memory();
    let provider =
        OpenAiEndpointProvider::new(model.clone(), Some("test-key".into()), cap_store.clone());

    let (mut state, analysis) = sample_annotate_state();
    let mut tb =
        AnnotateAgentToolbox::with_analysis(&mut state, AgentSurface::Annotate, analysis.clone());
    tb.begin_run();

    let req = AgentRequest::new(AgentSurface::Annotate, "Box Sign In and blur secrets");
    let out = provider.run(&req, &mut tb).unwrap();
    tb.finish_run();

    assert_eq!(out.reply, "Boxed Sign In and blurred credentials.");
    assert_eq!(cap_store.get(&model).supports_tools, Some(false));
    assert_eq!(seen_tools_field.load(Ordering::SeqCst), 1);

    // Second run uses cached `supports_tools == Some(false)` and never sends `tools` again!
    tb.begin_run();
    let out2 = provider.run(&req, &mut tb).unwrap();
    tb.finish_run();
    assert_eq!(out2.reply, "Boxed Sign In and blurred credentials.");
    assert_eq!(
        seen_tools_field.load(Ordering::SeqCst),
        1,
        "Cached plan-only capability must skip tools probe on subsequent turns"
    );

    drop(tb);
    assert_eq!(state.annotations.len(), 4);
    server_thread.join().unwrap();
}

#[test]
fn openai_endpoint_tools_mode_and_capability_probe() {
    // 2 requests for probe_endpoint (`ping` tool call + 16x16 PNG vision check)
    let (probe_url, probe_thread) = spawn_mock_http_server(2, move |idx, req| {
        if idx == 0 {
            assert_eq!(req["tools"][0]["function"]["name"], "ping");
            (
                200,
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "tool_calls": [{
                                "id": "call_ping_1",
                                "type": "function",
                                "function": { "name": "ping", "arguments": "{}" }
                            }]
                        }
                    }]
                }),
            )
        } else {
            let content_arr = req["messages"][0]["content"].as_array().unwrap();
            assert!(content_arr.iter().any(|p| {
                p["image_url"]["url"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("data:image/png;base64,"))
            }));
            (
                200,
                serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": "Red" } }]
                }),
            )
        }
    });

    let model = make_endpoint_model(
        Uuid::new_v4(),
        "Probed Endpoint",
        probe_url,
        "vision-tools-v1",
    );
    let store = EndpointCapabilityStore::new_in_memory();
    let probe_res = EndpointCapabilityProbe::probe_endpoint(
        &model,
        Some("sk-test"),
        Some(&store),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(probe_res.supports_tools, Some(true));
    assert!(probe_res.supports_vision);
    assert_eq!(store.get(&model).supports_tools, Some(true));
    assert_eq!(store.get(&model).supports_vision, Some(true));
    probe_thread.join().unwrap();
}

// =============================================================================
// 6. CLI Adapter Command Construction (`Claude`, `Codex`, `OpenCode`), Timeout & Describe
// =============================================================================

#[test]
fn cli_adapter_constructs_claude_codex_and_opencode_invocations_and_enforces_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = SnapshottyPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("state"),
    );

    let token = AgentBridge::generate_session_token();
    let socket = paths.cli_socket_path();

    // 1. Claude Code invocation + MCP config
    let claude_inv = AgentCliAdapter::build_invocation(&CliInvocationParams {
        kind: AgentCliKind::Claude,
        cli_binary: PathBuf::from("/usr/local/bin/claude"),
        snapshotty_binary: PathBuf::from("/usr/local/bin/snapshotty"),
        session_token: token.clone(),
        socket_path: Some(socket.clone()),
        working_dir: paths.agent_work_dir("claude"),
        system_prompt: "System rules".to_string(),
        user_prompt: "Blur secrets".to_string(),
        model: Some("claude-sonnet-4-5".to_string()),
        effort: Some("high".to_string()),
        resume_session_id: Some("sess-claude-42".to_string()),
        screenshot_jpeg: Some(vec![0xFF, 0xD8, 0xFF, 0xD9]),
    })
    .unwrap();

    // Check 0700 dir permissions and 0600 temp file permissions
    let dir_mode = std::fs::metadata(&claude_inv.working_dir)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
    let file_mode = std::fs::metadata(&claude_inv.temp_files[0])
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);

    assert!(claude_inv.args.contains(&"--strict-mcp-config".to_string()));
    assert!(claude_inv.args.contains(&"mcp__snapshotty".to_string()));
    assert!(claude_inv.args.contains(&"--resume".to_string()));
    assert!(claude_inv.args.contains(&"sess-claude-42".to_string()));
    assert!(claude_inv.args.contains(&"--effort".to_string()));
    let mcp_cfg: serde_json::Value =
        serde_json::from_str(claude_inv.mcp_config_json.as_deref().unwrap()).unwrap();
    assert_eq!(
        mcp_cfg["mcpServers"]["snapshotty"]["command"],
        "/usr/local/bin/snapshotty"
    );
    assert_eq!(mcp_cfg["mcpServers"]["snapshotty"]["args"][0], "mcp");
    assert_eq!(
        mcp_cfg["mcpServers"]["snapshotty"]["env"]["SNAPSHOTTY_AGENT_SESSION"],
        token
    );
    claude_inv.cleanup_temp_files();

    // 2. Codex invocation (fresh with screenshot + resume variant)
    let codex_fresh = AgentCliAdapter::build_invocation(&CliInvocationParams {
        kind: AgentCliKind::Codex,
        cli_binary: PathBuf::from("/usr/local/bin/codex"),
        snapshotty_binary: PathBuf::from("/usr/local/bin/snapshotty"),
        session_token: token.clone(),
        socket_path: Some(socket.clone()),
        working_dir: paths.agent_work_dir("codex"),
        system_prompt: "System rules".to_string(),
        user_prompt: "Cut silence".to_string(),
        model: Some("gpt-5-codex".to_string()),
        effort: Some("medium".to_string()),
        resume_session_id: None,
        screenshot_jpeg: Some(vec![0xFF, 0xD8, 0xFF, 0xD9]),
    })
    .unwrap();
    assert_eq!(codex_fresh.args[0], "exec");
    assert!(
        codex_fresh
            .args
            .iter()
            .any(|a| a.contains("mcp_servers.snapshotty.command="))
    );
    assert!(
        codex_fresh
            .args
            .iter()
            .any(|a| a.contains("SNAPSHOTTY_AGENT_SESSION"))
    );
    assert!(codex_fresh.args.contains(&"--image".to_string()));
    assert_eq!(codex_fresh.args.last().unwrap(), "-");
    codex_fresh.cleanup_temp_files();

    let codex_resume = AgentCliAdapter::build_invocation(&CliInvocationParams {
        kind: AgentCliKind::Codex,
        cli_binary: PathBuf::from("/usr/local/bin/codex"),
        snapshotty_binary: PathBuf::from("/usr/local/bin/snapshotty"),
        session_token: token.clone(),
        socket_path: None,
        working_dir: paths.agent_work_dir("codex"),
        system_prompt: "System rules".to_string(),
        user_prompt: "Now add zoom".to_string(),
        model: None,
        effort: None,
        resume_session_id: Some("thread-99".to_string()),
        screenshot_jpeg: None,
    })
    .unwrap();
    assert_eq!(&codex_resume.args[0..2], &["exec", "resume"]);
    assert!(codex_resume.args.contains(&"thread-99".to_string()));
    codex_resume.cleanup_temp_files();

    // 3. OpenCode invocation
    let opencode_inv = AgentCliAdapter::build_invocation(&CliInvocationParams {
        kind: AgentCliKind::OpenCode,
        cli_binary: PathBuf::from("/usr/local/bin/opencode"),
        snapshotty_binary: PathBuf::from("/usr/local/bin/snapshotty"),
        session_token: token,
        socket_path: Some(socket),
        working_dir: paths.agent_work_dir("opencode"),
        system_prompt: "System rules".to_string(),
        user_prompt: "Highlight header".to_string(),
        model: Some("anthropic/claude-sonnet-4".to_string()),
        effort: Some("high".to_string()),
        resume_session_id: Some("oc-sess-7".to_string()),
        screenshot_jpeg: None,
    })
    .unwrap();
    assert_eq!(
        &opencode_inv.args[0..4],
        &["run", "--standalone", "--format", "json"]
    );
    assert!(opencode_inv.args.contains(&"--session".to_string()));
    assert!(opencode_inv.args.contains(&"oc-sess-7".to_string()));
    assert!(opencode_inv.env.iter().any(|(k, _)| k == "OPENCODE_CONFIG"));
    assert!(opencode_inv.stdin_data.is_none());
    let oc_cfg: serde_json::Value =
        serde_json::from_str(opencode_inv.mcp_config_json.as_deref().unwrap()).unwrap();
    assert_eq!(oc_cfg["permission"]["bash"], "deny");
    assert_eq!(oc_cfg["permission"]["edit"], "deny");
    opencode_inv.cleanup_temp_files();

    // 4. Verify CLI stream-json event parser & process-group timeout termination
    let evs = AgentCliEventParser::parse_line(
        AgentCliKind::Claude,
        r#"{"type":"result","session_id":"s-123","is_error":false,"result":"Added box."}"#,
    );
    assert_eq!(
        evs,
        vec![
            CliStreamEvent::Session("s-123".into()),
            CliStreamEvent::Message("Added box.".into()),
        ]
    );

    let sleep_inv = CliInvocation {
        kind: AgentCliKind::Claude,
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".to_string(), "sleep 30".to_string()],
        env: Vec::new(),
        stdin_data: None,
        working_dir: paths.agent_work_dir("claude"),
        temp_files: Vec::new(),
        mcp_config_json: None,
    };
    let timeout_err =
        execute_cli_invocation(&sleep_inv, Duration::from_millis(150), None).unwrap_err();
    assert!(matches!(timeout_err, AgentProviderError::Failed(msg) if msg.contains("timed out")));
}

#[test]
fn ai_describe_runner_supports_write_result_prose_fallback_and_automation_consent() {
    let runner = AiDescribeRunner::new();
    let img = RgbaImage::from_pixel(320, 200, Rgba([30, 40, 50, 255]));
    let remote_dest = AgentRemoteDestination::for_cli("claude", "Claude Code");

    // 1. Non-interactive fails if `#automation` is not consented (even if `#annotate` IS consented!)
    let mut consent = AgentRemoteConsent::new();
    consent.grant(&remote_dest, ConsentScope::Annotate);

    let provider_tool = MockAgentProvider::with_script(vec![MockScriptTurn::new(
        vec![(
            "write_result".to_string(),
            serde_json::json!({ "text": "Login dialog with Sign In button" }),
        )],
        "Done",
    )])
    .with_remote_destination(remote_dest.clone());

    let err = runner
        .run_non_interactive(&provider_tool, &img, "Describe UI", &consent)
        .unwrap_err();
    assert!(matches!(err, AiDescribeError::ConsentRequired { .. }));

    // 2. Interactive grants `#automation` and returns `write_result` output
    let text = runner
        .run_interactive(&provider_tool, &img, "Describe UI", &mut consent, |_, _| {
            true
        })
        .unwrap();
    assert_eq!(text, "Login dialog with Sign In button");
    assert!(consent.is_consented(&remote_dest, ConsentScope::Automation));

    // 3. Plain-prose fallback when provider replies with text without calling `write_result`
    let prose_provider = MockAgentProvider::with_script(vec![MockScriptTurn::new(
        Vec::new(),
        "Plain prose summary from model",
    )]);
    let fallback_text = runner
        .run_non_interactive(&prose_provider, &img, "Summarize", &consent)
        .unwrap();
    assert_eq!(fallback_text, "Plain prose summary from model");
}

#[test]
fn automatic_provider_never_falls_back_to_remote_server() {
    let remote = make_endpoint_model(
        Uuid::new_v4(),
        "Remote Endpoint",
        "https://api.example.com/v1",
        "gpt-4o",
    );
    let local_bad = LocalOllamaProvider::validate_loopback_only("https://api.example.com");
    assert!(local_bad.is_err());

    // Even when a remote endpoint is configured in preferences, `Automatic` must NOT silently select it!
    let prefs = AnnotatePreferences {
        ai_provider: "automatic".to_string(),
        ..AnnotatePreferences::default()
    };
    let selection = AgentProviderSelection::from_persisted(&prefs.ai_provider);
    assert_eq!(selection, AgentProviderSelection::Automatic);

    let tmp = tempfile::tempdir().unwrap();
    let paths = SnapshottyPaths::from_roots(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("state"),
    );
    let bridge = AgentBridge::new();
    let caps = EndpointCapabilityStore::new_in_memory();

    let resolved = AgentProviderResolver::resolve(
        &selection,
        &prefs,
        &[remote],
        |_| Some("sk-secret".to_string()),
        &bridge,
        &paths,
        &caps,
        None,
    );
    if let Ok(provider) = resolved {
        assert!(
            provider.remote_destination().is_none(),
            "Automatic mode must never resolve to a remote destination!"
        );
    }
}
