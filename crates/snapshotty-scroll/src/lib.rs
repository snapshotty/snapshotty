//! Vertical scrolling capture engine: frame ring, commit coalescing, sticky
//! chrome & sidebar exclusion, bottom-edge fade clearance, whole-overlap
//! offset verification, slice-only vertical stitcher, and closed-loop auto scroll.

pub mod auto_scroll;
pub mod edge_dimming;
pub mod frame_ring;
pub mod offset_verifier;
pub mod sticky_edges;
pub mod stitcher;
pub mod types;

pub use auto_scroll::{
    AutoScrollPhase, AutoScrollStep, AutoScrollStepPlan, AutoScrollStitchAction,
    AutoScrollStopReason, ScrollDetectionAccumulator, ScrollEventOutcome, ScrollFlushDecision,
    ScrollGear, ScrollThresholds, ScrollingCaptureAutoScrollController,
    ScrollingCaptureAutoScrollPolicy,
};
pub use edge_dimming::{LumaPlane, ScrollingCaptureEdgeDimmingDetector};
pub use frame_ring::{
    CommitRequest, FrameStability, ScrollingCaptureCommitScheduler, ScrollingCaptureFrameRing,
    TimestampedFrame,
};
pub use offset_verifier::{Evidence, Plan, ScrollingCaptureOffsetVerifier, Verdict};
pub use sticky_edges::{
    ScrollingCaptureStickyEdges, StaticSides, StickyEdgeAccumulator, StickyEdgeDetector,
    StickyEdges,
};
pub use stitcher::{ContentSlice, ScrollingCaptureCommitFrameNormalizer, ScrollingCaptureStitcher};
pub use types::{
    CommitFrameSource, MergeDirection, PreviewTruthState, ScrollingCaptureConfiguration,
    ScrollingCapturePhase, ScrollingCaptureSessionMetrics, ScrollingCaptureSessionModel,
    ScrollingRuntimeState, SelectionGuidance, SelectionGuidanceKind, SelectionGuidanceTone,
    StitchAlignmentDebugInfo, StitchAlignmentPath, StitchOutcome, StitchSafety, StitchUpdate,
};
