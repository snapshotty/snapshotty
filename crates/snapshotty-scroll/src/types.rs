use std::collections::BTreeMap;

use image::RgbaImage;
use serde::{Deserialize, Serialize};
use snapshotty_core::Rect;

/// High-level lifecycle phase of a scrolling capture session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ScrollingCapturePhase {
    #[default]
    Ready,
    Capturing,
    Finalizing,
    Saving,
}

/// Fine-grained runtime state of the scrolling capture pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ScrollingRuntimeState {
    #[default]
    Ready,
    Streaming,
    Previewing,
    Committing,
    Paused,
    Finalizing,
    Saving,
}

impl ScrollingRuntimeState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Streaming => "Capturing",
            Self::Previewing => "Live",
            Self::Committing => "Processing",
            Self::Paused => "Paused",
            Self::Finalizing => "Finishing",
            Self::Saving => "Saving",
        }
    }
}

/// Indicates whether the preview rail currently reflects committed stitch truth
/// or a live viewport that is synced with or ahead of the stitcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PreviewTruthState {
    #[default]
    Ready,
    CommittedOnly,
    LiveSynced,
    LiveAhead,
    PausedRecovery,
    Finalizing,
    Saving,
}

impl PreviewTruthState {
    /// Lag tolerance (in milliseconds) before a live viewport is considered ahead
    /// of the committed stitch output.
    pub const LAG_TOLERANCE_MS: u64 = 90;

    /// Returns the short badge text shown on the live preview rail.
    pub fn badge(self) -> &'static str {
        match self {
            Self::Ready => "",
            Self::CommittedOnly => "Captured",
            Self::LiveSynced => "Live",
            Self::LiveAhead => "Syncing",
            Self::PausedRecovery => "Paused",
            Self::Finalizing => "Finishing",
            Self::Saving => "Saving",
        }
    }

    pub fn prefers_live_viewport(self) -> bool {
        matches!(self, Self::LiveSynced | Self::LiveAhead)
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Ready => "Press Start Capture to begin",
            Self::CommittedOnly => "Showing latest stitched capture",
            Self::LiveSynced => "Live preview matches stitched capture",
            Self::LiveAhead => "Showing live viewport while locking newer content",
            Self::PausedRecovery => "Capture paused — scroll slowly in one direction",
            Self::Finalizing => "Finishing and sealing stitched capture",
            Self::Saving => "Saving long screenshot",
        }
    }

    /// Computes the preview truth state and commit lag in milliseconds.
    pub fn compute(
        phase: ScrollingCapturePhase,
        runtime_state: ScrollingRuntimeState,
        accepted_frame_count: u32,
        is_using_live_preview: bool,
        last_live_publish_ms: Option<u64>,
        last_commit_ms: Option<u64>,
    ) -> (Self, u64) {
        match phase {
            ScrollingCapturePhase::Ready => (Self::Ready, 0),
            ScrollingCapturePhase::Finalizing => (Self::Finalizing, 0),
            ScrollingCapturePhase::Saving => (Self::Saving, 0),
            ScrollingCapturePhase::Capturing => {
                if runtime_state == ScrollingRuntimeState::Paused {
                    return (Self::PausedRecovery, 0);
                }
                if !is_using_live_preview {
                    return if accepted_frame_count > 0 {
                        (Self::CommittedOnly, 0)
                    } else {
                        (Self::Ready, 0)
                    };
                }
                match (last_live_publish_ms, last_commit_ms) {
                    (Some(live_ms), Some(commit_ms)) => {
                        let lag_ms = live_ms.saturating_sub(commit_ms);
                        if lag_ms > Self::LAG_TOLERANCE_MS {
                            (Self::LiveAhead, lag_ms)
                        } else {
                            (Self::LiveSynced, lag_ms)
                        }
                    }
                    (Some(_), None) => (Self::LiveAhead, Self::LAG_TOLERANCE_MS + 1),
                    _ => {
                        if accepted_frame_count > 0 {
                            (Self::CommittedOnly, 0)
                        } else {
                            (Self::Ready, 0)
                        }
                    }
                }
            }
        }
    }
}

/// Visual tone for region-overlay guidance messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SelectionGuidanceTone {
    #[default]
    Neutral,
    Active,
    Warning,
    Progress,
}

/// Guidance banner displayed inside or alongside the capture region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionGuidance {
    pub title: &'static str,
    pub detail: Option<&'static str>,
    pub tone: SelectionGuidanceTone,
}

