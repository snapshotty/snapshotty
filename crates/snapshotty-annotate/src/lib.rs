//! Image annotation models, Cairo/Pango renderer, effects, adjustments, state, and sessions.

pub mod adjustments;
pub mod background;
pub mod models;
pub mod renderer;
pub mod session_store;
pub mod state;

pub use adjustments::{
    AnnotateImageAdjustmentRenderer, ImageAdjustmentGroup, ImageAdjustments, ImageFilterPreset,
};
pub use background::{
    AspectRatioOption, AspectRatioOrientation, BUNDLED_WALLPAPERS, BackgroundStyle,
    BlurredBackgroundEffect, BundledWallpaper, CanvasEffects, CanvasPreset, CanvasPresetPayload,
    CanvasPresetStore, GradientPreset, ImageAlignment, MockupPreset, MockupTransform,
    render_background_and_frame,
};
pub use models::{
    AnnotateColorPaletteStore, AnnotateColorRole, AnnotateEmojiCatalog, AnnotationCreationContext,
    AnnotationFactory, AnnotationItem, AnnotationKind, AnnotationProperties, ArrowBendDirection,
    ArrowEndpointStyle, ArrowGeometry, ArrowStyle, ArrowType, BlurType, EmbeddedImageItem,
    EmojiEntry, LineDashStyle, MagnifierGeometry, MagnifierShape, MagnifierStyle, MeasureGeometry,
    MeasureKind, StampAnnotation, StampContent, StampImage, StampSticker, StampStickerShape,
    TextStyle, TranslatedTextBlock, TranslationCoverStyle, TranslationTextAlignment,
    WatermarkStyle,
};
pub use renderer::{AnnotateExporter, AnnotateRenderSnapshot, AnnotationRenderer, EditorMode};
pub use session_store::{
    ANNOTATION_SESSION_SCHEMA_VERSION, AnnotationSessionData, AnnotationSessionStore,
    PersistedAnnotationItem, PersistedAnnotationSession, PersistedCombineSession,
    PersistedFileSignature,
};
pub use state::{
    ANNOTATION_DUPLICATION_OFFSET, AnnotateAutoTranslateLayout, AnnotateCutOutTransform,
    AnnotateImageRotation, AnnotateSensitiveRedactionService, AnnotateState,
    AnnotateTextSnapSegment, AnnotateTextSnapping, AnnotateTranslationStyleSampler,
    AnnotationArrangeAction, CombineDropEdge, CombineDropResolver, CombineDropResult,
    CombineImagesLayout, CombineSnapResult, CombineSnapping, CropContentAnalyzer,
    CropEdgeCandidate, CropEdgeProfile, CutOutMode, CutOutOrientation, ImageFlipAxis,
    ImageRotationDirection, ImageTransformSnapshot, SensitiveRedactionReport,
    TranslationSampledStyle, UndoEntry,
};
