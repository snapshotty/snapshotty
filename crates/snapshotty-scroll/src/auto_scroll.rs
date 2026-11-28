use serde::{Deserialize, Serialize};
use snapshotty_core::{Point, Rect};

use crate::types::{ScrollingCapturePhase, StitchOutcome, StitchUpdate};

/// Closed-loop Auto Scroll state machine phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AutoScrollPhase {
    #[default]
    Idle,
    EmittingBoundedStep,
    WaitingForSettle,
    RequestingCommit,
    WaitingForCommitResult,
    DecidingNextAction,
}

/// Reason Auto Scroll was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AutoScrollStopReason {
    #[default]
    None,
    UserToggle,
    FinishRequested,
    CancelRequested,
}

/// Next action decided from a settled Auto Scroll commit result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AutoScrollStitchAction {
    KeepScrolling,
    RetryStep,
    RetryCommit,
    StopScrolling,
    FinishCapture,
}

/// Computed scroll burst & settle plan for one Auto Scroll step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoScrollStepPlan {
    pub tick_count: u32,
    pub posted_distance_points: f64,
    pub tick_interval_ms: u64,
    pub settle_ms: u64,
}

/// Active Auto Scroll step state.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoScrollStep {
    pub id: u64,
    pub generation: u64,
    pub plan: AutoScrollStepPlan,
    pub is_retry: bool,
    pub posted_tick_count: u32,
    pub last_synthetic_event_ms: Option<u64>,
    pub post_event_frame_count: u32,
    pub commit_requested: bool,
}

impl AutoScrollStep {
    pub fn has_posted_events(&self) -> bool {
        self.posted_tick_count > 0
    }
}

/// Policy constants and pure calculations for closed-loop Auto Scroll.
pub struct ScrollingCaptureAutoScrollPolicy;

impl ScrollingCaptureAutoScrollPolicy {
    pub const HOVER_PADDING: f64 = 16.0;
    pub const ALIGNMENT_FAILURE_STOP_THRESHOLD: u32 = 3;
    pub const NO_MOVEMENT_FINISH_THRESHOLD: u32 = 10;
    pub const WHEEL_DELTA_Y: i32 = -8;
    pub const TICK_INTERVAL_MS: u64 = 16;
    pub const SETTLE_MS: u64 = 300;
    pub const RETRY_SETTLE_MS: u64 = 450;
    pub const PAUSED_INTERVAL_MS: u64 = 150;
    pub const FRESH_FRAME_TIMEOUT_MS: u64 = 600;
    pub const TARGET_VIEWPORT_FRACTION: f64 = 0.12;
    pub const MAX_SAFE_VIEWPORT_FRACTION: f64 = 0.15;
    pub const MIN_STEP_POINTS: f64 = 16.0;
    pub const MAX_STEP_POINTS: f64 = 120.0;
    pub const MAX_SMALL_REGION_FRACTION: f64 = 0.35;

    pub fn can_toggle(
        phase: ScrollingCapturePhase,
        accepted_frame_count: u32,
        is_auto_scrolling: bool,
    ) -> bool {
        match phase {
            ScrollingCapturePhase::Capturing => is_auto_scrolling || accepted_frame_count > 0,
            ScrollingCapturePhase::Ready
            | ScrollingCapturePhase::Finalizing
            | ScrollingCapturePhase::Saving => false,
        }
    }

    /// Returns a clamped scroll target point inside `selected_rect` when `mouse_location`
    /// is within `selected_rect` expanded by `HOVER_PADDING` (16pt), or `None` when outside.
    pub fn scroll_target_point(mouse_location: Point, selected_rect: Rect) -> Option<Point> {
        let hover_rect = selected_rect.inset(-Self::HOVER_PADDING, -Self::HOVER_PADDING);
        if !hover_rect.contains_point(mouse_location) {
            return None;
        }
        let min_x = selected_rect.min_x() + 1.0;
        let max_x = (selected_rect.max_x() - 1.0).max(min_x);
        let min_y = selected_rect.min_y() + 1.0;
        let max_y = (selected_rect.max_y() - 1.0).max(min_y);
        Some(Point::new(
            mouse_location.x.clamp(min_x, max_x),
            mouse_location.y.clamp(min_y, max_y),
        ))
    }

