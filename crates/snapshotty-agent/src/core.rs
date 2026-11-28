use std::collections::{BTreeSet, HashMap};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, RgbaImage};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use snapshotty_config::{AnnotatePreferences, CustomOcrModel};
use snapshotty_proto::{
    AGENT_SESSION_ENV_KEY, AgentCallParams, AgentCallResult, AgentImage, AgentToolDescriptor,
    AgentToolList, AgentToolsParams, CliError, CliErrorCode,
};
use uuid::Uuid;

// =============================================================================
// 1. AgentSurface
// =============================================================================

/// Editor or workflow surface hosting an AI agent session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentSurface {
    Annotate,
    InlineAnnotate,
    VideoEditor,
    AutomationDescribe,
}

impl AgentSurface {
    pub fn id(self) -> &'static str {
        match self {
            Self::Annotate => "annotate",
            Self::InlineAnnotate => "annotate-inline",
            Self::VideoEditor => "video-editor",
            Self::AutomationDescribe => "automation-describe",
        }
    }

    pub fn allows_agent_canvas_changes(self) -> bool {
        matches!(self, Self::Annotate)
    }

    pub fn default_consent_scope(self) -> ConsentScope {
        match self {
            Self::Annotate | Self::InlineAnnotate => ConsentScope::Annotate,
            Self::VideoEditor => ConsentScope::VideoMedia,
            Self::AutomationDescribe => ConsentScope::Automation,
        }
    }

    pub fn instructions(self) -> &'static str {
        match self {
            Self::Annotate => {
                "You are the annotation agent inside Snapshotty, a screenshot and markup editor.\n\
                 Edit the open image by calling tools.\n\n\
                 Coordinates:\n\
                 - Origin (0, 0) is the top-left of the image; x grows right, y grows down, in image points.\n\
                 - Rectangles are [x, y, width, height]. Points are [x, y].\n\
                 - Text blocks (t1, t2, ...), detected UI regions (e1, e2, ...), and existing annotations (a1, a2, ...) are listed in the scene JSON.\n\n\
                 Rules:\n\
                 - Prefer targeting by id (\"t3\", \"e2\", \"a1\") or {\"text\": \"...\"} over guessing raw coordinates.\n\
                 - When redacting or hiding sensitive data (emails, keys, tokens, passwords, phone numbers, cards, addresses, private URLs), use add_blur on every matching text block.\n\
                 - Keep callouts readable: avoid covering the target; place arrows and labels outside the target pointing in.\n\
                 - Make only the changes the user asked for. Reply in one short sentence summarizing what changed."
            }
            Self::InlineAnnotate => {
                "You are the annotation agent inside Snapshotty's inline capture overlay.\n\
                 Edit the captured region by calling annotation tools.\n\n\
                 Coordinates:\n\
                 - Origin (0, 0) is the top-left of the image; x grows right, y grows down, in image points.\n\
                 - Rectangles are [x, y, width, height]. Points are [x, y].\n\
                 - Text blocks (t1, t2, ...), detected UI regions (e1, e2, ...), and existing annotations (a1, a2, ...) are listed in the scene JSON.\n\n\
                 Rules:\n\
                 - Prefer targeting by id (\"t3\", \"e2\", \"a1\") or {\"text\": \"...\"} over guessing raw coordinates.\n\
                 - Canvas settings are not available in inline capture mode; do NOT call set_canvas.\n\
                 - Keep callouts readable and make only the changes requested. Reply in one short sentence."
            }
            Self::VideoEditor => {
                "You are the video editing agent inside Snapshotty's non-destructive Video Editor.\n\
                 Edit the open recording by calling tools.\n\n\
                 Timeline & Coordinates:\n\
                 - Structural timeline times are in seconds from 0 to duration (accepts numbers like 12.5 or \"0:12.5\").\n\
                 - Zoom centers [x, y] and normalized regions are in [0, 1] x [0, 1] with (0, 0) at top-left and (1, 1) at bottom-right.\n\
                 - Clips (c1, c2, ...), zooms (z1, z2, ...), speed segments (s1, s2, ...), captions (t1, t2, ...), and camera hidden ranges (h1, h2, ...) are listed in the scene JSON.\n\
                 - Multiple cuts shift later timeline positions: cut from latest to earliest or re-check get_timeline after cutting.\n\n\
                 Rules:\n\
                 - Inspect activity, frames, or transcript first when needed before making destructive cuts.\n\
                 - Speed segments cannot overlap.\n\
                 - Make only the changes requested and reply concisely summarizing the edits."
            }
            Self::AutomationDescribe => {
                "You inspect a screenshot for a Snapshotty automation workflow.\n\
                 Follow the user's instruction accurately and concisely.\n\
                 Call write_result with the final plain-text answer only (no surrounding commentary)."
            }
        }
    }

    pub fn tools_mode_note(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => {
                "Call the provided tools to inspect or edit annotations, then reply with a concise summary."
            }
            Self::VideoEditor => {
                "Call the provided tools to inspect or edit the timeline, Studio layers, or captions, then reply concisely."
            }
            Self::AutomationDescribe => {
                "Call write_result({\"text\": \"...\"}) once with the requested output."
            }
        }
    }

    pub fn plan_mode_hint(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => {
                "Use ids from the scene JSON (t1, e1, a1) or {\"text\":\"...\"} targets in ops."
            }
            Self::VideoEditor => {
                "Order cut_range operations from latest timestamp to earliest so earlier timestamps stay valid."
            }
            Self::AutomationDescribe => {
                "Include a single write_result op with {\"text\": \"...\"}."
            }
        }
    }

    pub fn cli_mode_note(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => {
                "Use ONLY the mcp__snapshotty tools exposed by Snapshotty's MCP server. Do not access files or shell commands."
            }
            Self::VideoEditor => {
                "Use ONLY the mcp__snapshotty video editor tools exposed by Snapshotty's MCP server. Do not access files or shell commands."
            }
            Self::AutomationDescribe => {
                "Call mcp__snapshotty__write_result with the requested text. Do not run shell or file tools."
            }
        }
    }

    pub fn snapshot_tool_description(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => {
                "Return the current screenshot image for visual inspection."
            }
            Self::VideoEditor => "Return a preview frame of the video at the current playhead.",
            Self::AutomationDescribe => "Return the captured screenshot image to describe.",
        }
    }

    pub fn image_attached_note(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => "The current screenshot is attached.",
            Self::VideoEditor => {
                "A preview frame at the playhead is attached; call get_frame for other timestamps."
            }
            Self::AutomationDescribe => "The captured image to analyze is attached.",
        }
    }

    pub fn image_on_request_note(self) -> &'static str {
        match self {
            Self::Annotate | Self::InlineAnnotate => {
                "Call get_snapshot if you need to inspect the image pixels directly."
            }
            Self::VideoEditor => "Call get_frame to inspect video frames visually.",
            Self::AutomationDescribe => "Call get_snapshot to inspect the captured image.",
        }
    }
}

