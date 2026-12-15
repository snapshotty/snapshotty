use thiserror::Error;

/// Unified error type for `snapshotty-media` operations.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("image conversion failed: {0}")]
    ImageConversion(String),

    #[error("no text found in image")]
    NoTextFound,

    #[error("OCR recognition failed: {0}")]
    OcrRecognitionFailed(String),

    #[error("no foreground subject detected")]
    NoSubjectDetected,

    #[error("foreground cutout failed: {0}")]
    CutoutFailed(String),

    #[error("invalid endpoint base URL")]
    InvalidBaseUrl,

    #[error("remote service unauthorized (401/403)")]
    Unauthorized,

    #[error("remote HTTP error {status}: {body}")]
    HttpStatus { status: u16, body: String },

    #[error("invalid remote response: {0}")]
    InvalidResponse(String),

    #[error("remote endpoint unreachable: {0}")]
    Unreachable(String),

    #[error("custom model {0} was not found")]
    CustomModelNotFound(String),

    #[error("translation failed: {0}")]
    TranslationFailed(String),

    #[error(
        "the built-in translator found no local engine (argos-translate, translate-shell or \
         LibreTranslate); using the public translation service needs your consent"
    )]
    PublicTranslationNotAllowed,

    #[error("unsupported image format: {0}")]
    UnsupportedFormat(String),

    #[error("image encoding failed: {0}")]
    EncodingFailed(String),

    #[error("GIF conversion failed: {0}")]
    GifConversionFailed(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type MediaResult<T> = std::result::Result<T, MediaError>;
