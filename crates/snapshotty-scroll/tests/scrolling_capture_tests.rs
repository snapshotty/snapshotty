use image::{Rgba, RgbaImage};
use snapshotty_core::{Point, Rect};
use snapshotty_scroll::{
    AutoScrollPhase, AutoScrollStitchAction, AutoScrollStopReason, CommitFrameSource, LumaPlane,
    PreviewTruthState, ScrollDetectionAccumulator, ScrollEventOutcome, ScrollFlushDecision,
    ScrollGear, ScrollingCaptureAutoScrollController, ScrollingCaptureAutoScrollPolicy,
    ScrollingCaptureCommitScheduler, ScrollingCaptureConfiguration,
    ScrollingCaptureEdgeDimmingDetector, ScrollingCaptureFrameRing, ScrollingCaptureOffsetVerifier,
    ScrollingCapturePhase, ScrollingCaptureSessionMetrics, ScrollingCaptureSessionModel,
    ScrollingCaptureStickyEdges, ScrollingCaptureStitcher, ScrollingRuntimeState, StaticSides,
    StitchAlignmentPath, StitchOutcome, StitchSafety, StitchUpdate, TimestampedFrame, Verdict,
};

/// Generates a rich synthetic virtual document image with unique contrasty rows
/// (avoiding repeating patterns) plus optional sticky header, sticky footer,
/// and static left sidebar.
fn make_virtual_document(width: u32, total_content_height: u32, sidebar_width: u32) -> RgbaImage {
    let mut img = RgbaImage::new(width, total_content_height);
    for y in 0..total_content_height {
        // Unique pseudo-random row seed so every row has distinct horizontal contrast.
        let row_hash = (y.wrapping_mul(2654435761)) ^ (y >> 3);
        let band = y / 18;
        let in_band = y % 18;
        for x in 0..width {
            if x < sidebar_width {
                // Static sidebar pattern (would be identical across frames when copied).
                let side_pix = if (x + y) % 12 < 6 { 50u8 } else { 200u8 };
                img.put_pixel(x, y, Rgba([side_pix, side_pix, 220, 255]));
                continue;
            }
            // High-contrast text-like horizontal modulation unique to `y`.
            let cell = (x - sidebar_width) / 7;
            let bit = ((row_hash >> (cell % 24)) ^ (band.wrapping_mul(31)) ^ cell) & 1;
            let lum = if in_band < 12 && bit == 1 {
                let r = ((y * 7 + x * 3) % 140) as u8;
                let g = ((y * 11 + x * 5) % 140) as u8;
                let b = ((y * 13 + x * 7) % 140) as u8;
                Rgba([r, g, b, 255])
            } else {
                Rgba([242, 244, 248, 255])
            };
            img.put_pixel(x, y, lum);
        }
    }
    img
}