// =============================================================================
// 2. AgentToolSpec, AgentToolImage, AgentToolResult, AgentToolbox
// =============================================================================

/// Schema and metadata for a single AI agent tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_json: String,
}

impl AgentToolSpec {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters_json: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters_json: parameters_json.into(),
        }
    }

    pub fn from_schema(
        name: impl Into<String>,
        description: impl Into<String>,
        schema: &serde_json::Value,
    ) -> Self {
        let parameters_json =
            serde_json::to_string(schema).unwrap_or_else(|_| "{\"type\":\"object\"}".to_string());
        Self::new(name, description, parameters_json)
    }

    pub fn to_descriptor(&self) -> AgentToolDescriptor {
        AgentToolDescriptor {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.parameters_json.clone(),
        }
    }
}

/// Base64-encoded image returned by a tool (e.g., `get_snapshot` or `get_frame`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolImage {
    pub mime_type: String,
    pub base64: String,
}

impl AgentToolImage {
    /// Longest pixel dimension allowed for agent snapshot / frame images.
    pub const MAX_LONG_EDGE: u32 = 1568;
    /// Maximum base64 length so serialized frames stay comfortably under `MAX_FRAME_BYTES` (1 MiB).
    pub const MAX_BASE64_BYTES: usize = 900_000;
    /// Default JPEG quality used for agent vision attachments.
    pub const DEFAULT_JPEG_QUALITY: u8 = 78;

    pub fn new(mime_type: impl Into<String>, base64: impl Into<String>) -> Self {
        Self {
            mime_type: mime_type.into(),
            base64: base64.into(),
        }
    }

