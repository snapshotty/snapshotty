pub mod preferences;
pub mod secrets;
pub mod shortcuts;
pub mod toml_sync;

pub use preferences::{
    AfterCaptureActions, AfterCaptureMatrix, AfterCaptureType, AnnotateClipboardImageBehavior,
    AnnotatePreferences, AnnotationShortcutModifier, AppearanceMode, CaptureHistoryType,
    CapturePreferences, CaptureToolbarBuiltin, CaptureToolbarConfig, CaptureToolbarEntry,
    CaptureToolbarItem, CliApprovedCaller, CliCallerDecision, ClipboardImageContentOption,
    CloudExpireTime, CloudPreferences, CloudProviderType, CloudShareLinkStyle,
    CloudUploadFloatingPosition, CustomHttpMethod, CustomOcrModel, CustomUploaderBody,
    CustomUploaderDefinition, CustomUploaderKeyValue, CustomUploaderResponseExtractor,
    GeneralPreferences, HistoryBackgroundStyle, HistoryPanelPosition, HistoryPreferences,
    ImageFormatOption, KeystrokeOverlayConfig, KeystrokeOverlayPosition, MAX_CUSTOM_UPLOADERS,
    MagnifierShape, MagnifierSizeOption, MagnifierStyle, MeasureAxis, MeasureUnit,
    MenuBarIconStyle, MenuBarItemKind, MenuBarPreferences, MouseHighlightConfig,
    OcrTranslatePreferences, Preferences, PreferencesStore, QuickAccessActionSlot,
    QuickAccessAnimationStyle, QuickAccessPinZoomMode, QuickAccessPosition, QuickAccessPreferences,
    QuickAccessTrackpadSwipeMode, RecordingMaxResolution, RecordingOutputMode,
    RecordingPreferences, StampPreferences, UpdateChannel, UpdatesPreferences, VideoEditorAiLayout,
    VideoFormat, VideoQuality,
};
pub use secrets::{SecretBackend, SecretStore};
pub use shortcuts::{
    AnnotateActionShortcutKind, AnnotationToolType, AutomationShortcutBinding, GlobalShortcutKind,
    ModifierMask, OverlayShortcutKind, QuickAccessActionKind, RESERVED_VIDEO_EDITOR_COMBOS,
    ShortcutConfig, ShortcutOwner, ShortcutPreferences, ShortcutSwapProposal,
    ShortcutValidationDecision, ShortcutValidationIssue, ShortcutValidationService,
    ShortcutValidationSeverity, ShortcutValue, VideoEditorActionShortcutKind,
    is_reserved_video_editor_combo, normalize_shortcut_key, parse_toml_modifiers,
};
pub use toml_sync::{
    AutoImportResult, AutoImportStatus, CONFIG_SCHEMA_VERSION, ConfigError, ConfigurationExporter,
    ConfigurationImporter, ConfigurationSyncCoordinator, ImportOutcome, SNAPSHOTTY_MIN_VERSION,
    SyncResult, SyncStatus, ValidatedConfigImport,
};