/// Renders a viewport frame from `doc` at vertical scroll offset `scroll_y`,
/// overlaying a sticky top header, sticky bottom footer, static sidebar, and
/// optional bottom-edge fade depth.
#[allow(clippy::too_many_arguments)]
fn render_viewport(
    doc: &RgbaImage,
    viewport_height: u32,
    scroll_y: u32,
    header_height: u32,
    footer_height: u32,
    sidebar_width: u32,
    fade_depth: u32,
) -> RgbaImage {
    let width = doc.width();
    let mut frame = RgbaImage::new(width, viewport_height);
    let content_bottom = viewport_height - footer_height;

    for y in 0..viewport_height {
        for x in 0..width {
            if y < header_height {
                // Sticky top header with distinctive contrasty pattern (blueish bar).
                let accent = if (x / 10 + y / 4) % 2 == 0 {
                    30u8
                } else {
                    190u8
                };
                frame.put_pixel(x, y, Rgba([20, accent, 210, 255]));
            } else if y >= content_bottom {
                // Sticky bottom footer with distinctive contrasty pattern (greenish bar).
                let accent = if (x / 8 + (y - content_bottom) / 4).is_multiple_of(2) {
                    40u8
                } else {
                    205u8
                };
                frame.put_pixel(x, y, Rgba([30, 180, accent, 255]));
            } else if x < sidebar_width {
                // Static left sidebar (unchanged across scroll positions).
                let s = if (x / 6 + y / 6) % 2 == 0 {
                    45u8
                } else {
                    215u8
                };
                frame.put_pixel(x, y, Rgba([s, 60, 90, 255]));
            } else {
                // Scrolled content region.
                let doc_y = scroll_y + (y - header_height);
                let mut px = *doc.get_pixel(x, doc_y);

                // Apply bottom-edge fade over the last `fade_depth` rows above footer.
                if fade_depth > 0 && y >= content_bottom.saturating_sub(fade_depth) {
                    let dist_from_bottom = content_bottom - 1 - y;
                    let alpha = 1.0 - (dist_from_bottom as f64) / (fade_depth as f64);
                    // Fade strongly toward white (248) so luma differs from crisp content.
                    let blend = (alpha * 0.75).clamp(0.0, 0.9);
                    px[0] = ((f64::from(px[0]) * (1.0 - blend)) + 248.0 * blend) as u8;
                    px[1] = ((f64::from(px[1]) * (1.0 - blend)) + 248.0 * blend) as u8;
                    px[2] = ((f64::from(px[2]) * (1.0 - blend)) + 248.0 * blend) as u8;
                }
                frame.put_pixel(x, y, px);
            }
        }
    }
    frame
}

#[test]
fn multi_frame_stitch_excludes_sticky_header_footer_and_sidebar() {
    let width = 560;
    let viewport_height = 480;
    let header_h = 60;
    let footer_h = 52;
    let sidebar_w = 110;
    let step = 80;
    let steps = 10; // >= 8 moving rounds so sticky header/footer/sidebar votes freeze cleanly.
    let doc = make_virtual_document(width, 2400, sidebar_w);

    let mut stitcher = ScrollingCaptureStitcher::new();
    let f0 = render_viewport(&doc, viewport_height, 0, header_h, footer_h, sidebar_w, 0);
    let init = stitcher.start(&f0).expect("start should succeed");
    assert_eq!(init.outcome, StitchOutcome::Initialized);
    assert_eq!(init.output_height, viewport_height);

    for i in 1..=steps {
        let fi = render_viewport(
            &doc,
            viewport_height,
            i * step,
            header_h,
            footer_h,
            sidebar_w,
            0,
        );
        let update = stitcher
            .append(
                &fi,
                ScrollingCaptureConfiguration::MAX_OUTPUT_HEIGHT,
                Some(-(step as i32)),
                false,
                false,
                false,
            )
            .expect("append should produce update");
        assert_eq!(
            update.outcome,
            StitchOutcome::Appended(step),
            "step {i} failed: {:?}",
            update.outcome
        );
    }

    let expected_height = viewport_height + steps * step;
    assert_eq!(stitcher.output_height(), expected_height);
    assert!(stitcher.sticky_edges().top >= header_h as usize);
    assert!(stitcher.sticky_edges().bottom >= footer_h as usize);
    assert!(stitcher.static_sides().leading >= sidebar_w as usize);

    let merged = stitcher.merged_image().expect("merged image");
    assert_eq!(merged.width(), width);
    assert_eq!(merged.height(), expected_height);

    // Verify header appears ONCE at the top, footer appears ONCE at the bottom,
    // and interior content rows are continuous without duplicated header/footer bands.
    let sample_x = sidebar_w + 50;
    // Top header pixel check (row 10).
    let header_px = merged.get_pixel(sample_x, 10);
    assert_eq!(header_px[0], 20);
    assert_eq!(header_px[2], 210);

    // Bottom footer pixel check (10px from bottom).
    let footer_px = merged.get_pixel(sample_x, expected_height - 10);
    assert_eq!(footer_px[0], 30);
    assert_eq!(footer_px[1], 180);

    // Interior check: ensure no header/footer blue/green bar leaked into interior content!
    for y in (header_h + 10)..(expected_height - footer_h - 10) {
        let p = merged.get_pixel(sample_x, y);
        let is_header = p[0] == 20 && p[2] == 210;
        let is_footer = p[0] == 30 && p[1] == 180 && (p[2] == 40 || p[2] == 205);
        assert!(
            !is_header && !is_footer,
            "sticky chrome leaked into stitched interior at row {y}: {p:?}"
        );
    }

    // Verify thumbnail preview scaling preserves aspect ratio within bounds.
    let preview = stitcher.preview_image(220, 420).expect("preview");
    assert!(preview.width() <= 220 && preview.height() <= 420);
    assert!(preview.width() > 0 && preview.height() > 0);
}