    pub fn from_jpeg_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        if encoded.len() > Self::MAX_BASE64_BYTES {
            return None;
        }
        Some(Self {
            mime_type: "image/jpeg".to_string(),
            base64: encoded,
        })
    }

    /// Downscales `image` so its longest side is `<= 1568px` and encodes JPEG within the 900 KB base64 budget.
    pub fn encode_rgba_jpeg_bytes(image: &RgbaImage, max_long_edge: u32) -> Option<Vec<u8>> {
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let limit = max_long_edge.clamp(16, Self::MAX_LONG_EDGE);
        let longest = w.max(h);
        let working: std::borrow::Cow<'_, RgbaImage> = if longest > limit {
            let scale = f64::from(limit) / f64::from(longest);
            let nw = ((f64::from(w) * scale).round() as u32).max(1);
            let nh = ((f64::from(h) * scale).round() as u32).max(1);
            std::borrow::Cow::Owned(image::imageops::resize(image, nw, nh, FilterType::Triangle))
        } else {
            std::borrow::Cow::Borrowed(image)
        };

        let rgb = DynamicImage::ImageRgba8(working.into_owned()).to_rgb8();
        for quality in [Self::DEFAULT_JPEG_QUALITY, 65, 50, 35] {
            let mut buf = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
            if encoder.encode_image(&rgb).is_ok() {
                let estimated_b64 = buf.len().div_ceil(3) * 4;
                if estimated_b64 <= Self::MAX_BASE64_BYTES {
                    return Some(buf);
                }
            }
        }
        None
    }

    pub fn from_rgba_jpeg(image: &RgbaImage) -> Option<Self> {
        let jpeg = Self::encode_rgba_jpeg_bytes(image, Self::MAX_LONG_EDGE)?;
        Self::from_jpeg_bytes(&jpeg)
    }

    pub fn to_proto(&self) -> AgentImage {
        AgentImage {
            mime_type: self.mime_type.clone(),
            base64: self.base64.clone(),
        }
    }

    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.base64)
    }
}

impl From<AgentImage> for AgentToolImage {
    fn from(value: AgentImage) -> Self {
        Self {
            mime_type: value.mime_type,
            base64: value.base64,
        }
    }
}

impl From<AgentToolImage> for AgentImage {
    fn from(value: AgentToolImage) -> Self {
        Self {
            mime_type: value.mime_type,
            base64: value.base64,
        }
    }
}

/// Structured result returned from `AgentToolbox::call_tool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    pub text: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<AgentToolImage>,
}

impl AgentToolResult {
    pub fn success(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            image: None,
        }
    }

    pub fn encoded<T: Serialize>(value: &T) -> Self {
        match serde_json::to_string(value) {
            Ok(json) => Self::success(json),
            Err(err) => Self::failure(format!("Failed to encode tool result: {err}")),
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            text: message.into(),
            is_error: true,
            image: None,
        }
    }

    pub fn with_image(mut self, image: Option<AgentToolImage>) -> Self {
        self.image = image;
        self
    }
}

/// Surface-agnostic tool catalog & execution interface exposed to providers and `AgentBridge`.
pub trait AgentToolbox {
    fn tool_specs(&self) -> Vec<AgentToolSpec>;
    fn scene_summary(&self) -> String;
    fn call_tool(&mut self, name: &str, args_json: &str) -> AgentToolResult;

    fn surface(&self) -> AgentSurface {
        AgentSurface::Annotate
    }

    fn is_read_only(&self, name: &str) -> bool {
        matches!(
            name,
            "get_scene"
                | "find_text"
                | "get_snapshot"
                | "get_timeline"
                | "seek"
                | "get_activity"
                | "get_frame"
                | "find_on_screen"
                | "get_transcript"
                | "get_captions"
        )
    }

    fn change_count(&self) -> usize {
        0
    }
}

// =============================================================================
// 3. Conversation Turns, Requests, and Reply Formatting
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTurn {
    pub user_text: String,
    pub assistant_reply: String,
}

impl AgentTurn {
    pub fn new(user_text: impl Into<String>, assistant_reply: impl Into<String>) -> Self {
        Self {
            user_text: user_text.into(),
            assistant_reply: assistant_reply.into(),
        }
    }
}

/// Provider invocation request for a single prompt turn.
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub surface: AgentSurface,
    pub prompt: String,
    pub history: Vec<AgentTurn>,
    pub resume_session_id: Option<String>,
    pub image_jpeg: Option<Vec<u8>>,
    pub sends_image: bool,
    pub timeout: Duration,
}