    /// Computes step distance in points: `12%` of `region_height` clamped to `16..=120pt`,
    /// bounded by `35%` on small regions.
    pub fn step_distance_points(region_height: f64) -> f64 {
        let height = region_height.max(1.0);
        let preferred = (height * Self::TARGET_VIEWPORT_FRACTION)
            .min(height * Self::MAX_SAFE_VIEWPORT_FRACTION);
        let step = preferred.clamp(Self::MIN_STEP_POINTS, Self::MAX_STEP_POINTS);
        step.min((height * Self::MAX_SMALL_REGION_FRACTION).max(1.0))
    }

    pub fn tick_count(step_distance_points: f64) -> u32 {
        let mag = f64::from(Self::WHEEL_DELTA_Y.abs());
        if mag <= 0.0 {
            return 1;
        }
        ((step_distance_points / mag).floor() as u32).max(1)
    }

    pub fn step_plan(region_height: f64, is_retry: bool) -> AutoScrollStepPlan {
        let full_step = Self::step_distance_points(region_height);
        let step = if is_retry {
            full_step.min((full_step * 0.55).max(Self::MIN_STEP_POINTS))
        } else {
            full_step
        };
        let ticks = Self::tick_count(step);
        AutoScrollStepPlan {
            tick_count: ticks,
            posted_distance_points: f64::from(ticks) * f64::from(Self::WHEEL_DELTA_Y.abs()),
            tick_interval_ms: Self::TICK_INTERVAL_MS,
            settle_ms: if is_retry {
                Self::RETRY_SETTLE_MS
            } else {
                Self::SETTLE_MS
            },
        }
    }

    pub fn expected_signed_delta_pixels(
        posted_distance_points: f64,
        observed_distance_points: f64,
        scale_factor: f64,
    ) -> i32 {
        let scale = scale_factor.max(1.0);
        let observed_pixels = (observed_distance_points * scale).round() as i32;
        if observed_pixels.abs() > 2 {
            return observed_pixels;
        }
        let sign = if Self::WHEEL_DELTA_Y < 0 { -1.0 } else { 1.0 };
        (posted_distance_points.abs() * scale * sign).round() as i32
    }

    pub fn is_commit_frame_eligible(
        captured_at_ms: u64,
        last_synthetic_event_ms: Option<u64>,
    ) -> bool {
        match last_synthetic_event_ms {
            Some(ts) => captured_at_ms > ts,
            None => true,
        }
    }

    pub fn stitch_action(
        update: &StitchUpdate,
        consecutive_no_movement_count: u32,
    ) -> AutoScrollStitchAction {
        match update.outcome {
            StitchOutcome::ReachedHeightLimit => AutoScrollStitchAction::FinishCapture,
            StitchOutcome::IgnoredAlignmentFailed
                if update.match_failure_count >= Self::ALIGNMENT_FAILURE_STOP_THRESHOLD =>
            {
                AutoScrollStitchAction::StopScrolling
            }
            StitchOutcome::IgnoredAlignmentFailed => AutoScrollStitchAction::RetryCommit,
            StitchOutcome::IgnoredNoMovement {
                likely_reached_boundary,
            } => {
                if (likely_reached_boundary || update.likely_reached_boundary)
                    && consecutive_no_movement_count >= Self::NO_MOVEMENT_FINISH_THRESHOLD
                {
                    AutoScrollStitchAction::FinishCapture
                } else {
                    AutoScrollStitchAction::RetryStep
                }
            }
            StitchOutcome::Initialized | StitchOutcome::Appended(_) => {
                AutoScrollStitchAction::KeepScrolling
            }
        }
    }