#[test]
fn bottom_fade_tail_clearance_prevents_faded_seams_in_committed_slices() {
    let width = 480;
    let viewport_height = 500;
    let fade_depth = 50;
    let doc = make_virtual_document(width, 2000, 0);

    // Verify direct detector measurement first.
    let f0 = render_viewport(&doc, viewport_height, 0, 0, 0, 0, fade_depth);
    let f1 = render_viewport(&doc, viewport_height, 80, 0, 0, 0, fade_depth);
    let p0 = LumaPlane::from_rgba_image(&f0).unwrap();
    let p1 = LumaPlane::from_rgba_image(&f1).unwrap();
    let measured =
        ScrollingCaptureEdgeDimmingDetector::dimmed_depth(&p0, &p1, 80, 0, 0, 0, None, 0.4)
            .expect("fade depth should be measurable");
    assert!(
        measured >= 30 && measured <= fade_depth as usize + 5,
        "unexpected measured fade depth: {measured}"
    );

    let mut detector = ScrollingCaptureEdgeDimmingDetector::new();
    let mut stitcher_steps = 0;
    for i in 1..=10 {
        let prev = render_viewport(&doc, viewport_height, (i - 1) * 80, 0, 0, 0, fade_depth);
        let curr = render_viewport(&doc, viewport_height, i * 80, 0, 0, 0, fade_depth);
        let lp = LumaPlane::from_rgba_image(&prev).unwrap();
        let lc = LumaPlane::from_rgba_image(&curr).unwrap();
        if detector.observe(&lp, &lc, 80, 0, 0, 0, None).is_some() {
            stitcher_steps += 1;
        }
    }
    assert_eq!(stitcher_steps, 8);
    assert!(detector.is_settled());
    let clearance = detector.edge_clearance(viewport_height as usize);
    let expected_clearance =
        (detector.measured_dimmed_depth().unwrap() + 60).clamp(80, viewport_height as usize / 3);
    assert_eq!(clearance, expected_clearance);

    // Run full stitcher with faded viewports: rows carried past the fade zone
    // must match the crisp virtual document pixels!
    let mut stitcher = ScrollingCaptureStitcher::new();
    stitcher.start(&f0).unwrap();
    for i in 1..=6 {
        let fi = render_viewport(&doc, viewport_height, i * 80, 0, 0, 0, fade_depth);
        let upd = stitcher
            .append(&fi, 32_768, Some(-80), false, false, false)
            .unwrap();
        assert_eq!(upd.outcome, StitchOutcome::Appended(80));
    }
    assert!(stitcher.measured_dimmed_depth().unwrap_or(0) > 0);
    let merged = stitcher.merged_image().unwrap();
    assert_eq!(merged.height(), viewport_height + 6 * 80);

    // Check row 470 (which sat inside the faded band of f0, but was carried clear
    // by later frames) matches crisp `doc` pixels rather than faded f0 pixels.
    let test_row = 470u32;
    let test_x = 200u32;
    assert_eq!(
        merged.get_pixel(test_x, test_row),
        doc.get_pixel(test_x, test_row)
    );
}