impl AgentRequest {
    pub fn new(surface: AgentSurface, prompt: impl Into<String>) -> Self {
        Self {
            surface,
            prompt: prompt.into(),
            history: Vec::new(),
            resume_session_id: None,
            image_jpeg: None,
            sends_image: true,
            timeout: Duration::from_secs(90),
        }
    }

    pub fn attached_image(&self) -> Option<AgentToolImage> {
        if !self.sends_image {
            return None;
        }
        let bytes = self.image_jpeg.as_deref()?;
        AgentToolImage::from_jpeg_bytes(bytes)
    }
}

/// Result returned by an `AgentProvider` run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunOutput {
    pub reply: String,
    pub session_id: Option<String>,
}

impl AgentRunOutput {
    pub fn new(reply: impl Into<String>, session_id: Option<String>) -> Self {
        Self {
            reply: reply.into(),
            session_id,
        }
    }
}

/// Normalizes assistant replies for full chat bubbles (`<= 2000` chars) and compact status bars (`<= 160` chars).
pub struct AgentReplyFormatter;

impl AgentReplyFormatter {
    pub const MAX_FULL_CHARS: usize = 2000;
    pub const MAX_ONE_LINE_CHARS: usize = 160;

    pub fn full(raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.chars().count() <= Self::MAX_FULL_CHARS {
            return trimmed.to_string();
        }
        let mut out: String = trimmed.chars().take(Self::MAX_FULL_CHARS - 1).collect();
        out.push('…');
        out
    }

    pub fn one_line(raw: &str) -> String {
        let mut cleaned_parts = Vec::new();
        for line in raw.lines() {
            let mut l = line.trim();
            while let Some(rest) = l.strip_prefix('#') {
                l = rest.trim_start();
            }
            if let Some(rest) = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")) {
                l = rest.trim_start();
            }
            if !l.is_empty() {
                cleaned_parts.push(l);
            }
        }
        let collapsed = cleaned_parts
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if collapsed.chars().count() <= Self::MAX_ONE_LINE_CHARS {
            return collapsed;
        }
        let mut out: String = collapsed
            .chars()
            .take(Self::MAX_ONE_LINE_CHARS - 1)
            .collect();
        out.push('…');
        out
    }
}

// =============================================================================
// 4. AgentBridge (Per-Run 256-bit SNAPSHOTTY_AGENT_SESSION Token & Socket Dispatch)
// =============================================================================

pub const SNAPSHOT_TOOL_NAME: &str = "get_snapshot";

struct ActiveBridgeSession {
    toolbox: Arc<Mutex<dyn AgentToolbox + Send>>,
    surface: AgentSurface,
    snapshot_image: Option<AgentToolImage>,
    allows_tool_images: bool,
    window_id: Option<Uuid>,
    is_active: bool,
}

/// Manages active per-run 256-bit random session tokens (`SNAPSHOTTY_AGENT_SESSION`),
/// routing `agent.tools` and `agent.call` Unix socket requests to the active window's `AgentToolbox`.
#[derive(Clone, Default)]
pub struct AgentBridge {
    sessions: Arc<Mutex<HashMap<String, ActiveBridgeSession>>>,
}

impl std::fmt::Debug for AgentBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.sessions.lock().map_or(0, |s| s.len());
        f.debug_struct("AgentBridge")
            .field("active_sessions", &count)
            .finish()
    }
}

/// RAII guard that automatically expires its `SNAPSHOTTY_AGENT_SESSION` token when dropped.
pub struct AgentBridgeSessionGuard {
    bridge: AgentBridge,
    token: String,
}

impl AgentBridgeSessionGuard {
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn env_pair(&self) -> (&'static str, &str) {
        (AGENT_SESSION_ENV_KEY, &self.token)
    }

    pub fn close(self) {
        self.bridge.close_session(&self.token);
    }
}

impl Drop for AgentBridgeSessionGuard {
    fn drop(&mut self) {
        self.bridge.close_session(&self.token);
    }
}

impl AgentBridge {
    pub const SESSION_ENV_KEY: &'static str = AGENT_SESSION_ENV_KEY;
    pub const NOT_AUTHORIZED_MESSAGE: &'static str = "This Snapshotty AI session has ended";

    pub fn new() -> Self {
        Self::default()
    }