    pub fn action_for_missing_stitch_update(
        consecutive_failure_count: u32,
    ) -> AutoScrollStitchAction {
        if consecutive_failure_count >= Self::ALIGNMENT_FAILURE_STOP_THRESHOLD {
            AutoScrollStitchAction::StopScrolling
        } else {
            AutoScrollStitchAction::RetryCommit
        }
    }

    pub fn should_take_smaller_follow_up_step(
        accepted_delta_pixels: u32,
        expected_signed_delta_pixels: Option<i32>,
    ) -> bool {
        let Some(expected) = expected_signed_delta_pixels.map(|v| v.unsigned_abs()) else {
            return false;
        };
        if expected <= 24 {
            return false;
        }
        accepted_delta_pixels < (expected / 2).max(18)
    }
}

/// Closed-loop Auto Scroll controller ensuring one bounded step, settle, and commit at a time.
#[derive(Debug, Clone)]
pub struct ScrollingCaptureAutoScrollController {
    phase: AutoScrollPhase,
    active_step: Option<AutoScrollStep>,
    next_step_id: u64,
    generation: u64,
    consecutive_no_movement_count: u32,
    consecutive_failure_count: u32,
    stop_reason: AutoScrollStopReason,
    step_count: u32,
    settled_commit_count: u32,
    retry_count: u32,
    rejected_stale_frame_count: u32,
    boundary_confirmation_count: u32,
}

impl Default for ScrollingCaptureAutoScrollController {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollingCaptureAutoScrollController {
    pub fn new() -> Self {
        Self {
            phase: AutoScrollPhase::Idle,
            active_step: None,
            next_step_id: 0,
            generation: 0,
            consecutive_no_movement_count: 0,
            consecutive_failure_count: 0,
            stop_reason: AutoScrollStopReason::None,
            step_count: 0,
            settled_commit_count: 0,
            retry_count: 0,
            rejected_stale_frame_count: 0,
            boundary_confirmation_count: 0,
        }
    }

    pub fn phase(&self) -> AutoScrollPhase {
        self.phase
    }

