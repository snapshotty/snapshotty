//! Snapshotty Video Editor: 3-axis non-destructive clip sequence, Follow-Mouse smart camera,
//! shutter-angle motion blur, Studio cursor/camera/caption layers, session persistence,
//! and FFmpeg + Cairo/Pango export pipeline.

pub mod crop;
pub mod exporter;
pub mod session_store;
pub mod smart_zoom;
pub mod state;
pub mod studio;
pub mod timeline;
pub mod zoom_autofocus;

pub use crop::{CropHandle, CropPixels, VideoCrop};
pub use exporter::{
    RecordingAudioCompatibilityExporter, StudioFlattenExporter, VideoEditorExporter,
    build_atempo_filter_chain,
};
pub use session_store::{
    PersistedVideoEditorEditState, PersistedVideoEditorSession, PreparedSourceSnapshot,
    VIDEO_EDITOR_SESSION_SCHEMA_VERSION, VideoEditorSessionData, VideoEditorSessionStore,
};
pub use smart_zoom::{SmartZoomMoment, SmartZoomOptions, plan_smart_zoom};
pub use state::{
    AudioExportMode, AudioMode, EditorAction, ExportDimensionPreset, ExportQuality, ExportSettings,
    MediaProbeInfo, VideoEditorAudioTrackRole, VideoEditorExportLayout, VideoEditorState,
};
pub use studio::{
    CameraHiddenRange, CameraLayer, CameraShape, CaptionLineBreaker, CaptionPosition,
    CaptionRenderer, CaptionSegment, ClickSoundSynthesizer, CursorClickEffect, CursorLayer,
    CursorPulse, CursorSprite, DirectionalBlurTap, MotionBlurEngine, ResolvedCursorFrame,
    ShutterPlan, ShutterTap, SpeedSegment, SubtitleCue, SubtitleWriter, TranscriptCliEngine,
    TranscriptWord, VideoEditorCameraSettings, VideoEditorCaptionResolver,
    VideoEditorCaptionSettings, VideoEditorCaptions, VideoEditorCursorResolver,
    VideoEditorCursorSettings, VideoEditorMotionBlurSettings, VideoEditorSourceTimeMapping,
    VideoEditorTranscriptService,
};
pub use timeline::{
    ClipSource, SequenceSpan, TimeRange, TimelineClip, TimelineCut, TimelineCutResult,
    TimelinePlacement, TimelineSequence, TimelineSequenceMap, TimelineViewport,
};
pub use zoom_autofocus::{
    AutoFocusAccuracyMetrics, AutoFocusCameraSample, AutoFocusSettings, VideoEditorAutoFocusEngine,
    VideoEditorCameraState, ZoomCalculator, ZoomInterpolation, ZoomSegment, ZoomType,
};