    /// Generates a cryptographically random 256-bit (32-byte) lowercase hex session token.
    pub fn generate_session_token() -> String {
        let mut bytes = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut bytes);
        let mut hex = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    /// Registers a new active session and returns its 256-bit token.
    /// If `window_id` is provided, any prior active session for the same window is immediately expired.
    pub fn register_session(
        &self,
        toolbox: Arc<Mutex<dyn AgentToolbox + Send>>,
        snapshot_image: Option<AgentToolImage>,
        allows_tool_images: bool,
        window_id: Option<Uuid>,
    ) -> String {
        let surface = toolbox
            .lock()
            .map_or(AgentSurface::Annotate, |tb| tb.surface());
        let token = Self::generate_session_token();
        let filtered_snapshot = if allows_tool_images {
            snapshot_image.filter(|img| img.base64.len() <= AgentToolImage::MAX_BASE64_BYTES)
        } else {
            None
        };

        let mut guard = self.sessions.lock().expect("AgentBridge mutex poisoned");
        if let Some(wid) = window_id {
            guard.retain(|_, existing| existing.window_id != Some(wid));
        }
        guard.insert(
            token.clone(),
            ActiveBridgeSession {
                toolbox,
                surface,
                snapshot_image: filtered_snapshot,
                allows_tool_images,
                window_id,
                is_active: true,
            },
        );
        token
    }

    /// Opens a session wrapped in an `AgentBridgeSessionGuard` that expires the token on drop.
    pub fn open_session(
        &self,
        toolbox: Arc<Mutex<dyn AgentToolbox + Send>>,
        snapshot_image: Option<AgentToolImage>,
        allows_tool_images: bool,
        window_id: Option<Uuid>,
    ) -> AgentBridgeSessionGuard {
        let token = self.register_session(toolbox, snapshot_image, allows_tool_images, window_id);
        AgentBridgeSessionGuard {
            bridge: self.clone(),
            token,
        }
    }

    pub fn is_session_active(&self, token: &str) -> bool {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.sessions
            .lock()
            .ok()
            .and_then(|s| s.get(trimmed).map(|entry| entry.is_active))
            .unwrap_or(false)
    }

    /// Immediately invalidates a single session token (run completed or cancelled).
    pub fn close_session(&self, token: &str) -> bool {
        let mut guard = self.sessions.lock().expect("AgentBridge mutex poisoned");
        if let Some(mut removed) = guard.remove(token.trim()) {
            removed.is_active = false;
            true
        } else {
            false
        }
    }

    /// Immediately invalidates all sessions belonging to `window_id` (window closed).
    pub fn close_window_sessions(&self, window_id: Uuid) -> usize {
        let mut guard = self.sessions.lock().expect("AgentBridge mutex poisoned");
        let before = guard.len();
        guard.retain(|_, session| session.window_id != Some(window_id));
        before.saturating_sub(guard.len())
    }

    /// Immediately invalidates all active sessions.
    pub fn close_all_sessions(&self) {
        if let Ok(mut guard) = self.sessions.lock() {
            guard.clear();
        }
    }

    /// Handles `agent.tools` requests for the MCP bridge.
    pub fn handle_tools(&self, params: &AgentToolsParams) -> Result<AgentToolList, CliError> {
        let token = params.session.trim();
        if token.is_empty() {
            return Err(CliError::new(
                CliErrorCode::NotAuthorized,
                Self::NOT_AUTHORIZED_MESSAGE,
            ));
        }

        let (toolbox, surface, has_snapshot, allows_images) = {
            let guard = self.sessions.lock().expect("AgentBridge mutex poisoned");
            let Some(session) = guard.get(token).filter(|s| s.is_active) else {
                return Err(CliError::new(
                    CliErrorCode::NotAuthorized,
                    Self::NOT_AUTHORIZED_MESSAGE,
                ));
            };
            (
                Arc::clone(&session.toolbox),
                session.surface,
                session.snapshot_image.is_some(),
                session.allows_tool_images,
            )
        };

        let mut descriptors: Vec<AgentToolDescriptor> = {
            let tb = toolbox.lock().map_err(|_| {
                CliError::new(CliErrorCode::Internal, "Agent toolbox lock poisoned")
            })?;
            tb.tool_specs()
                .into_iter()
                .map(|s| s.to_descriptor())
                .collect()
        };

        if allows_images
            && has_snapshot
            && !descriptors.iter().any(|d| d.name == SNAPSHOT_TOOL_NAME)
        {
            descriptors.push(AgentToolDescriptor {
                name: SNAPSHOT_TOOL_NAME.to_string(),
                description: surface.snapshot_tool_description().to_string(),
                input_schema: "{\"type\":\"object\",\"properties\":{}}".to_string(),
            });
        }

        Ok(AgentToolList { tools: descriptors })
    }