    pub fn active_step(&self) -> Option<&AutoScrollStep> {
        self.active_step.as_ref()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn consecutive_no_movement_count(&self) -> u32 {
        self.consecutive_no_movement_count
    }

    pub fn consecutive_failure_count(&self) -> u32 {
        self.consecutive_failure_count
    }

    pub fn stop_reason(&self) -> AutoScrollStopReason {
        self.stop_reason
    }

    pub fn step_count(&self) -> u32 {
        self.step_count
    }

    pub fn settled_commit_count(&self) -> u32 {
        self.settled_commit_count
    }

    pub fn retry_count(&self) -> u32 {
        self.retry_count
    }

    pub fn rejected_stale_frame_count(&self) -> u32 {
        self.rejected_stale_frame_count
    }

    pub fn boundary_confirmation_count(&self) -> u32 {
        self.boundary_confirmation_count
    }

    pub fn is_driving(&self) -> bool {
        self.stop_reason != AutoScrollStopReason::CancelRequested
            && (self.phase != AutoScrollPhase::Idle
                || self.stop_reason == AutoScrollStopReason::FinishRequested)
    }

    pub fn suppresses_manual_commit_loop(&self) -> bool {
        self.phase != AutoScrollPhase::Idle
    }

    pub fn can_begin_step(&self) -> bool {
        if self.stop_reason != AutoScrollStopReason::None {
            return false;
        }
        match self.phase {
            AutoScrollPhase::Idle | AutoScrollPhase::DecidingNextAction => {
                self.active_step.as_ref().is_none_or(|s| s.commit_requested)
            }
            AutoScrollPhase::EmittingBoundedStep
            | AutoScrollPhase::WaitingForSettle
            | AutoScrollPhase::RequestingCommit
            | AutoScrollPhase::WaitingForCommitResult => false,
        }
    }

    pub fn is_idle_for_finish(&self) -> bool {
        match self.phase {
            AutoScrollPhase::Idle => true,
            AutoScrollPhase::DecidingNextAction => self.stop_reason != AutoScrollStopReason::None,
            AutoScrollPhase::EmittingBoundedStep
            | AutoScrollPhase::WaitingForSettle
            | AutoScrollPhase::RequestingCommit
            | AutoScrollPhase::WaitingForCommitResult => false,
        }
    }

    pub fn start(&mut self, generation: u64) {
        self.generation = generation;
        self.phase = AutoScrollPhase::Idle;
        self.active_step = None;
        self.consecutive_no_movement_count = 0;
        self.consecutive_failure_count = 0;
        self.stop_reason = AutoScrollStopReason::None;
        self.step_count = 0;
        self.settled_commit_count = 0;
        self.retry_count = 0;
        self.rejected_stale_frame_count = 0;
        self.boundary_confirmation_count = 0;
    }

    pub fn request_stop(&mut self, reason: AutoScrollStopReason) {
        self.stop_reason = reason;
        if self.active_step.is_none() {
            self.phase = AutoScrollPhase::Idle;
        }
        if reason == AutoScrollStopReason::CancelRequested {
            self.invalidate(self.generation);
        }
    }

    pub fn invalidate(&mut self, generation: u64) {
        self.generation = generation;
        self.phase = AutoScrollPhase::Idle;
        self.active_step = None;
        self.stop_reason = AutoScrollStopReason::CancelRequested;
    }

    pub fn matches_generation(&self, generation: u64) -> bool {
        generation == self.generation && self.stop_reason != AutoScrollStopReason::CancelRequested
    }

    pub fn begin_step(
        &mut self,
        generation: u64,
        region_height: f64,
        is_retry: bool,
    ) -> Option<AutoScrollStep> {
        if !self.matches_generation(generation) || !self.can_begin_step() {
            return None;
        }
        self.next_step_id += 1;
        let plan = ScrollingCaptureAutoScrollPolicy::step_plan(region_height, is_retry);
        let step = AutoScrollStep {
            id: self.next_step_id,
            generation,
            plan,
            is_retry,
            posted_tick_count: 0,
            last_synthetic_event_ms: None,
            post_event_frame_count: 0,
            commit_requested: false,
        };
        self.active_step = Some(step.clone());
        self.phase = AutoScrollPhase::EmittingBoundedStep;
        self.step_count += 1;
        if is_retry {
            self.retry_count += 1;
        }
        Some(step)
    }

    pub fn note_synthetic_event(&mut self, timestamp_ms: u64, generation: u64) {
        if !self.matches_generation(generation)
            || self.phase != AutoScrollPhase::EmittingBoundedStep
        {
            return;
        }
        if let Some(step) = &mut self.active_step {
            step.posted_tick_count += 1;
            step.last_synthetic_event_ms = Some(timestamp_ms);
        }
    }

    pub fn abort_active_step_without_commit(&mut self, generation: u64) -> bool {
        if !self.matches_generation(generation) {
            return false;
        }
        match self.phase {
            AutoScrollPhase::EmittingBoundedStep
            | AutoScrollPhase::WaitingForSettle
            | AutoScrollPhase::RequestingCommit => {
                self.active_step = None;
                self.phase = AutoScrollPhase::Idle;
                true
            }
            AutoScrollPhase::Idle
            | AutoScrollPhase::WaitingForCommitResult
            | AutoScrollPhase::DecidingNextAction => false,
        }
    }

    pub fn finish_emitting(&mut self, generation: u64) -> bool {
        if !self.matches_generation(generation)
            || self.phase != AutoScrollPhase::EmittingBoundedStep
        {
            return false;
        }
        let has_posted = self
            .active_step
            .as_ref()
            .is_some_and(|s| s.has_posted_events());
        if !has_posted {
            self.active_step = None;
            self.phase = AutoScrollPhase::Idle;
            return false;
        }
        self.phase = AutoScrollPhase::WaitingForSettle;
        true
    }

    pub fn mark_ready_to_commit(&mut self, generation: u64) -> bool {
        if !self.matches_generation(generation)
            || self.phase != AutoScrollPhase::WaitingForSettle
            || !self
                .active_step
                .as_ref()
                .is_some_and(|s| s.has_posted_events())
        {
            return false;
        }
        self.phase = AutoScrollPhase::RequestingCommit;
        true
    }

    pub fn should_accept_commit_request(&self, generation: u64, step_id: u64) -> bool {
        if !self.matches_generation(generation) || self.phase != AutoScrollPhase::RequestingCommit {
            return false;
        }
        self.active_step
            .as_ref()
            .is_some_and(|s| s.id == step_id && !s.commit_requested)
    }

    pub fn note_commit_requested(&mut self, generation: u64, step_id: u64) -> bool {
        if !self.should_accept_commit_request(generation, step_id) {
            return false;
        }
        if let Some(step) = &mut self.active_step {
            step.commit_requested = true;
        }
        self.phase = AutoScrollPhase::WaitingForCommitResult;
        self.settled_commit_count += 1;
        true
    }

    pub fn is_frame_eligible(&self, captured_at_ms: u64, generation: u64) -> bool {
        if !self.matches_generation(generation) {
            return false;
        }
        ScrollingCaptureAutoScrollPolicy::is_commit_frame_eligible(
            captured_at_ms,
            self.active_step
                .as_ref()
                .and_then(|s| s.last_synthetic_event_ms),
        )
    }

    pub fn note_rejected_stale_frame(&mut self) {
        self.rejected_stale_frame_count += 1;
    }

    pub fn note_post_event_frame(&mut self, captured_at_ms: u64, generation: u64) {
        if !self.is_frame_eligible(captured_at_ms, generation) {
            return;
        }
        if let Some(step) = &mut self.active_step {
            step.post_event_frame_count += 1;
        }
    }

    pub fn expected_signed_delta_pixels(
        &self,
        observed_distance_points: f64,
        scale_factor: f64,
    ) -> Option<i32> {
        let step = self.active_step.as_ref()?;
        let posted = f64::from(step.posted_tick_count)
            * f64::from(ScrollingCaptureAutoScrollPolicy::WHEEL_DELTA_Y.abs());
        Some(
            ScrollingCaptureAutoScrollPolicy::expected_signed_delta_pixels(
                posted,
                observed_distance_points,
                scale_factor,
            ),
        )
    }

    pub fn handle_commit_result(
        &mut self,
        generation: u64,
        step_id: u64,
        update: Option<&StitchUpdate>,
    ) -> Option<AutoScrollStitchAction> {
        if !self.matches_generation(generation)
            || self.phase != AutoScrollPhase::WaitingForCommitResult
            || self.active_step.as_ref().is_none_or(|s| s.id != step_id)
        {
            return None;
        }

        self.phase = AutoScrollPhase::DecidingNextAction;
        let action = if let Some(upd) = update {
            match upd.outcome {
                StitchOutcome::IgnoredNoMovement {
                    likely_reached_boundary,
                } => {
                    self.consecutive_failure_count = 0;
                    if likely_reached_boundary || upd.likely_reached_boundary {
                        self.consecutive_no_movement_count += 1;
                        self.boundary_confirmation_count += 1;
                    } else {
                        self.consecutive_no_movement_count = 0;
                    }
                }
                StitchOutcome::Initialized
                | StitchOutcome::Appended(_)
                | StitchOutcome::ReachedHeightLimit => {
                    self.consecutive_no_movement_count = 0;
                    self.consecutive_failure_count = 0;
                }
                StitchOutcome::IgnoredAlignmentFailed => {
                    self.consecutive_no_movement_count = 0;
                    self.consecutive_failure_count += 1;
                }
            }
            if self.consecutive_failure_count
                >= ScrollingCaptureAutoScrollPolicy::ALIGNMENT_FAILURE_STOP_THRESHOLD
            {
                AutoScrollStitchAction::StopScrolling
            } else {
                ScrollingCaptureAutoScrollPolicy::stitch_action(
                    upd,
                    self.consecutive_no_movement_count,
                )
            }
        } else {
            self.consecutive_no_movement_count = 0;
            self.consecutive_failure_count += 1;
            ScrollingCaptureAutoScrollPolicy::action_for_missing_stitch_update(
                self.consecutive_failure_count,
            )
        };

        if action == AutoScrollStitchAction::RetryCommit
            && self.stop_reason == AutoScrollStopReason::None
        {
            if let Some(step) = &mut self.active_step {
                step.commit_requested = false;
            }
            self.retry_count += 1;
            self.phase = AutoScrollPhase::WaitingForSettle;
        } else {
            self.active_step = None;
            if self.stop_reason != AutoScrollStopReason::None {
                self.phase = AutoScrollPhase::Idle;
            }
        }

        Some(action)
    }
}

/// Threshold gear for manual scroll detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScrollGear {
    Default,
    Fast,
}

/// Concrete threshold values for a given [`ScrollGear`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrollThresholds {
    pub gear: ScrollGear,
    pub min_pending_points: f64,
    pub forced_refresh_points: f64,
    pub settle_delay_ms: u64,
    pub min_spacing_ms: u64,
    pub idle_timeout_ms: u64,
}

