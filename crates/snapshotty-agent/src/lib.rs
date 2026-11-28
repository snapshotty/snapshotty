//! Snapshotty AI Agent subsystem: Annotate (17 tools), Video Editor (31 tools + Quick Actions),
//! Automation AI Describe (`write_result`), OpenAI-compatible endpoints (tools + plan-mode JSON
//! fallback + capability probe), Linux on-device Ollama, external CLI MCP adapters (`claude`,
//! `codex`, `opencode`), per-run `SNAPSHOTTY_AGENT_SESSION` socket bridge, and scoped remote consent.

pub mod annotate_toolbox;
pub mod core;
pub mod describe;
pub mod providers;
pub mod video_toolbox;

pub use annotate_toolbox::{
    AnnotateAgentColor, AnnotateAgentImageAnalysis, AnnotateAgentScene, AnnotateAgentTarget,
    AnnotateAgentTextMatcher, AnnotateAgentToolCatalog, AnnotateAgentToolName,
    AnnotateAgentToolbox, AnnotateSceneAnnotationEntry, AnnotateSceneCanvas,
    AnnotateSceneElementEntry, AnnotateSceneTextEntry, DetectedUiElement,
};
pub use core::{
    AgentBridge, AgentBridgeSessionGuard, AgentRemoteConsent, AgentRemoteDestination,
    AgentReplyFormatter, AgentRequest, AgentRunOutput, AgentSurface, AgentToolImage,
    AgentToolResult, AgentToolSpec, AgentToolbox, AgentTurn, ConsentPromptCopy, ConsentScope,
    SNAPSHOT_TOOL_NAME, is_loopback_host, parse_url_authority,
};
pub use describe::{
    AiDescribeError, AiDescribeRunner, AutomationDescribeToolbox, WRITE_RESULT_TOOL_NAME,
};
pub use providers::{
    AgentCliAdapter, AgentCliDetector, AgentCliEventParser, AgentCliKind, AgentCliProvider,
    AgentProvider, AgentProviderError, AgentProviderResolver, AgentProviderSelection,
    CliInvocation, CliInvocationParams, CliStreamEvent, DetectedCli, EndpointCapabilities,
    EndpointCapabilityProbe, EndpointCapabilityStore, EndpointProbeResult, LocalOllamaProvider,
    MockAgentProvider, MockScriptTurn, OpenAiEndpointProvider, ParsedAgentPlan, PlannedOp,
    execute_cli_invocation, make_endpoint_model, parse_agent_plan, resolve_chat_completions_url,
    terminate_process_group,
};
pub use video_toolbox::{
    AudioActivity, CaptionTranslatorHook, ClickCluster, FrameExtractorHook, FrameOcrHook,
    MotionStretch, QuickActionResult, ScreenTextHit, StepExecutedCallback,
    VideoEditorAgentAnalyzer, VideoEditorAgentStep, VideoEditorAgentStepDescriber,
    VideoEditorAgentTime, VideoEditorAgentToolCatalog, VideoEditorAgentToolName,
    VideoEditorAgentToolbox, VideoEditorQuickAction, run_video_quick_action,
};