    /// Handles `agent.call` requests for the MCP bridge, enforcing `allows_tool_images`.
    pub fn handle_call(&self, params: &AgentCallParams) -> Result<AgentCallResult, CliError> {
        let token = params.session.trim();
        if token.is_empty() {
            return Err(CliError::new(
                CliErrorCode::NotAuthorized,
                Self::NOT_AUTHORIZED_MESSAGE,
            ));
        }

        let (toolbox, snapshot_image, allows_images) = {
            let guard = self.sessions.lock().expect("AgentBridge mutex poisoned");
            let Some(session) = guard.get(token).filter(|s| s.is_active) else {
                return Err(CliError::new(
                    CliErrorCode::NotAuthorized,
                    Self::NOT_AUTHORIZED_MESSAGE,
                ));
            };
            (
                Arc::clone(&session.toolbox),
                session.snapshot_image.clone(),
                session.allows_tool_images,
            )
        };

        if params.name == SNAPSHOT_TOOL_NAME {
            if !allows_images {
                return Ok(AgentCallResult {
                    text: "Sending images to AI is disabled in Snapshotty preferences.".to_string(),
                    is_error: true,
                    image: None,
                });
            }
            return match snapshot_image {
                Some(img) if img.base64.len() <= AgentToolImage::MAX_BASE64_BYTES => {
                    Ok(AgentCallResult {
                        text: "{\"ok\":true}".to_string(),
                        is_error: false,
                        image: Some(img.to_proto()),
                    })
                }
                _ => Ok(AgentCallResult {
                    text: "No snapshot image is available for this session.".to_string(),
                    is_error: true,
                    image: None,
                }),
            };
        }

        let mut tb = toolbox
            .lock()
            .map_err(|_| CliError::new(CliErrorCode::Internal, "Agent toolbox lock poisoned"))?;

        // Re-verify the session was not cancelled or closed while waiting on the toolbox mutex.
        if !self.is_session_active(token) {
            return Err(CliError::new(
                CliErrorCode::NotAuthorized,
                Self::NOT_AUTHORIZED_MESSAGE,
            ));
        }

        let args = if params.arguments.trim().is_empty() {
            "{}"
        } else {
            params.arguments.as_str()
        };
        let result = tb.call_tool(&params.name, args);
        let proto_image = if allows_images {
            result
                .image
                .filter(|img| img.base64.len() <= AgentToolImage::MAX_BASE64_BYTES)
                .map(|img| img.to_proto())
        } else {
            None
        };

        Ok(AgentCallResult {
            text: result.text,
            is_error: result.is_error,
            image: proto_image,
        })
    }

    /// Convenience wire-router for Unix socket servers handling `"agent.tools"` and `"agent.call"`.
    pub fn dispatch_wire_method(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> Option<Result<serde_json::Value, CliError>> {
        match method {
            "agent.tools" => {
                let parsed: AgentToolsParams = match serde_json::from_value(params.clone()) {
                    Ok(p) => p,
                    Err(e) => {
                        return Some(Err(CliError::new(
                            CliErrorCode::InvalidArguments,
                            format!("Invalid agent.tools params: {e}"),
                        )));
                    }
                };
                Some(
                    self.handle_tools(&parsed)
                        .and_then(|res| serde_json::to_value(res).map_err(internal_json_err)),
                )
            }
            "agent.call" => {
                let parsed: AgentCallParams = match serde_json::from_value(params.clone()) {
                    Ok(p) => p,
                    Err(e) => {
                        return Some(Err(CliError::new(
                            CliErrorCode::InvalidArguments,
                            format!("Invalid agent.call params: {e}"),
                        )));
                    }
                };
                Some(
                    self.handle_call(&parsed)
                        .and_then(|res| serde_json::to_value(res).map_err(internal_json_err)),
                )
            }
            _ => None,
        }
    }
}

fn internal_json_err(err: serde_json::Error) -> CliError {
    CliError::new(
        CliErrorCode::Internal,
        format!("Failed to serialize response: {err}"),
    )
}

// =============================================================================
// 5. AgentRemoteConsent (Scoped Remote Provider Consent Tracker)
// =============================================================================

/// Independent remote-data consent scopes (`annotate`, `video-media`, `automation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConsentScope {
    #[serde(rename = "annotate")]
    Annotate,
    #[serde(rename = "video-media")]
    VideoMedia,
    #[serde(rename = "automation")]
    Automation,
}

