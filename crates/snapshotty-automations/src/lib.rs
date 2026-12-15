//! Snapshotty Automations Engine (`Trigger -> Source -> Steps`), Store, Keyed TOML & Recipes,
//! Chain Validator, Trust & Secrets, Process-Group Script Runner, Canvas Graph, and M7 Event Triggers.

pub mod canvas_and_events;
pub mod models;
pub mod store_and_toml;
pub mod validator_and_trust;
pub mod variables_and_runner;

pub use canvas_and_events::{
    AutomationCanvasGraph, AutomationCanvasLink, AutomationCanvasNodeId,
    AutomationClipboardReading, AutomationClipboardWatcher, AutomationEventDispatcher,
    AutomationEventJob, AutomationEventLimits, AutomationEventMonitor, AutomationFileOriginTracker,
    AutomationFolderWatcher, AutomationFolderWatcherTiming,
};
pub use models::{
    AfterCaptureAction, Automation, AutomationAiAnnotateConfig, AutomationAiProvider,
    AutomationAskChoice, AutomationAskConfig, AutomationCanvasLayout, AutomationCanvasPoint,
    AutomationCanvasPresetConfig, AutomationCaptureEventKind, AutomationCaptureMode,
    AutomationCaptureSpec, AutomationComparison, AutomationConditionConfig,
    AutomationConditionMatch, AutomationConditionOtherwise, AutomationConflictPolicy,
    AutomationConvertConfig, AutomationDimension, AutomationFailurePolicy, AutomationFileKind,
    AutomationFolderRef, AutomationGifConfig, AutomationHttpMethod, AutomationInvocation,
    AutomationKeyValue, AutomationLinkFormat, AutomationLinkStyle, AutomationLinkTemplate,
    AutomationOcrConfig, AutomationOpenInAppConfig, AutomationPayloadKind, AutomationPredicate,
    AutomationPreset, AutomationRecipePersona, AutomationRecordingOutput, AutomationRedactCategory,
    AutomationRedactConfig, AutomationRedactStyle, AutomationRef, AutomationResizeConfig,
    AutomationResizeMode, AutomationRunAutomationConfig, AutomationRunDesktopActionConfig,
    AutomationRunScriptConfig, AutomationRunShortcutConfig, AutomationSaveToFolderConfig,
    AutomationScriptOutput, AutomationScriptShell, AutomationShareService,
    AutomationShareSheetConfig, AutomationShortcutInput, AutomationShortcutOutput,
    AutomationSource, AutomationStep, AutomationStepAction, AutomationStepContent,
    AutomationStepKind, AutomationSystemDefault, AutomationTextTemplate, AutomationTranslateConfig,
    AutomationTrigger, AutomationTriggerSlot, AutomationUploadConfig, AutomationUploadDestination,
    AutomationWebhookBodyKind, AutomationWebhookConfig, OptimizeImageFormat, OptimizeSettings,
};
pub use store_and_toml::{
    AutomationFolderAccessStore, AutomationImportCandidate, AutomationImportOrigin,
    AutomationImportRequest, AutomationLaunchRejection, AutomationRecipe, AutomationRecipeCodec,
    AutomationRecipeError, AutomationSecretEntry, AutomationSecretError, AutomationSecretStore,
    AutomationStore, AutomationTomlCodec, AutomationTomlParseResult,
};
pub use validator_and_trust::{
    AutomationChainIssue, AutomationChainIssueReason, AutomationChainValidator,
    AutomationControlLimits, AutomationMissingField, AutomationReviewSubject, AutomationTrust,
    AutomationTrustTier, AutomationValidationChecks, AutomationWebhookPolicy, step_accepts,
    step_produces,
};
pub use variables_and_runner::{
    AutomationAppSnapshot, AutomationCaptureStarter, AutomationConditionEvaluator,
    AutomationDelivery, AutomationEscape, AutomationFile, AutomationFormEncoding,
    AutomationHttpRequest, AutomationHttpResponse, AutomationImageTransformResult,
    AutomationImageTransforms, AutomationInput, AutomationJsonPath, AutomationLaunchOutcome,
    AutomationLaunchStart, AutomationLauncher, AutomationMultipartBody,
    AutomationNotificationContext, AutomationNotificationOutcome, AutomationPayload,
    AutomationPickerChoice, AutomationPickerChoiceValue, AutomationRedactionRegion,
    AutomationRunContext, AutomationRunEnvironment, AutomationRunLog, AutomationRunOutcome,
    AutomationRunRecord, AutomationRunReport, AutomationRunResult, AutomationRunState,
    AutomationRunUpdate, AutomationRunner, AutomationScriptInvocation, AutomationShareItem,
    AutomationStepError, AutomationStepRecord, AutomationStepStatus, AutomationUploadFailure,
    AutomationVariables, PendingAutomationLaunch, PostCaptureActionHandler,
    PostCaptureParityReport, PostCaptureRouting, ProcessOutcome, ProcessRequest, ProcessRunner,
};