/// Result of feeding a scroll wheel event into [`ScrollDetectionAccumulator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollEventOutcome {
    Ignored,
    Accepted,
    DirectionReversed,
    MixedDirections,
}

/// What action the live-refresh loop should take when polled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollFlushDecision {
    Wait,
    RefreshLive,
    RefreshIdleFlush,
    IdleExpired,
}

/// Accumulates manual scroll wheel deltas, tracks locked direction & reversal,
/// enforces Default vs Fast gear thresholds, and computes blended expected deltas.
#[derive(Debug, Clone)]
pub struct ScrollDetectionAccumulator {
    pending_distance_points: f64,
    pending_direction: Option<i8>,
    pending_mixed_directions: bool,
    locked_direction: Option<i8>,
    last_scroll_event_ms: Option<u64>,
    last_refresh_ms: Option<u64>,
    last_accepted_delta_pixels: Option<u32>,
}

impl Default for ScrollDetectionAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollDetectionAccumulator {
    pub const HIT_SLOP_POINTS: f64 = 32.0;
    pub const NON_PRECISE_MULTIPLIER: f64 = 18.0;
    pub const MIN_DELTA_POINTS: f64 = 0.5;
    pub const MIN_PENDING_MOTION_POINTS: f64 = 2.0;

    pub const DEFAULT_MIN_PENDING_POINTS: f64 = 10.0;
    pub const FAST_MIN_PENDING_POINTS: f64 = 8.0;
    pub const DEFAULT_FORCED_REFRESH_POINTS: f64 = 42.0;
    pub const FAST_FORCED_REFRESH_POINTS: f64 = 28.0;
    pub const DEFAULT_SETTLE_DELAY_MS: u64 = 50;
    pub const FAST_SETTLE_DELAY_MS: u64 = 30;
    pub const DEFAULT_MIN_SPACING_MS: u64 = 90;
    pub const FAST_MIN_SPACING_MS: u64 = 60;
    pub const IDLE_TIMEOUT_MS: u64 = 280;