impl ConsentScope {
    pub const ALL: [Self; 3] = [Self::Annotate, Self::VideoMedia, Self::Automation];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Annotate => "annotate",
            Self::VideoMedia => "video-media",
            Self::Automation => "automation",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "annotate" => Some(Self::Annotate),
            "video-media" | "video_media" | "videomedia" => Some(Self::VideoMedia),
            "automation" => Some(Self::Automation),
            _ => None,
        }
    }
}

/// Identifies a non-local AI destination (`endpoint:<uuid>@<scheme:host:port>` or `cli:<kind>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRemoteDestination {
    pub id: String,
    pub provider_name: String,
    pub location: String,
}

impl AgentRemoteDestination {
    /// Builds a destination descriptor for an OpenAI-compatible endpoint.
    /// Returns `None` for loopback hosts (`localhost`, `127.0.0.1`, `::1`), which stay on-device.
    pub fn for_endpoint(model: &CustomOcrModel) -> Option<Self> {
        let (scheme, host, port) = parse_url_authority(&model.base_url)?;
        if is_loopback_host(&host) {
            return None;
        }
        let port_suffix = port.map_or_else(String::new, |p| format!(":{p}"));
        let id = format!(
            "endpoint:{}@{}:{}{}",
            model.id.to_string().to_ascii_lowercase(),
            scheme,
            host,
            port_suffix
        );
        let provider_name = if model.name.trim().is_empty() {
            model.model_identifier.trim().to_string()
        } else {
            model.name.trim().to_string()
        };
        let location = format!("{host}{port_suffix}");
        Some(Self {
            id,
            provider_name,
            location,
        })
    }

    /// Builds a destination descriptor for an external AI CLI (`claude`, `codex`, `opencode`).
    pub fn for_cli(kind: &str, display_name: &str) -> Self {
        let normalized = kind.trim().to_ascii_lowercase();
        Self {
            id: format!("cli:{normalized}"),
            provider_name: display_name.trim().to_string(),
            location: format!("{normalized} CLI"),
        }
    }

    pub fn scoped_key(&self, scope: ConsentScope) -> String {
        AgentRemoteConsent::scoped_key(&self.id, scope)
    }
}

/// Parses `(scheme, host, optional_port)` from an HTTP(S) URL.
pub fn parse_url_authority(raw_url: &str) -> Option<(String, String, Option<u16>)> {
    let trimmed = raw_url.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.trim().to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);

    if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (ipv6, tail) = after_bracket.split_once(']')?;
        let port = if let Some(port_str) = tail.strip_prefix(':') {
            Some(port_str.parse::<u16>().ok()?)
        } else if tail.is_empty() {
            None
        } else {
            return None;
        };
        return Some((scheme, format!("[{}]", ipv6.to_ascii_lowercase()), port));
    }

    if let Some((h, p)) = host_port.rsplit_once(':')
        && !h.is_empty()
        && p.chars().all(|c| c.is_ascii_digit())
    {
        let port = p.parse::<u16>().ok()?;
        return Some((scheme, h.to_ascii_lowercase(), Some(port)));
    }

    Some((scheme, host_port.to_ascii_lowercase(), None))
}

/// Returns `true` if `host` is a local loopback address (`127.0.0.1`, `localhost`, `[::1]`, `::1`).
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let unbracketed = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(h.as_str());
    unbracketed == "localhost"
        || unbracketed == "::1"
        || unbracketed == "0:0:0:0:0:0:0:1"
        || unbracketed == "127.0.0.1"
        || unbracketed.starts_with("127.")
}

/// User-facing explanation for a first-use remote AI consent prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentPromptCopy {
    pub title: String,
    pub message: String,
}

/// Scoped remote-provider consent tracker (`annotate`, `video-media`, `automation`)
/// keyed by `<destination_id>#<scope>` (e.g. `endpoint:<uuid>@https:api.openai.com#annotate`
/// or `cli:claude#video-media`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRemoteConsent {
    consented_keys: BTreeSet<String>,
}