/// Semantic guidance keys mapped to user-facing copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum SelectionGuidanceKind {
    #[default]
    FrameOnlyScrollingContent,
    ReleaseToLockArea,
    AreaUpdated,
    KeepOneDirection,
    KeepCapturing,
    TryDoneAgain,
    PlaceMouseInsideSelection,
    HeightLimitReached,
    PressDoneNoNewContent,
    PressDoneCurrentResultReady,
    ContinueManually,
    HoldSteady,
    SlowDown,
    KeepSteadierPace,
    PreviewNeedsRecovery,
    KeepScrollingDown,
    ScrollDownSteadily,
    SavingCurrentResult,
    LockingCurrentCapture,
    SavingLongScreenshot,
}

impl SelectionGuidanceKind {
    pub fn guidance(self) -> SelectionGuidance {
        match self {
            Self::FrameOnlyScrollingContent => SelectionGuidance {
                title: "Frame only scrolling content",
                detail: Some("Then press Start Capture"),
                tone: SelectionGuidanceTone::Neutral,
            },
            Self::ReleaseToLockArea => SelectionGuidance {
                title: "Release to lock area",
                detail: Some("Keep only scrolling content inside selection"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::AreaUpdated => SelectionGuidance {
                title: "Area updated",
                detail: Some("Keep only scrolling content inside selection"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::KeepOneDirection => SelectionGuidance {
                title: "Keep one direction",
                detail: Some("Reverse scrolling can break stitch alignment"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::KeepCapturing => SelectionGuidance {
                title: "Keep capturing",
                detail: Some("Then try Done again"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::TryDoneAgain => SelectionGuidance {
                title: "Try Done again",
                detail: Some("Current stitched result is still ready"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::PlaceMouseInsideSelection => SelectionGuidance {
                title: "Place mouse inside selection",
                detail: Some("Return pointer inside selection to resume auto scroll"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::HeightLimitReached => SelectionGuidance {
                title: "Maximum height limit reached",
                detail: Some("Press Done to save"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::PressDoneNoNewContent => SelectionGuidance {
                title: "Press Done to save",
                detail: Some("No new content detected"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::PressDoneCurrentResultReady => SelectionGuidance {
                title: "Press Done to save",
                detail: Some("Current stitched result is ready"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::ContinueManually => SelectionGuidance {
                title: "Continue scrolling manually",
                detail: Some("Press Done when ready"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::HoldSteady => SelectionGuidance {
                title: "Hold steady",
                detail: Some("Locking first frame"),
                tone: SelectionGuidanceTone::Progress,
            },
            Self::SlowDown => SelectionGuidance {
                title: "Slow down",
                detail: Some("Keep one direction so alignment can recover"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::KeepSteadierPace => SelectionGuidance {
                title: "Keep a steadier pace",
                detail: Some("Stay in one scroll direction"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::PreviewNeedsRecovery => SelectionGuidance {
                title: "Preview needs recovery",
                detail: Some("Keep one direction or restart capture"),
                tone: SelectionGuidanceTone::Warning,
            },
            Self::KeepScrollingDown => SelectionGuidance {
                title: "Keep scrolling down",
                detail: Some("Use one direction at a steady pace"),
                tone: SelectionGuidanceTone::Progress,
            },
            Self::ScrollDownSteadily => SelectionGuidance {
                title: "Scroll down steadily",
                detail: Some("Keep one direction for a clean stitch"),
                tone: SelectionGuidanceTone::Progress,
            },
            Self::SavingCurrentResult => SelectionGuidance {
                title: "Saving current result",
                detail: Some("Maximum height limit reached"),
                tone: SelectionGuidanceTone::Active,
            },
            Self::LockingCurrentCapture => SelectionGuidance {
                title: "Locking current capture",
                detail: Some("Sealing stitched result"),
                tone: SelectionGuidanceTone::Progress,
            },
            Self::SavingLongScreenshot => SelectionGuidance {
                title: "Saving long screenshot",
                detail: Some("Please wait"),
                tone: SelectionGuidanceTone::Progress,
            },
        }
    }
}

/// Direction in which new content slices are merged onto the stitched output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MergeDirection {
    #[default]
    Unresolved,
    AppendFromBottom,
    AppendFromTop,
}

/// Alignment strategy used by the stitcher for a commit attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StitchAlignmentPath {
    InitialFrame,
    FastGuided,
    GuidedVision,
    RecoveryVision,
    NoMovement,
    DuplicateBoundary,
    AlignmentFailed,
    HeightLimit,
}

impl StitchAlignmentPath {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InitialFrame => "initial-frame",
            Self::FastGuided => "fast-guided",
            Self::GuidedVision => "guided-vision",
            Self::RecoveryVision => "recovery-vision",
            Self::NoMovement => "no-movement",
            Self::DuplicateBoundary => "duplicate-boundary",
            Self::AlignmentFailed => "alignment-failed",
            Self::HeightLimit => "height-limit",
        }
    }
}

/// Safety classification of a stitch update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StitchSafety {
    Confirmed,
    Tentative(String),
    Unsafe(String),
}

impl StitchSafety {
    pub fn is_unsafe(&self) -> bool {
        matches!(self, Self::Unsafe(_))
    }
}

/// Outcome of submitting a frame to [`crate::ScrollingCaptureStitcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StitchOutcome {
    Initialized,
    Appended(u32),
    IgnoredNoMovement { likely_reached_boundary: bool },
    IgnoredAlignmentFailed,
    ReachedHeightLimit,
}

/// Diagnostic alignment details for a stitch commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StitchAlignmentDebugInfo {
    pub path: StitchAlignmentPath,
    pub used_vision_estimate: bool,
    pub confidence: f64,
    pub pixel_score: Option<f64>,
    pub total_score: Option<f64>,
    pub append_delta_y: Option<u32>,
    pub vision_agreement_count: usize,
}

/// Full result returned by `ScrollingCaptureStitcher::start` or `append`.
#[derive(Debug, Clone)]
pub struct StitchUpdate {
    pub outcome: StitchOutcome,
    pub merged_image: Option<RgbaImage>,
    pub accepted_frame_count: u32,
    pub output_height: u32,
    pub match_failure_count: u32,
    pub merge_direction: MergeDirection,
    pub likely_reached_boundary: bool,
    pub safety: StitchSafety,
    pub alignment_debug: Option<StitchAlignmentDebugInfo>,
}

/// Origin of the frame selected for a commit operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CommitFrameSource {
    Stream,
    StillFallback,
}

/// Global configuration constants for scrolling capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollingCaptureConfiguration;

impl ScrollingCaptureConfiguration {
    /// Hard output height cap in pixels (`32768`).
    pub const MAX_OUTPUT_HEIGHT: u32 = 32_768;
}

/// Per-session diagnostics and performance counters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollingCaptureSessionMetrics {
    pub session_started_at_ms: u64,
    pub scroll_event_count: u64,
    pub total_scroll_distance_points: f64,

    pub live_preview_start_attempts: u64,
    pub live_preview_start_failures: u64,
    pub live_preview_fallback_activations: u64,
    pub live_preview_failure_count: u64,
    pub live_preview_frame_count: u64,
    pub live_preview_publish_duration_total_ms: u64,
    pub live_preview_gap_total_ms: u64,
    pub live_preview_gap_max_ms: u64,
    pub preview_truth_live_ahead_count: u64,
    pub preview_truth_live_ahead_max_lag_ms: u64,

    pub commit_schedule_count: u64,
    pub commit_coalesced_count: u64,
    pub stream_commit_frame_count: u64,
    pub still_fallback_commit_frame_count: u64,
    pub duplicate_commit_frame_count: u64,
    pub commit_frame_age_total_ms: u64,
    pub commit_frame_age_max_ms: u64,

    pub refresh_attempt_count: u64,
    pub refresh_success_count: u64,
    pub refresh_failure_count: u64,
    pub refresh_capture_duration_total_ms: u64,
    pub refresh_stitch_duration_total_ms: u64,
    pub refresh_preview_publish_duration_total_ms: u64,
    pub refresh_duration_total_ms: u64,
    pub refresh_reason_counts: BTreeMap<String, u64>,

    pub initialized_count: u64,
    pub appended_count: u64,
    pub ignored_no_movement_count: u64,
    pub likely_boundary_no_movement_count: u64,
    pub ignored_alignment_failed_count: u64,
    pub reached_height_limit_count: u64,
    pub alignment_failure_streak_max: u64,
    pub fast_guided_match_count: u64,
    pub guided_vision_match_count: u64,
    pub recovery_vision_match_count: u64,
    pub vision_estimate_count: u64,
    pub unsafe_stitch_count: u64,
    pub tentative_stitch_count: u64,
    pub matcher_confidence_total: f64,
    pub matcher_confidence_count: u64,
    pub appended_delta_total_pixels: u64,
    pub appended_delta_max_pixels: u32,

    pub finalizing_start_count: u64,
    pub finalizing_duration_total_ms: u64,
    pub finalizing_blocked_input_count: u64,
    pub pre_start_escape_cancel_count: u64,
    pub auto_scroll_tick_count: u64,
    pub auto_scroll_settled_commit_count: u64,
    pub auto_scroll_rejected_stale_frame_count: u64,

    last_live_preview_frame_ms: Option<u64>,
    current_alignment_failure_streak: u64,
    finalizing_started_at_ms: Option<u64>,
}

impl Default for ScrollingCaptureSessionMetrics {
    fn default() -> Self {
        Self::new(0)
    }
}

impl ScrollingCaptureSessionMetrics {
    pub fn new(session_started_at_ms: u64) -> Self {
        Self {
            session_started_at_ms,
            scroll_event_count: 0,
            total_scroll_distance_points: 0.0,
            live_preview_start_attempts: 0,
            live_preview_start_failures: 0,
            live_preview_fallback_activations: 0,
            live_preview_failure_count: 0,
            live_preview_frame_count: 0,
            live_preview_publish_duration_total_ms: 0,
            live_preview_gap_total_ms: 0,
            live_preview_gap_max_ms: 0,
            preview_truth_live_ahead_count: 0,
            preview_truth_live_ahead_max_lag_ms: 0,
            commit_schedule_count: 0,
            commit_coalesced_count: 0,
            stream_commit_frame_count: 0,
            still_fallback_commit_frame_count: 0,
            duplicate_commit_frame_count: 0,
            commit_frame_age_total_ms: 0,
            commit_frame_age_max_ms: 0,
            refresh_attempt_count: 0,
            refresh_success_count: 0,
            refresh_failure_count: 0,
            refresh_capture_duration_total_ms: 0,
            refresh_stitch_duration_total_ms: 0,
            refresh_preview_publish_duration_total_ms: 0,
            refresh_duration_total_ms: 0,
            refresh_reason_counts: BTreeMap::new(),
            initialized_count: 0,
            appended_count: 0,
            ignored_no_movement_count: 0,
            likely_boundary_no_movement_count: 0,
            ignored_alignment_failed_count: 0,
            reached_height_limit_count: 0,
            alignment_failure_streak_max: 0,
            fast_guided_match_count: 0,
            guided_vision_match_count: 0,
            recovery_vision_match_count: 0,
            vision_estimate_count: 0,
            unsafe_stitch_count: 0,
            tentative_stitch_count: 0,
            matcher_confidence_total: 0.0,
            matcher_confidence_count: 0,
            appended_delta_total_pixels: 0,
            appended_delta_max_pixels: 0,
            finalizing_start_count: 0,
            finalizing_duration_total_ms: 0,
            finalizing_blocked_input_count: 0,
            pre_start_escape_cancel_count: 0,
            auto_scroll_tick_count: 0,
            auto_scroll_settled_commit_count: 0,
            auto_scroll_rejected_stale_frame_count: 0,
            last_live_preview_frame_ms: None,
            current_alignment_failure_streak: 0,
            finalizing_started_at_ms: None,
        }
    }

    pub fn had_activity(&self) -> bool {
        self.scroll_event_count > 0
            || self.live_preview_start_attempts > 0
            || self.live_preview_frame_count > 0
            || self.preview_truth_live_ahead_count > 0
            || self.refresh_attempt_count > 0
            || self.finalizing_start_count > 0
            || self.pre_start_escape_cancel_count > 0
    }

    pub fn record_scroll_event(&mut self, delta_y: f64) {
        self.scroll_event_count += 1;
        self.total_scroll_distance_points += delta_y;
    }

    pub fn record_live_preview_start(&mut self, success: bool) {
        self.live_preview_start_attempts += 1;
        if !success {
            self.live_preview_start_failures += 1;
        }
    }

    pub fn record_live_preview_fallback_activation(&mut self) {
        self.live_preview_fallback_activations += 1;
    }

    pub fn record_live_preview_failure(&mut self) {
        self.live_preview_failure_count += 1;
        self.live_preview_fallback_activations += 1;
    }

    pub fn record_live_preview_frame_published(
        &mut self,
        timestamp_ms: u64,
        publish_duration_ms: u64,
    ) {
        self.live_preview_frame_count += 1;
        self.live_preview_publish_duration_total_ms += publish_duration_ms;
        if let Some(prev_ms) = self.last_live_preview_frame_ms {
            let gap_ms = timestamp_ms.saturating_sub(prev_ms);
            self.live_preview_gap_total_ms += gap_ms;
            self.live_preview_gap_max_ms = self.live_preview_gap_max_ms.max(gap_ms);
        }
        self.last_live_preview_frame_ms = Some(timestamp_ms);
    }

    pub fn record_preview_truth_live_ahead(&mut self, lag_ms: u64) {
        self.preview_truth_live_ahead_count += 1;
        self.preview_truth_live_ahead_max_lag_ms =
            self.preview_truth_live_ahead_max_lag_ms.max(lag_ms);
    }

    pub fn record_commit_scheduled(&mut self) {
        self.commit_schedule_count += 1;
    }

    pub fn record_commit_coalesced(&mut self) {
        self.commit_coalesced_count += 1;
    }

    pub fn record_commit_frame_selected(
        &mut self,
        source: CommitFrameSource,
        frame_age_ms: Option<u64>,
        is_duplicate_frame: bool,
    ) {
        match source {
            CommitFrameSource::Stream => self.stream_commit_frame_count += 1,
            CommitFrameSource::StillFallback => self.still_fallback_commit_frame_count += 1,
        }
        if is_duplicate_frame {
            self.duplicate_commit_frame_count += 1;
        }
        if let Some(age_ms) = frame_age_ms {
            self.commit_frame_age_total_ms += age_ms;
            self.commit_frame_age_max_ms = self.commit_frame_age_max_ms.max(age_ms);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_refresh_success(
        &mut self,
        reason: &str,
        capture_duration_ms: u64,
        stitch_duration_ms: u64,
        preview_publish_duration_ms: u64,
        total_duration_ms: u64,
        outcome: StitchOutcome,
        alignment_debug: Option<&StitchAlignmentDebugInfo>,
        safety: &StitchSafety,
    ) {
        self.refresh_attempt_count += 1;
        self.refresh_success_count += 1;
        *self
            .refresh_reason_counts
            .entry(reason.to_string())
            .or_insert(0) += 1;
        self.refresh_capture_duration_total_ms += capture_duration_ms;
        self.refresh_stitch_duration_total_ms += stitch_duration_ms;
        self.refresh_preview_publish_duration_total_ms += preview_publish_duration_ms;
        self.refresh_duration_total_ms += total_duration_ms;

        match outcome {
            StitchOutcome::Initialized => {
                self.initialized_count += 1;
                self.current_alignment_failure_streak = 0;
            }
            StitchOutcome::Appended(delta_y) => {
                self.appended_count += 1;
                self.current_alignment_failure_streak = 0;
                let append_delta = alignment_debug
                    .and_then(|d| d.append_delta_y)
                    .unwrap_or(delta_y);
                self.appended_delta_total_pixels += u64::from(append_delta);
                self.appended_delta_max_pixels = self.appended_delta_max_pixels.max(append_delta);
            }
            StitchOutcome::IgnoredNoMovement {
                likely_reached_boundary,
            } => {
                self.ignored_no_movement_count += 1;
                if likely_reached_boundary {
                    self.likely_boundary_no_movement_count += 1;
                }
            }
            StitchOutcome::IgnoredAlignmentFailed => {
                self.ignored_alignment_failed_count += 1;
                self.current_alignment_failure_streak += 1;
                self.alignment_failure_streak_max = self
                    .alignment_failure_streak_max
                    .max(self.current_alignment_failure_streak);
            }
            StitchOutcome::ReachedHeightLimit => {
                self.reached_height_limit_count += 1;
                self.current_alignment_failure_streak = 0;
            }
        }

        match safety {
            StitchSafety::Confirmed => {}
            StitchSafety::Tentative(_) => self.tentative_stitch_count += 1,
            StitchSafety::Unsafe(_) => self.unsafe_stitch_count += 1,
        }

        if let Some(debug) = alignment_debug {
            if debug.path == StitchAlignmentPath::DuplicateBoundary
                && !matches!(
                    outcome,
                    StitchOutcome::IgnoredNoMovement {
                        likely_reached_boundary: true
                    }
                )
            {
                self.likely_boundary_no_movement_count += 1;
            }
            if debug.used_vision_estimate {
                self.vision_estimate_count += 1;
            }
            match debug.path {
                StitchAlignmentPath::FastGuided => self.fast_guided_match_count += 1,
                StitchAlignmentPath::GuidedVision => self.guided_vision_match_count += 1,
                StitchAlignmentPath::RecoveryVision => self.recovery_vision_match_count += 1,
                _ => {}
            }
            self.matcher_confidence_total += debug.confidence;
            self.matcher_confidence_count += 1;
        }
    }

    pub fn record_refresh_failure(
        &mut self,
        reason: &str,
        capture_duration_ms: u64,
        stitch_duration_ms: u64,
        total_duration_ms: u64,
    ) {
        self.refresh_attempt_count += 1;
        self.refresh_failure_count += 1;
        *self
            .refresh_reason_counts
            .entry(reason.to_string())
            .or_insert(0) += 1;
        self.refresh_capture_duration_total_ms += capture_duration_ms;
        self.refresh_stitch_duration_total_ms += stitch_duration_ms;
        self.refresh_duration_total_ms += total_duration_ms;
    }

    pub fn record_finalizing_started(&mut self, timestamp_ms: u64) {
        self.finalizing_start_count += 1;
        self.finalizing_started_at_ms = Some(timestamp_ms);
    }

    pub fn record_finalizing_completed(&mut self, timestamp_ms: u64) {
        if let Some(started_ms) = self.finalizing_started_at_ms.take() {
            self.finalizing_duration_total_ms += timestamp_ms.saturating_sub(started_ms);
        }
    }

    pub fn record_finalizing_blocked_input(&mut self) {
        self.finalizing_blocked_input_count += 1;
    }

    pub fn record_pre_start_escape_cancel(&mut self) {
        self.pre_start_escape_cancel_count += 1;
    }

    pub fn record_auto_scroll_tick(&mut self) {
        self.auto_scroll_tick_count += 1;
    }

    pub fn record_auto_scroll_settled_commit(&mut self) {
        self.auto_scroll_settled_commit_count += 1;
    }

    pub fn record_auto_scroll_rejected_stale_frame(&mut self) {
        self.auto_scroll_rejected_stale_frame_count += 1;
    }

    /// Formats a structured summary map suitable for diagnostic logging.
    pub fn summary_context(&self, reason: &str, now_ms: u64) -> BTreeMap<String, String> {
        let duration_secs = now_ms.saturating_sub(self.session_started_at_ms) as f64 / 1000.0;
        let live_preview_gap_count = self.live_preview_frame_count.saturating_sub(1);
        let reasons_desc = if self.refresh_reason_counts.is_empty() {
            "none".to_string()
        } else {
            self.refresh_reason_counts
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",")
        };

        let mut map = BTreeMap::new();
        map.insert("reason".into(), reason.to_string());
        map.insert("durationSeconds".into(), format!("{duration_secs:.2}"));
        map.insert("scrollEvents".into(), self.scroll_event_count.to_string());
        map.insert(
            "scrollDistancePoints".into(),
            format!("{:.1}", self.total_scroll_distance_points),
        );
        map.insert(
            "refreshAttempts".into(),
            self.refresh_attempt_count.to_string(),
        );
        map.insert(
            "refreshSuccesses".into(),
            self.refresh_success_count.to_string(),
        );
        map.insert(
            "refreshFailures".into(),
            self.refresh_failure_count.to_string(),
        );
        map.insert(
            "refreshAvgMs".into(),
            avg_u64(self.refresh_duration_total_ms, self.refresh_attempt_count),
        );
        map.insert(
            "captureAvgMs".into(),
            avg_u64(
                self.refresh_capture_duration_total_ms,
                self.refresh_attempt_count,
            ),
        );
        map.insert(
            "stitchAvgMs".into(),
            avg_u64(
                self.refresh_stitch_duration_total_ms,
                self.refresh_attempt_count,
            ),
        );
        map.insert(
            "previewPublishAvgMs".into(),
            avg_u64(
                self.refresh_preview_publish_duration_total_ms,
                self.refresh_success_count,
            ),
        );
        map.insert("refreshReasons".into(), reasons_desc);
        map.insert("initialized".into(), self.initialized_count.to_string());
        map.insert("appended".into(), self.appended_count.to_string());
        map.insert(
            "ignoredNoMovement".into(),
            self.ignored_no_movement_count.to_string(),
        );
        map.insert(
            "likelyBoundaryNoMovement".into(),
            self.likely_boundary_no_movement_count.to_string(),
        );
        map.insert(
            "ignoredAlignmentFailed".into(),
            self.ignored_alignment_failed_count.to_string(),
        );
        map.insert(
            "alignmentFailureStreakMax".into(),
            self.alignment_failure_streak_max.to_string(),
        );
        map.insert(
            "heightLimitHits".into(),
            self.reached_height_limit_count.to_string(),
        );
        map.insert(
            "fastGuidedMatches".into(),
            self.fast_guided_match_count.to_string(),
        );
        map.insert(
            "guidedVisionMatches".into(),
            self.guided_vision_match_count.to_string(),
        );
        map.insert(
            "recoveryVisionMatches".into(),
            self.recovery_vision_match_count.to_string(),
        );
        map.insert(
            "visionEstimates".into(),
            self.vision_estimate_count.to_string(),
        );
        map.insert(
            "matcherConfidenceAvg".into(),
            avg_f64(self.matcher_confidence_total, self.matcher_confidence_count),
        );
        map.insert(
            "appendDeltaAvgPx".into(),
            avg_u64(self.appended_delta_total_pixels, self.appended_count),
        );
        map.insert(
            "appendDeltaMaxPx".into(),
            self.appended_delta_max_pixels.to_string(),
        );
        map.insert(
            "livePreviewStarts".into(),
            self.live_preview_start_attempts.to_string(),
        );
        map.insert(
            "livePreviewStartFailures".into(),
            self.live_preview_start_failures.to_string(),
        );
        map.insert(
            "livePreviewFallbacks".into(),
            self.live_preview_fallback_activations.to_string(),
        );
        map.insert(
            "livePreviewFailures".into(),
            self.live_preview_failure_count.to_string(),
        );
        map.insert(
            "livePreviewFrames".into(),
            self.live_preview_frame_count.to_string(),
        );
        map.insert(
            "commitSchedules".into(),
            self.commit_schedule_count.to_string(),
        );
        map.insert(
            "commitCoalesced".into(),
            self.commit_coalesced_count.to_string(),
        );
        map.insert(
            "streamCommitFrames".into(),
            self.stream_commit_frame_count.to_string(),
        );
        map.insert(
            "stillFallbackCommitFrames".into(),
            self.still_fallback_commit_frame_count.to_string(),
        );
        map.insert(
            "duplicateCommitFrames".into(),
            self.duplicate_commit_frame_count.to_string(),
        );
        map.insert(
            "commitFrameAgeAvgMs".into(),
            avg_u64(
                self.commit_frame_age_total_ms,
                self.stream_commit_frame_count,
            ),
        );
        map.insert(
            "commitFrameAgeMaxMs".into(),
            self.commit_frame_age_max_ms.to_string(),
        );
        map.insert(
            "livePreviewPublishAvgMs".into(),
            avg_u64(
                self.live_preview_publish_duration_total_ms,
                self.live_preview_frame_count,
            ),
        );
        map.insert(
            "livePreviewGapAvgMs".into(),
            avg_u64(self.live_preview_gap_total_ms, live_preview_gap_count),
        );
        map.insert(
            "livePreviewGapMaxMs".into(),
            self.live_preview_gap_max_ms.to_string(),
        );
        map.insert(
            "previewTruthLiveAhead".into(),
            self.preview_truth_live_ahead_count.to_string(),
        );
        map.insert(
            "previewTruthLiveAheadMaxLagMs".into(),
            self.preview_truth_live_ahead_max_lag_ms.to_string(),
        );
        map.insert(
            "tentativeStitches".into(),
            self.tentative_stitch_count.to_string(),
        );
        map.insert(
            "unsafeStitches".into(),
            self.unsafe_stitch_count.to_string(),
        );
        map.insert(
            "finalizingStarts".into(),
            self.finalizing_start_count.to_string(),
        );
        map.insert(
            "finalizingAvgMs".into(),
            avg_u64(
                self.finalizing_duration_total_ms,
                self.finalizing_start_count,
            ),
        );
        map.insert(
            "finalizingBlockedInput".into(),
            self.finalizing_blocked_input_count.to_string(),
        );
        map.insert(
            "preStartEscapeCancels".into(),
            self.pre_start_escape_cancel_count.to_string(),
        );
        map.insert(
            "autoScrollTicks".into(),
            self.auto_scroll_tick_count.to_string(),
        );
        map.insert(
            "autoScrollSettledCommits".into(),
            self.auto_scroll_settled_commit_count.to_string(),
        );
        map.insert(
            "autoScrollRejectedStaleFrames".into(),
            self.auto_scroll_rejected_stale_frame_count.to_string(),
        );
        map
    }
}

fn avg_u64(total: u64, count: u64) -> String {
    if count == 0 {
        "0".to_string()
    } else {
        ((total as f64 / count as f64).round() as u64).to_string()
    }
}

fn avg_f64(total: f64, count: u64) -> String {
    if count == 0 {
        "0.00".to_string()
    } else {
        format!("{:.2}", total / count as f64)
    }
}

/// Observable state model for a single scrolling capture session.
#[derive(Debug, Clone)]
pub struct ScrollingCaptureSessionModel {
    pub selected_rect: Rect,
    pub phase: ScrollingCapturePhase,
    pub runtime_state: ScrollingRuntimeState,
    pub status_text: String,
    pub guidance_kind: SelectionGuidanceKind,
    pub preview_caption: String,
    pub preview_image: Option<RgbaImage>,
    pub live_preview_image: Option<RgbaImage>,
    pub is_using_live_preview: bool,
    pub preview_truth_state: PreviewTruthState,
    pub preview_commit_lag_ms: u64,
    pub pending_commit_count: u32,
    pub accepted_frame_count: u32,
    pub stitched_pixel_height: u32,
    pub is_auto_scrolling: bool,
    pub is_auto_scroll_stopping: bool,
}

impl ScrollingCaptureSessionModel {
    pub fn new(selected_rect: Rect) -> Self {
        Self {
            selected_rect,
            phase: ScrollingCapturePhase::Ready,
            runtime_state: ScrollingRuntimeState::Ready,
            status_text: "Adjust selection region".to_string(),
            guidance_kind: SelectionGuidanceKind::FrameOnlyScrollingContent,
            preview_caption: "Press Start Capture to lock first frame".to_string(),
            preview_image: None,
            live_preview_image: None,
            is_using_live_preview: false,
            preview_truth_state: PreviewTruthState::Ready,
            preview_commit_lag_ms: 0,
            pending_commit_count: 0,
            accepted_frame_count: 0,
            stitched_pixel_height: 0,
            is_auto_scrolling: false,
            is_auto_scroll_stopping: false,
        }
    }

    pub fn set_status(&mut self, text: impl Into<String>, guidance: SelectionGuidanceKind) {
        self.status_text = text.into();
        self.guidance_kind = guidance;
    }

    pub fn selection_summary(&self) -> String {
        format!(
            "{} x {}",
            self.selected_rect.width as i64, self.selected_rect.height as i64
        )
    }

    pub fn is_interaction_locked(&self) -> bool {
        matches!(
            self.phase,
            ScrollingCapturePhase::Finalizing | ScrollingCapturePhase::Saving
        )
    }

    pub fn can_start_capture(&self) -> bool {
        self.phase == ScrollingCapturePhase::Ready && !self.is_interaction_locked()
    }

    pub fn can_cancel_session(&self) -> bool {
        !self.is_interaction_locked()
    }

    pub fn can_finish_capture(&self) -> bool {
        self.phase == ScrollingCapturePhase::Capturing && !self.is_interaction_locked()
    }

    pub fn can_toggle_auto_scroll(&self) -> bool {
        !self.is_auto_scroll_stopping
            && crate::auto_scroll::ScrollingCaptureAutoScrollPolicy::can_toggle(
                self.phase,
                self.accepted_frame_count,
                self.is_auto_scrolling,
            )
    }

    pub fn is_showing_live_viewport(&self) -> bool {
        self.phase == ScrollingCapturePhase::Capturing
            && self.preview_image.is_none()
            && self.preview_truth_state.prefers_live_viewport()
            && self.live_preview_image.is_some()
    }

    pub fn active_preview_image(&self) -> Option<&RgbaImage> {
        self.preview_image
            .as_ref()
            .or(self.live_preview_image.as_ref())
    }

    pub fn preview_truth_description(&self) -> &'static str {
        self.preview_truth_state.description()
    }

    pub fn selection_guidance(&self) -> SelectionGuidance {
        self.guidance_kind.guidance()
    }

    /// Recomputes `preview_truth_state` and `preview_commit_lag_ms` from timestamps.
    pub fn refresh_preview_truth(
        &mut self,
        last_live_publish_ms: Option<u64>,
        last_commit_ms: Option<u64>,
    ) {
        let (state, lag_ms) = PreviewTruthState::compute(
            self.phase,
            self.runtime_state,
            self.accepted_frame_count,
            self.is_using_live_preview,
            last_live_publish_ms,
            last_commit_ms,
        );
        self.preview_truth_state = state;
        self.preview_commit_lag_ms = lag_ms;
    }
}