    pub fn new() -> Self {
        Self {
            pending_distance_points: 0.0,
            pending_direction: None,
            pending_mixed_directions: false,
            locked_direction: None,
            last_scroll_event_ms: None,
            last_refresh_ms: None,
            last_accepted_delta_pixels: None,
        }
    }

    pub fn pending_distance_points(&self) -> f64 {
        self.pending_distance_points
    }

    pub fn pending_direction(&self) -> Option<i8> {
        self.pending_direction
    }

    pub fn pending_mixed_directions(&self) -> bool {
        self.pending_mixed_directions
    }

    pub fn locked_direction(&self) -> Option<i8> {
        self.locked_direction
    }

    pub fn last_accepted_delta_pixels(&self) -> Option<u32> {
        self.last_accepted_delta_pixels
    }

    pub fn gear(&self) -> ScrollGear {
        if self.last_accepted_delta_pixels.is_none() {
            ScrollGear::Default
        } else {
            ScrollGear::Fast
        }
    }

    pub fn thresholds(&self, scale_factor: f64) -> ScrollThresholds {
        match self.last_accepted_delta_pixels {
            None => ScrollThresholds {
                gear: ScrollGear::Default,
                min_pending_points: Self::DEFAULT_MIN_PENDING_POINTS,
                forced_refresh_points: Self::DEFAULT_FORCED_REFRESH_POINTS,
                settle_delay_ms: Self::DEFAULT_SETTLE_DELAY_MS,
                min_spacing_ms: Self::DEFAULT_MIN_SPACING_MS,
                idle_timeout_ms: Self::IDLE_TIMEOUT_MS,
            },
            Some(last_px) if last_px > 0 => {
                let estimated_points = f64::from(last_px) / scale_factor.max(1.0);
                let adaptive_forced = (estimated_points * 0.42).clamp(
                    Self::FAST_FORCED_REFRESH_POINTS,
                    Self::DEFAULT_FORCED_REFRESH_POINTS,
                );
                ScrollThresholds {
                    gear: ScrollGear::Fast,
                    min_pending_points: Self::FAST_MIN_PENDING_POINTS,
                    forced_refresh_points: adaptive_forced,
                    settle_delay_ms: Self::FAST_SETTLE_DELAY_MS,
                    min_spacing_ms: Self::FAST_MIN_SPACING_MS,
                    idle_timeout_ms: Self::IDLE_TIMEOUT_MS,
                }
            }
            Some(_) => ScrollThresholds {
                gear: ScrollGear::Fast,
                min_pending_points: Self::FAST_MIN_PENDING_POINTS,
                forced_refresh_points: Self::DEFAULT_FORCED_REFRESH_POINTS,
                settle_delay_ms: Self::FAST_SETTLE_DELAY_MS,
                min_spacing_ms: Self::FAST_MIN_SPACING_MS,
                idle_timeout_ms: Self::IDLE_TIMEOUT_MS,
            },
        }
    }