#[test]
fn blank_page_one_viewport_boundary_stop_and_duplicate_frame_boundary() {
    let width = 320;
    let height = 300;

    // 1. Duplicate frame immediately returns IgnoredNoMovement { likely_reached_boundary: true }.
    let doc = make_virtual_document(width, 800, 0);
    let f0 = render_viewport(&doc, height, 0, 0, 0, 0, 0);
    let mut dup_stitcher = ScrollingCaptureStitcher::new();
    dup_stitcher.start(&f0).unwrap();
    let dup_upd = dup_stitcher
        .append(&f0, 32_768, Some(-60), false, false, false)
        .unwrap();
    assert_eq!(
        dup_upd.outcome,
        StitchOutcome::IgnoredNoMovement {
            likely_reached_boundary: true
        }
    );
    assert!(dup_upd.likely_reached_boundary);
    assert_eq!(
        dup_upd.alignment_debug.unwrap().path,
        StitchAlignmentPath::DuplicateBoundary
    );

    // 2. Blank page crossing stops after 1 viewport (300px) of blank rows.
    let blank = RgbaImage::from_pixel(width, height, Rgba([250, 250, 250, 255]));
    let mut blank_stitcher = ScrollingCaptureStitcher::new();
    blank_stitcher.start(&blank).unwrap();

    // Steps of 100px: first 3 appends cross 100, 200, 300 blank rows (<= 1 viewport = 300).
    for step in 1..=3 {
        let upd = blank_stitcher
            .append(&blank, 32_768, Some(-100), false, false, false)
            .unwrap();
        assert_eq!(
            upd.outcome,
            StitchOutcome::Appended(100),
            "blank crossing step {step} should succeed within 1 viewport"
        );
    }
    // 4th step (400 > 300) must stop with likely_reached_boundary = true.
    let stopped = blank_stitcher
        .append(&blank, 32_768, Some(-100), false, false, false)
        .unwrap();
    assert_eq!(
        stopped.outcome,
        StitchOutcome::IgnoredNoMovement {
            likely_reached_boundary: true
        }
    );
    assert!(stopped.likely_reached_boundary);
}

#[test]
fn height_limit_clamping_respects_max_output_height() {
    assert_eq!(ScrollingCaptureConfiguration::MAX_OUTPUT_HEIGHT, 32_768);

    let width = 400;
    let viewport_h = 320;
    let doc = make_virtual_document(width, 1600, 0);
    let mut stitcher = ScrollingCaptureStitcher::new();
    let f0 = render_viewport(&doc, viewport_h, 0, 0, 0, 0, 0);
    stitcher.start(&f0).unwrap();

    // Limit at 450px: step 1 (100px -> 420px), step 2 (100px clamped to 30px -> 450px).
    let f1 = render_viewport(&doc, viewport_h, 100, 0, 0, 0, 0);
    let u1 = stitcher
        .append(&f1, 450, Some(-100), false, false, false)
        .unwrap();
    assert_eq!(u1.outcome, StitchOutcome::Appended(100));
    assert_eq!(u1.output_height, 420);

    let f2 = render_viewport(&doc, viewport_h, 200, 0, 0, 0, 0);
    let u2 = stitcher
        .append(&f2, 450, Some(-100), true, false, false)
        .unwrap();
    assert_eq!(u2.outcome, StitchOutcome::ReachedHeightLimit);
    assert_eq!(u2.output_height, 450);
    assert_eq!(u2.merged_image.unwrap().height(), 450);

    // Subsequent append immediately reports ReachedHeightLimit without growing.
    let f3 = render_viewport(&doc, viewport_h, 300, 0, 0, 0, 0);
    let u3 = stitcher
        .append(&f3, 450, Some(-100), false, false, false)
        .unwrap();
    assert_eq!(u3.outcome, StitchOutcome::ReachedHeightLimit);
    assert_eq!(u3.output_height, 450);
}

