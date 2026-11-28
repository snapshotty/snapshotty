pub mod cloud_history;
pub mod database;
pub mod history;
pub mod recording_metadata;
pub mod temp_captures;

pub use cloud_history::{CloudProviderType, CloudUploadHistoryStore, CloudUploadRecord};
pub use database::{DatabaseManager, DbError, Result};
pub use history::{
    CaptureHistoryRecord, CaptureHistoryRetentionService, CaptureHistoryStore, CaptureHistoryType,
    HistoryThumbnailGenerator, HistoryTimeFilter, PersistedFileSignature, RetentionPolicy,
    RetentionSweepReport,
};
pub use recording_metadata::{
    MouseSample, MouseSampleInterpolator, RecordedClick, RecordedClickButton, RecordedClickPhase,
    RecordedCursorChange, RecordedCursorImage, RecordingAudioSourceTrack,
    RecordingAudioSourceTrackRole, RecordingCameraSource, RecordingCoordinateSpace,
    RecordingCursorCapture, RecordingMetadata, RecordingMetadataStore, RecordingSidecarKind,
    RecordingTimeRange,
};
pub use temp_captures::{
    CaptureStorageManager, OrphanCleanupPolicy, OrphanCleanupReport, RecordingSavePlan,
    TempCaptureManager,
};