impl AgentRemoteConsent {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_keys<I, S>(keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let consented_keys = keys
            .into_iter()
            .map(|s| s.into().trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self { consented_keys }
    }

    pub fn from_preferences(prefs: &AnnotatePreferences) -> Self {
        Self::from_keys(prefs.ai_consented_providers.iter().cloned())
    }

    pub fn apply_to_preferences(&self, prefs: &mut AnnotatePreferences) {
        prefs.ai_consented_providers = self.consented_keys.iter().cloned().collect();
    }

    /// Formats `<destination_id>#<scope>`, stripping any pre-existing `#...` suffix on `destination_id`.
    pub fn scoped_key(destination_id: &str, scope: ConsentScope) -> String {
        let base = destination_id
            .trim()
            .split_once('#')
            .map_or_else(|| destination_id.trim(), |(prefix, _)| prefix);
        format!("{base}#{}", scope.as_str())
    }

    pub fn is_consented(&self, destination: &AgentRemoteDestination, scope: ConsentScope) -> bool {
        self.is_id_consented(&destination.id, scope)
    }

    pub fn is_id_consented(&self, destination_id: &str, scope: ConsentScope) -> bool {
        let key = Self::scoped_key(destination_id, scope);
        if self.consented_keys.contains(&key) {
            return true;
        }
        // Backward compatibility with imported unscoped keys: unscoped entries only ever covered Annotate.
        if scope == ConsentScope::Annotate {
            let base = destination_id
                .trim()
                .split_once('#')
                .map_or_else(|| destination_id.trim(), |(prefix, _)| prefix);
            return self.consented_keys.contains(base);
        }
        false
    }

    pub fn grant(&mut self, destination: &AgentRemoteDestination, scope: ConsentScope) -> String {
        self.grant_id(&destination.id, scope)
    }

    pub fn grant_id(&mut self, destination_id: &str, scope: ConsentScope) -> String {
        let key = Self::scoped_key(destination_id, scope);
        self.consented_keys.insert(key.clone());
        key
    }

    pub fn revoke(&mut self, destination: &AgentRemoteDestination, scope: ConsentScope) -> bool {
        self.revoke_id(&destination.id, scope)
    }

    pub fn revoke_id(&mut self, destination_id: &str, scope: ConsentScope) -> bool {
        let key = Self::scoped_key(destination_id, scope);
        let mut removed = self.consented_keys.remove(&key);
        if scope == ConsentScope::Annotate {
            let base = destination_id
                .trim()
                .split_once('#')
                .map_or_else(|| destination_id.trim(), |(prefix, _)| prefix);
            removed |= self.consented_keys.remove(base);
        }
        removed
    }

    pub fn clear(&mut self) {
        self.consented_keys.clear();
    }

    pub fn keys(&self) -> &BTreeSet<String> {
        &self.consented_keys
    }

    pub fn prompt_copy(
        destination: &AgentRemoteDestination,
        scope: ConsentScope,
        sends_images: bool,
    ) -> ConsentPromptCopy {
        match scope {
            ConsentScope::Annotate => {
                let payload_desc = if sends_images {
                    "the open screenshot, detected OCR text layout, and your prompt"
                } else {
                    "detected OCR text layout, annotation coordinates, and your prompt (without image pixels)"
                };
                ConsentPromptCopy {
                    title: format!("Send screenshot data to {}?", destination.provider_name),
                    message: format!(
                        "Snapshotty will send {payload_desc} to {} ({}).",
                        destination.provider_name, destination.location
                    ),
                }
            }
            ConsentScope::VideoMedia => {
                let payload_desc = if sends_images {
                    "timeline metadata, speech transcripts, video frames, and your prompt"
                } else {
                    "timeline metadata, speech transcripts, OCR text, and your prompt (without video frames)"
                };
                ConsentPromptCopy {
                    title: format!("Send recording data to {}?", destination.provider_name),
                    message: format!(
                        "Snapshotty will send {payload_desc} to {} ({}).",
                        destination.provider_name, destination.location
                    ),
                }
            }
            ConsentScope::Automation => ConsentPromptCopy {
                title: format!(
                    "Allow automations to send captures to {}?",
                    destination.provider_name
                ),
                message: format!(
                    "Snapshotty automations with AI Describe will send captured images and prompts to {} ({}).",
                    destination.provider_name, destination.location
                ),
            },
        }
    }
}

/// Unused-import guard helper for JPEG cursor decode checks in tests.
#[allow(dead_code)]
fn _decode_jpeg_dimensions(jpeg: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::with_format(Cursor::new(jpeg), image::ImageFormat::Jpeg);
    reader.into_dimensions().ok()
}