#[test]
fn frame_ring_capacity_8_and_commit_scheduler_coalescing() {
    let mut ring = ScrollingCaptureFrameRing::default();
    assert_eq!(ring.capacity(), 8);
    assert!(ring.is_empty());

    let dummy = RgbaImage::new(16, 16);
    for seq in 1..=12u64 {
        ring.push(TimestampedFrame::new(seq, seq * 33, dummy.clone()));
    }

    assert_eq!(ring.len(), 8);
    assert_eq!(ring.frames().front().unwrap().sequence, 5);
    assert_eq!(ring.latest().unwrap().sequence, 12);
    assert_eq!(ring.newest_after(10).unwrap().sequence, 12);
    assert!(ring.newest_after(12).is_none());

    ring.mark_committed(9);
    assert_eq!(ring.last_committed_sequence(), Some(9));
    // Monotonic: older seq does not regress committed sequence.
    ring.mark_committed(7);
    assert_eq!(ring.last_committed_sequence(), Some(9));

    let mut scheduler = ScrollingCaptureCommitScheduler::new();
    let r1 = scheduler.schedule("scroll-1", Some(-40), 100);
    assert_eq!(scheduler.coalesced_count(), 0);
    assert_eq!(scheduler.begin_next(), Some(r1));
    assert!(scheduler.is_running());

    // While r1 is active, schedule r2, r3, r4 -> r2 and r3 are coalesced, r4 survives.
    let _r2 = scheduler.schedule("scroll-2", Some(-40), 110);
    let _r3 = scheduler.schedule("scroll-3", Some(-60), 120);
    let r4 = scheduler.schedule("scroll-4", Some(-80), 130);
    assert_eq!(scheduler.coalesced_count(), 2);
    assert_eq!(scheduler.active_request_count(), 2);
    assert_eq!(scheduler.pending_request(), Some(&r4));

    scheduler.finish_current();
    assert_eq!(scheduler.begin_next(), Some(r4));
    scheduler.finish_current();
    assert!(!scheduler.has_pending_work());
}