    /// Processes a scroll wheel event at `pointer` relative to `selected_rect`.
    pub fn record_event(
        &mut self,
        pointer: Point,
        selected_rect: Rect,
        raw_delta_x: f64,
        raw_delta_y: f64,
        has_precise_deltas: bool,
        timestamp_ms: u64,
    ) -> ScrollEventOutcome {
        if raw_delta_y.abs() < raw_delta_x.abs() {
            return ScrollEventOutcome::Ignored;
        }
        let hit_rect = selected_rect.inset(-Self::HIT_SLOP_POINTS, -Self::HIT_SLOP_POINTS);
        if !hit_rect.contains_point(pointer) {
            return ScrollEventOutcome::Ignored;
        }
        let multiplier = if has_precise_deltas {
            1.0
        } else {
            Self::NON_PRECISE_MULTIPLIER
        };
        let delta_y = raw_delta_y * multiplier;
        if delta_y.abs() <= Self::MIN_DELTA_POINTS {
            return ScrollEventOutcome::Ignored;
        }

        let direction: i8 = if delta_y > 0.0 { 1 } else { -1 };
        if let Some(locked) = self.locked_direction
            && direction != locked
        {
            self.discard_pending();
            return ScrollEventOutcome::DirectionReversed;
        }

        let mut outcome = ScrollEventOutcome::Accepted;
        if let Some(pending_dir) = self.pending_direction {
            if pending_dir != direction {
                self.pending_mixed_directions = true;
                outcome = ScrollEventOutcome::MixedDirections;
            }
        } else {
            self.pending_direction = Some(direction);
        }

        self.pending_distance_points += delta_y;
        self.last_scroll_event_ms = Some(timestamp_ms);
        outcome
    }