#[test]
fn auto_scroll_10_no_movement_finish_3_failure_stop_and_pointer_pause() {
    let rect = Rect::new(100.0, 100.0, 400.0, 600.0);

    // Pointer inside 16pt padding is accepted and clamped inside selected_rect.
    assert!(
        ScrollingCaptureAutoScrollPolicy::scroll_target_point(Point::new(85.0, 200.0), rect)
            .is_some()
    );
    let clamped =
        ScrollingCaptureAutoScrollPolicy::scroll_target_point(Point::new(85.0, 200.0), rect)
            .unwrap();
    assert_eq!(clamped.x, 101.0);
    // Pointer outside 16pt padding returns None (pauses auto scroll).
    assert!(
        ScrollingCaptureAutoScrollPolicy::scroll_target_point(Point::new(80.0, 200.0), rect)
            .is_none()
    );

    // Step plan: 12% of 600 = 72pt -> 9 ticks of -8px @ 16ms, 300ms settle (450ms retry).
    let plan = ScrollingCaptureAutoScrollPolicy::step_plan(600.0, false);
    assert_eq!(plan.tick_count, 9);
    assert_eq!(plan.posted_distance_points, 72.0);
    assert_eq!(plan.tick_interval_ms, 16);
    assert_eq!(plan.settle_ms, 300);

    let retry_plan = ScrollingCaptureAutoScrollPolicy::step_plan(600.0, true);
    assert_eq!(retry_plan.settle_ms, 450);
    assert!(retry_plan.posted_distance_points < plan.posted_distance_points);

    // 10 consecutive no-movement/boundary observations auto-finish; an append resets counter.
    let mut ctrl = ScrollingCaptureAutoScrollController::new();
    ctrl.start(1);
    assert_eq!(ctrl.phase(), AutoScrollPhase::Idle);

    let no_move_update = StitchUpdate {
        outcome: StitchOutcome::IgnoredNoMovement {
            likely_reached_boundary: true,
        },
        merged_image: None,
        accepted_frame_count: 2,
        output_height: 600,
        match_failure_count: 0,
        merge_direction: snapshotty_scroll::MergeDirection::AppendFromBottom,
        likely_reached_boundary: true,
        safety: StitchSafety::Confirmed,
        alignment_debug: None,
    };

    for i in 1..=9 {
        let step = ctrl.begin_step(1, 600.0, i > 1).unwrap();
        ctrl.note_synthetic_event(100, 1);
        assert!(ctrl.finish_emitting(1));
        assert!(ctrl.mark_ready_to_commit(1));
        assert!(ctrl.note_commit_requested(1, step.id));
        let action = ctrl
            .handle_commit_result(1, step.id, Some(&no_move_update))
            .unwrap();
        assert_eq!(action, AutoScrollStitchAction::RetryStep);
    }
    assert_eq!(ctrl.consecutive_no_movement_count(), 9);

    // An appended frame resets consecutive_no_movement_count back to 0.
    let appended_update = StitchUpdate {
        outcome: StitchOutcome::Appended(40),
        merged_image: None,
        accepted_frame_count: 3,
        output_height: 640,
        match_failure_count: 0,
        merge_direction: snapshotty_scroll::MergeDirection::AppendFromBottom,
        likely_reached_boundary: false,
        safety: StitchSafety::Confirmed,
        alignment_debug: None,
    };
    let step = ctrl.begin_step(1, 600.0, true).unwrap();
    ctrl.note_synthetic_event(200, 1);
    ctrl.finish_emitting(1);
    ctrl.mark_ready_to_commit(1);
    ctrl.note_commit_requested(1, step.id);
    assert_eq!(
        ctrl.handle_commit_result(1, step.id, Some(&appended_update)),
        Some(AutoScrollStitchAction::KeepScrolling)
    );
    assert_eq!(ctrl.consecutive_no_movement_count(), 0);

    // Now run 10 consecutive no-movement steps -> 10th returns FinishCapture.
    for i in 1..=10 {
        let s = ctrl.begin_step(1, 600.0, i > 1).unwrap();
        ctrl.note_synthetic_event(300 + i as u64, 1);
        ctrl.finish_emitting(1);
        ctrl.mark_ready_to_commit(1);
        ctrl.note_commit_requested(1, s.id);
        let action = ctrl
            .handle_commit_result(1, s.id, Some(&no_move_update))
            .unwrap();
        if i < 10 {
            assert_eq!(action, AutoScrollStitchAction::RetryStep);
        } else {
            assert_eq!(action, AutoScrollStitchAction::FinishCapture);
        }
    }

    // 3 consecutive alignment failures stop auto-scroll.
    let mut fail_ctrl = ScrollingCaptureAutoScrollController::new();
    fail_ctrl.start(2);
    let fail_step = fail_ctrl.begin_step(2, 600.0, false).unwrap();
    fail_ctrl.note_synthetic_event(10, 2);
    fail_ctrl.finish_emitting(2);
    fail_ctrl.mark_ready_to_commit(2);
    fail_ctrl.note_commit_requested(2, fail_step.id);

    for attempt in 1..=3u32 {
        let fail_update = StitchUpdate {
            outcome: StitchOutcome::IgnoredAlignmentFailed,
            merged_image: None,
            accepted_frame_count: 2,
            output_height: 600,
            match_failure_count: attempt,
            merge_direction: snapshotty_scroll::MergeDirection::AppendFromBottom,
            likely_reached_boundary: false,
            safety: StitchSafety::Unsafe("alignment-failed".into()),
            alignment_debug: None,
        };
        if attempt > 1 {
            assert!(fail_ctrl.mark_ready_to_commit(2));
            assert!(fail_ctrl.note_commit_requested(2, fail_step.id));
        }
        let action = fail_ctrl
            .handle_commit_result(2, fail_step.id, Some(&fail_update))
            .unwrap();
        if attempt < 3 {
            assert_eq!(action, AutoScrollStitchAction::RetryCommit);
        } else {
            assert_eq!(action, AutoScrollStitchAction::StopScrolling);
        }
    }
    fail_ctrl.request_stop(AutoScrollStopReason::UserToggle);
    assert_eq!(fail_ctrl.stop_reason(), AutoScrollStopReason::UserToggle);
}

#[test]
fn scroll_detection_accumulator_gears_and_direction_reversal() {
    let rect = Rect::new(0.0, 0.0, 500.0, 700.0);
    let mut acc = ScrollDetectionAccumulator::new();

    // Default gear before first accepted delta.
    let def = acc.thresholds(2.0);
    assert_eq!(def.gear, ScrollGear::Default);
    assert_eq!(def.min_pending_points, 10.0);
    assert_eq!(def.forced_refresh_points, 42.0);
    assert_eq!(def.settle_delay_ms, 50);
    assert_eq!(def.min_spacing_ms, 90);
    assert_eq!(def.idle_timeout_ms, 280);

    // Record scroll down (-12pt precise) -> settle 50ms -> RefreshLive.
    let out = acc.record_event(Point::new(100.0, 100.0), rect, 0.0, -12.0, true, 1000);
    assert_eq!(out, ScrollEventOutcome::Accepted);
    assert_eq!(
        acc.evaluate_refresh(1020, false, 1.0),
        ScrollFlushDecision::Wait
    );
    assert_eq!(
        acc.evaluate_refresh(1055, false, 1.0),
        ScrollFlushDecision::RefreshLive
    );

    let (expected, dir, mixed) = acc.take_commit_batch(1.0, 1055);
    assert_eq!(expected, Some(-16)); // clamped min 16px
    assert_eq!(dir, Some(-1));
    assert!(!mixed);

    // Lock direction and switch to Fast gear.
    acc.note_accepted_delta(80, dir);
    let fast = acc.thresholds(1.0);
    assert_eq!(fast.gear, ScrollGear::Fast);
    assert_eq!(fast.min_pending_points, 8.0);
    assert!((fast.forced_refresh_points - 33.6).abs() < 0.01);
    assert_eq!(fast.settle_delay_ms, 30);
    assert_eq!(fast.min_spacing_ms, 60);
    assert_eq!(fast.idle_timeout_ms, 280);

    // Direction reversal discards pending scroll and warns.
    acc.record_event(Point::new(100.0, 100.0), rect, 0.0, -9.0, true, 1200);
    let rev = acc.record_event(Point::new(100.0, 100.0), rect, 0.0, 5.0, true, 1210);
    assert_eq!(rev, ScrollEventOutcome::DirectionReversed);
    assert_eq!(acc.pending_distance_points(), 0.0);

    // Idle timeout flushes remaining motion >= 2pt after 280ms.
    acc.record_event(Point::new(100.0, 100.0), rect, 0.0, -4.0, true, 1300);
    assert_eq!(
        acc.evaluate_refresh(1590, false, 1.0),
        ScrollFlushDecision::RefreshIdleFlush
    );
}