    pub fn discard_pending(&mut self) {
        self.pending_distance_points = 0.0;
        self.pending_direction = None;
        self.pending_mixed_directions = false;
    }

    /// Evaluates whether the live refresh loop should schedule a commit at `now_ms`.
    pub fn evaluate_refresh(
        &self,
        now_ms: u64,
        is_refreshing: bool,
        scale_factor: f64,
    ) -> ScrollFlushDecision {
        let thresh = self.thresholds(scale_factor);
        let idle_ms = self
            .last_scroll_event_ms
            .map_or(u64::MAX, |ts| now_ms.saturating_sub(ts));
        let pending_dist = self.pending_distance_points.abs();
        let has_pending_motion = pending_dist > Self::MIN_PENDING_MOTION_POINTS;
        let can_start = !is_refreshing
            && self
                .last_refresh_ms
                .is_none_or(|last| now_ms.saturating_sub(last) >= thresh.min_spacing_ms);

        let has_settled_motion =
            pending_dist >= thresh.min_pending_points && idle_ms >= thresh.settle_delay_ms;
        if has_pending_motion
            && (has_settled_motion || pending_dist >= thresh.forced_refresh_points)
            && can_start
        {
            return ScrollFlushDecision::RefreshLive;
        }

        if idle_ms >= thresh.idle_timeout_ms {
            if has_pending_motion && can_start {
                return ScrollFlushDecision::RefreshIdleFlush;
            }
            return ScrollFlushDecision::IdleExpired;
        }

        ScrollFlushDecision::Wait
    }

    /// Consumes pending scroll state into an optional `expected_signed_delta_pixels`
    /// and a flag indicating whether mixed directions occurred in the batch.
    pub fn take_commit_batch(
        &mut self,
        scale_factor: f64,
        now_ms: u64,
    ) -> (Option<i32>, Option<i8>, bool) {
        let dir = self.pending_direction;
        let mixed = self.pending_mixed_directions;
        let expected = if self.pending_distance_points.abs() > Self::MIN_PENDING_MOTION_POINTS {
            let raw_px = (self.pending_distance_points * scale_factor.max(1.0)).round() as i32;
            Some(self.normalized_expected_delta_pixels(raw_px))
        } else {
            None
        };
        self.discard_pending();
        self.last_refresh_ms = Some(now_ms);
        (expected, dir, mixed)
    }

    /// Records an accepted stitch delta to shift from `Default` into `Fast` gear
    /// and lock the scroll direction.
    pub fn note_accepted_delta(&mut self, delta_y: u32, batch_direction: Option<i8>) {
        self.last_accepted_delta_pixels = Some(delta_y);
        if self.locked_direction.is_none() {
            self.locked_direction = batch_direction;
        }
    }

    /// Blends and clamps a raw pixel delta against `last_accepted_delta_pixels`
    /// (`55%..=185%` band, min 16px, max 1600px when unseeded).
    pub fn normalized_expected_delta_pixels(&self, raw_value: i32) -> i32 {
        if raw_value == 0 {
            return 0;
        }
        let sign = if raw_value > 0 { 1 } else { -1 };
        let magnitude = raw_value.unsigned_abs();
        let Some(last_px) = self.last_accepted_delta_pixels else {
            return sign * (magnitude.clamp(16, 1_600) as i32);
        };
        if last_px == 0 {
            return sign * (magnitude.clamp(16, 1_600) as i32);
        }

        let blended = ((f64::from(magnitude) + f64::from(last_px)) / 2.0).round() as u32;
        let lower = ((f64::from(last_px) * 0.55) as u32).max(16);
        let upper = ((f64::from(last_px) * 1.85) as u32).max(lower + 28);
        let clamped = blended.clamp(lower, upper);
        sign * (clamped as i32)
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }
}