#[test]
fn offset_verifier_160x64_plan_and_multi_run_disambiguation() {
    let width = 320;
    let height = 360;
    // Repeating periodic pattern with period 90px; each row within the 90px period
    // has a sharp per-row pattern so only exact offsets 45 and 135 (45 + 90) verify.
    let mut doc = RgbaImage::new(width, 900);
    for y in 0..900u32 {
        let p = y % 90;
        let row_bits = p.wrapping_mul(2654435761) ^ (p << 5);
        for x in 0..width {
            let cell = x / 7;
            let bit = (row_bits >> (cell % 24)) ^ cell;
            let v = if (bit & 1) == 0 { 20u8 } else { 235u8 };
            doc.put_pixel(x, y, Rgba([v, v, v, 255]));
        }
    }

    let f0 = render_viewport(&doc, height, 0, 0, 0, 0, 0);
    let f1 = render_viewport(&doc, height, 45, 0, 0, 0, 0);
    let p0 = LumaPlane::from_rgba_image(&f0).unwrap();
    let p1 = LumaPlane::from_rgba_image(&f1).unwrap();

    let plan = ScrollingCaptureOffsetVerifier::plan(&p0, &p1, 0, 0, 0, None).unwrap();
    assert_eq!(plan.verify(45), Verdict::Verified);
    assert_eq!(plan.verify(135), Verdict::Verified);
    assert_eq!(plan.verify(90), Verdict::Rejected);

    let runs = ScrollingCaptureOffsetVerifier::sweep_plan_runs(&plan, 18, 200);
    assert!(
        runs.len() >= 2,
        "periodic page should confirm multiple runs"
    );

    // Multi-run disambiguation picks nearest within 15% of expected_delta.
    let chosen_45 = ScrollingCaptureOffsetVerifier::choose_run_center(&runs, &[48], false);
    assert_eq!(chosen_45, Some(45));
    let chosen_135 = ScrollingCaptureOffsetVerifier::choose_run_center(&runs, &[130], false);
    assert_eq!(chosen_135, Some(135));
    // Far from all runs (> 15%) -> None.
    assert_eq!(
        ScrollingCaptureOffsetVerifier::choose_run_center(&runs, &[90], false),
        None
    );
}

#[test]
fn types_truth_badges_session_model_and_metrics() {
    assert_eq!(PreviewTruthState::Ready.badge(), "");
    assert_eq!(PreviewTruthState::CommittedOnly.badge(), "Captured");
    assert_eq!(PreviewTruthState::LiveSynced.badge(), "Live");
    assert_eq!(PreviewTruthState::LiveAhead.badge(), "Syncing");
    assert_eq!(PreviewTruthState::PausedRecovery.badge(), "Paused");
    assert_eq!(PreviewTruthState::Finalizing.badge(), "Finishing");
    assert_eq!(PreviewTruthState::Saving.badge(), "Saving");

    let mut model = ScrollingCaptureSessionModel::new(Rect::new(10.0, 20.0, 400.0, 600.0));
    assert!(model.can_start_capture());
    assert!(!model.can_toggle_auto_scroll());
    assert_eq!(model.selection_summary(), "400 x 600");

    model.phase = ScrollingCapturePhase::Capturing;
    model.runtime_state = ScrollingRuntimeState::Previewing;
    model.is_using_live_preview = true;
    model.accepted_frame_count = 1;
    assert!(model.can_toggle_auto_scroll());

    model.refresh_preview_truth(Some(1080), Some(1000));
    assert_eq!(model.preview_truth_state, PreviewTruthState::LiveSynced);
    model.refresh_preview_truth(Some(1150), Some(1000));
    assert_eq!(model.preview_truth_state, PreviewTruthState::LiveAhead);
    assert_eq!(model.preview_commit_lag_ms, 150);

    let mut metrics = ScrollingCaptureSessionMetrics::new(1000);
    metrics.record_commit_coalesced();
    metrics.record_commit_frame_selected(CommitFrameSource::Stream, Some(12), false);
    metrics.record_refresh_success(
        "auto-scroll",
        5,
        12,
        2,
        19,
        StitchOutcome::Appended(72),
        None,
        &StitchSafety::Confirmed,
    );
    let summary = metrics.summary_context("saved", 3500);
    assert_eq!(
        summary.get("commitCoalesced").map(String::as_str),
        Some("1")
    );
    assert_eq!(summary.get("appended").map(String::as_str), Some("1"));
    assert_eq!(
        summary.get("durationSeconds").map(String::as_str),
        Some("2.50")
    );

    // Sanity check sticky edges helper directly.
    let mut sticky = ScrollingCaptureStickyEdges::new();
    assert_eq!(sticky.sides(), StaticSides::NONE);
    sticky.reset();
    assert_eq!(sticky.top(), 0);
}
