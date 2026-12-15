use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use snapshotty_config::{AnnotatePreferences, CustomOcrModel};
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::AGENT_SESSION_ENV_KEY;
use uuid::Uuid;

use crate::core::{
    AgentBridge, AgentRemoteDestination, AgentReplyFormatter, AgentRequest, AgentRunOutput,
    AgentSurface, AgentToolImage, AgentToolSpec, AgentToolbox, AgentTurn, SNAPSHOT_TOOL_NAME,
    is_loopback_host, parse_url_authority,
};

// =============================================================================
// 1. Provider Selection, CLI Kinds & Errors
// =============================================================================

/// Supported external AI coding CLI adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentCliKind {
    Claude,
    Codex,
    OpenCode,
}

impl AgentCliKind {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::OpenCode];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    pub fn binary_name(self) -> &'static str {
        self.as_str()
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn supported_efforts(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["low", "medium", "high", "max"],
            Self::Codex => &["minimal", "low", "medium", "high", "xhigh"],
            Self::OpenCode => &["low", "medium", "high"],
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "opencode" | "open-code" => Some(Self::OpenCode),
            _ => None,
        }
    }
}

/// Persisted user selection for the AI agent backend.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum AgentProviderSelection {
    #[default]
    Automatic,
    LocalOnDevice,
    Endpoint(Uuid),
    Cli(AgentCliKind),
    Mock,
}

impl AgentProviderSelection {
    pub fn from_persisted(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("automatic") {
            return Self::Automatic;
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "local" | "ondevice" | "on-device" | "ollama" | "foundationmodels"
        ) {
            return Self::LocalOnDevice;
        }
        if lower == "mock" {
            return Self::Mock;
        }
        if let Some(rest) = trimmed
            .strip_prefix("endpoint:")
            .or_else(|| trimmed.strip_prefix("custom:"))
            && let Ok(id) = Uuid::parse_str(rest.trim())
        {
            return Self::Endpoint(id);
        }
        if let Some(rest) = lower.strip_prefix("cli:")
            && let Some(kind) = AgentCliKind::parse(rest)
        {
            return Self::Cli(kind);
        }
        Self::Automatic
    }

    pub fn persisted_value(&self) -> String {
        match self {
            Self::Automatic => "automatic".to_string(),
            Self::LocalOnDevice => "local".to_string(),
            Self::Endpoint(id) => format!("endpoint:{id}"),
            Self::Cli(kind) => format!("cli:{}", kind.as_str()),
            Self::Mock => "mock".to_string(),
        }
    }
}

/// Errors emitted while resolving or running an `AgentProvider`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentProviderError {
    #[error(
        "No AI provider is configured. Set up a local Ollama model, an OpenAI-compatible endpoint, or a CLI in Preferences."
    )]
    NotConfigured,
    #[error("{0}")]
    NeedsSetup(String),
    #[error("{0}")]
    Failed(String),
    #[error("The AI agent run was cancelled.")]
    Cancelled,
}

/// Common execution trait implemented by all Snapshotty AI agent backends.
pub trait AgentProvider: Send + Sync {
    fn display_name(&self) -> String;
    fn remote_destination(&self) -> Option<AgentRemoteDestination>;

    fn supports_vision(&self) -> bool {
        true
    }

    fn run(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
    ) -> Result<AgentRunOutput, AgentProviderError>;
}

// =============================================================================
// 2. Endpoint Capability Cache & Probe
// =============================================================================

/// Learned runtime capabilities for an OpenAI-compatible model endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointCapabilities {
    pub fingerprint: String,
    pub supports_tools: Option<bool>,
    pub supports_vision: Option<bool>,
}

impl EndpointCapabilities {
    pub fn fingerprint_for(base_url: &str, model_identifier: &str) -> String {
        format!("{}|{}", base_url.trim(), model_identifier.trim())
    }

    pub fn unknown(base_url: &str, model_identifier: &str) -> Self {
        Self {
            fingerprint: Self::fingerprint_for(base_url, model_identifier),
            supports_tools: None,
            supports_vision: None,
        }
    }
}

/// Thread-safe capability store keyed by endpoint UUID and invalidated on `base_url|model` changes.
#[derive(Clone, Default)]
pub struct EndpointCapabilityStore {
    entries: Arc<Mutex<HashMap<Uuid, EndpointCapabilities>>>,
    persistence_path: Option<PathBuf>,
}

impl std::fmt::Debug for EndpointCapabilityStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointCapabilityStore")
            .field("persistence_path", &self.persistence_path)
            .finish()
    }
}

impl EndpointCapabilityStore {
    pub fn new_in_memory() -> Self {
        Self::default()
    }

    pub fn with_file(path: PathBuf) -> Self {
        let mut loaded = HashMap::new();
        if let Ok(bytes) = fs::read(&path)
            && let Ok(map) = serde_json::from_slice::<HashMap<Uuid, EndpointCapabilities>>(&bytes)
        {
            loaded = map;
        }
        Self {
            entries: Arc::new(Mutex::new(loaded)),
            persistence_path: Some(path),
        }
    }

    pub fn for_paths(paths: &SnapshottyPaths) -> Self {
        Self::with_file(paths.data_dir.join("agent-endpoint-capabilities.json"))
    }

    pub fn get(&self, model: &CustomOcrModel) -> EndpointCapabilities {
        let expected_fp =
            EndpointCapabilities::fingerprint_for(&model.base_url, &model.model_identifier);
        let mut guard = self
            .entries
            .lock()
            .expect("capability store mutex poisoned");
        if let Some(existing) = guard.get(&model.id) {
            if existing.fingerprint == expected_fp {
                return existing.clone();
            }
            guard.remove(&model.id);
        }
        EndpointCapabilities::unknown(&model.base_url, &model.model_identifier)
    }

    pub fn update(
        &self,
        model: &CustomOcrModel,
        supports_tools: Option<bool>,
        supports_vision: Option<bool>,
    ) -> EndpointCapabilities {
        let fp = EndpointCapabilities::fingerprint_for(&model.base_url, &model.model_identifier);
        let mut guard = self
            .entries
            .lock()
            .expect("capability store mutex poisoned");
        let entry = guard
            .entry(model.id)
            .or_insert_with(|| EndpointCapabilities {
                fingerprint: fp.clone(),
                supports_tools: None,
                supports_vision: None,
            });
        if entry.fingerprint != fp {
            *entry = EndpointCapabilities {
                fingerprint: fp,
                supports_tools: None,
                supports_vision: None,
            };
        }
        if let Some(t) = supports_tools {
            entry.supports_tools = Some(t);
        }
        if let Some(v) = supports_vision {
            entry.supports_vision = Some(v);
        }
        let snapshot = entry.clone();
        if let Some(ref path) = self.persistence_path {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_vec_pretty(&*guard) {
                let _ = fs::write(path, json);
            }
        }
        snapshot
    }
}

/// Resolves an OpenAI-compatible base URL into its `/chat/completions` endpoint URL.
pub fn resolve_chat_completions_url(base_url: &str) -> Option<String> {
    let _ = parse_url_authority(base_url)?;
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        Some(trimmed.to_string())
    } else if trimmed.ends_with("/v1") {
        Some(format!("{trimmed}/chat/completions"))
    } else {
        Some(format!("{trimmed}/v1/chat/completions"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpCompletionError {
    status: Option<u16>,
    body: String,
    message: String,
}

impl HttpCompletionError {
    fn combined_lower(&self) -> String {
        format!("{} {}", self.message, self.body).to_ascii_lowercase()
    }

    fn is_tools_unsupported(&self) -> bool {
        let Some(code) = self.status else {
            return false;
        };
        if !matches!(code, 400 | 404 | 415 | 422 | 500 | 501) {
            return false;
        }
        let lower = self.combined_lower();
        let mentions_tools = [
            "tool",
            "tools",
            "tool_choice",
            "tool_calls",
            "function call",
            "function_call",
            "functions",
        ]
        .iter()
        .any(|kw| lower.contains(kw));
        let mentions_refusal = [
            "not support",
            "unsupported",
            "does not support",
            "unknown",
            "unrecognized",
            "invalid",
            "not implemented",
            "not allowed",
            "disabled",
            "unexpected",
            "extra inputs",
            "no tool",
        ]
        .iter()
        .any(|kw| lower.contains(kw));
        mentions_tools && mentions_refusal
    }

    fn is_vision_unsupported(&self) -> bool {
        let Some(code) = self.status else {
            return false;
        };
        if !matches!(code, 400 | 404 | 415 | 422 | 500 | 501) {
            return false;
        }
        let lower = self.combined_lower();
        [
            "image_url",
            "vision",
            "multimodal",
            "image input",
            "does not support image",
            "images are not supported",
            "content must be a string",
            "expected string",
        ]
        .iter()
        .any(|kw| lower.contains(kw))
    }

    fn is_temperature_unsupported(&self) -> bool {
        let Some(code) = self.status else {
            return false;
        };
        if !matches!(code, 400 | 422) {
            return false;
        }
        let lower = self.combined_lower();
        lower.contains("temperature")
            && ["unsupported", "not support", "only the default", "invalid"]
                .iter()
                .any(|kw| lower.contains(kw))
    }
}

/// Convenience constructor for an OpenAI-compatible `CustomOcrModel` endpoint record.
pub fn make_endpoint_model(
    id: Uuid,
    name: impl Into<String>,
    base_url: impl Into<String>,
    model_identifier: impl Into<String>,
) -> CustomOcrModel {
    let now = chrono::Utc::now();
    CustomOcrModel {
        id,
        name: name.into(),
        base_url: base_url.into(),
        model_identifier: model_identifier.into(),
        prompt: None,
        has_api_key: false,
        created_at: now,
        updated_at: now,
    }
}

fn post_json_http(
    url: &str,
    api_key: Option<&str>,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, HttpCompletionError> {
    let agent = snapshotty_core::http::agent_builder()
        .timeout(timeout.max(Duration::from_secs(1)))
        .build();
    let payload_str = serde_json::to_string(body).map_err(|e| HttpCompletionError {
        status: None,
        body: String::new(),
        message: format!("Failed to encode request JSON: {e}"),
    })?;

    let mut req = agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.set("Authorization", &format!("Bearer {key}"));
    }

    let (status, raw_body) = match req.send_string(&payload_str) {
        Ok(resp) => {
            let st = resp.status();
            let mut s = String::new();
            let _ = resp
                .into_reader()
                .take(4 * 1024 * 1024)
                .read_to_string(&mut s);
            (st, s)
        }
        Err(ureq::Error::Status(st, resp)) => {
            let mut s = String::new();
            let _ = resp
                .into_reader()
                .take(4 * 1024 * 1024)
                .read_to_string(&mut s);
            (st, s)
        }
        Err(ureq::Error::Transport(err)) => {
            return Err(HttpCompletionError {
                status: None,
                body: String::new(),
                message: format!("HTTP request to {url} failed: {err}"),
            });
        }
    };

    if !(200..300).contains(&status) {
        let extracted = serde_json::from_str::<serde_json::Value>(&raw_body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| {
                        e.get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| e.as_str())
                    })
                    .or_else(|| v.get("message").and_then(|m| m.as_str()))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| {
                let snippet: String = raw_body.trim().chars().take(240).collect();
                if snippet.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("HTTP {status}: {snippet}")
                }
            });
        return Err(HttpCompletionError {
            status: Some(status),
            body: raw_body,
            message: extracted,
        });
    }

    serde_json::from_str::<serde_json::Value>(&raw_body).map_err(|e| HttpCompletionError {
        status: Some(status),
        body: raw_body,
        message: format!("Invalid JSON response from {url}: {e}"),
    })
}

/// Result of probing an OpenAI-compatible endpoint's `tools` and `vision` support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndpointProbeResult {
    /// `Some(true)` if `ping` tool was called, `Some(false)` if rejected, `None` if model replied with text only.
    pub supports_tools: Option<bool>,
    pub supports_vision: bool,
}

/// Active capability prober (`ping` 1-tool test + 16x16 solid red PNG vision test).
pub struct EndpointCapabilityProbe;

impl EndpointCapabilityProbe {
    /// Builds a deterministic 16x16 solid red PNG (`data:image/png;base64,...`) for vision probing.
    pub fn red_16x16_png_data_url() -> String {
        let img = RgbaImage::from_pixel(16, 16, Rgba([230, 26, 26, 255]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("16x16 PNG encode");
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        format!("data:image/png;base64,{b64}")
    }

    pub fn probe_endpoint(
        model: &CustomOcrModel,
        api_key: Option<&str>,
        store: Option<&EndpointCapabilityStore>,
        timeout: Duration,
    ) -> Result<EndpointProbeResult, AgentProviderError> {
        let url = resolve_chat_completions_url(&model.base_url).ok_or_else(|| {
            AgentProviderError::NeedsSetup("Invalid endpoint base URL.".to_string())
        })?;
        let model_id = model.model_identifier.trim();
        if model_id.is_empty() {
            return Err(AgentProviderError::NeedsSetup(
                "Model identifier cannot be empty.".to_string(),
            ));
        }

        // 1. Probe tools with 1-tool `ping`
        let tools_body = serde_json::json!({
            "model": model_id,
            "messages": [
                {
                    "role": "user",
                    "content": "Call the ping tool once, or reply ok."
                }
            ],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "ping",
                        "description": "Connectivity check tool.",
                        "parameters": {
                            "type": "object",
                            "properties": {}
                        }
                    }
                }
            ],
            "tool_choice": "auto",
            "max_tokens": 64
        });

        let supports_tools = match post_json_http(&url, api_key, &tools_body, timeout) {
            Ok(resp) => {
                let has_tool_calls = resp
                    .get("choices")
                    .and_then(|c| c.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|c| c.get("message"))
                    .and_then(|m| m.get("tool_calls"))
                    .and_then(|tc| tc.as_array())
                    .is_some_and(|arr| !arr.is_empty());
                if has_tool_calls { Some(true) } else { None }
            }
            Err(err) if err.is_tools_unsupported() => Some(false),
            Err(err) => return Err(AgentProviderError::Failed(err.message)),
        };

        // 2. Probe vision with 16x16 solid red PNG
        let data_url = Self::red_16x16_png_data_url();
        let vision_body = serde_json::json!({
            "model": model_id,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": "What color is this image? Answer with one word."
                        },
                        {
                            "type": "image_url",
                            "image_url": { "url": data_url }
                        }
                    ]
                }
            ],
            "max_tokens": 16
        });

        let supports_vision = match post_json_http(&url, api_key, &vision_body, timeout) {
            Ok(_) => true,
            Err(err) if err.is_vision_unsupported() => false,
            Err(err) => {
                // If tools probe already succeeded, treat non-401/403 vision failures as vision=false
                // unless the server itself became unreachable.
                if matches!(err.status, Some(401 | 403)) || err.status.is_none() {
                    return Err(AgentProviderError::Failed(err.message));
                }
                false
            }
        };

        if let Some(cap_store) = store {
            cap_store.update(model, supports_tools, Some(supports_vision));
        }

        Ok(EndpointProbeResult {
            supports_tools,
            supports_vision,
        })
    }
}

// =============================================================================
// 3. OpenAiEndpointProvider (Tools Mode + Automatic JSON Plan-Mode Fallback)
// =============================================================================

const PLAN_FORMAT_REMINDER: &str = "Reply with valid JSON only in this exact shape, with no markdown prose outside the JSON:\n\
{\"ops\": [{\"tool\": \"<tool_name>\", \"args\": {}}], \"reply\": \"<short summary>\"}";

/// A single planned tool call decoded from JSON plan mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannedOp {
    pub tool: String,
    #[serde(default = "empty_json_object")]
    pub args: serde_json::Value,
}

fn empty_json_object() -> serde_json::Value {
    serde_json::Value::Object(serde_json::Map::new())
}

/// Decoded JSON `{"ops":[...],"reply":"..."}` plan emitted by models without `tools` support.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedAgentPlan {
    pub ops: Vec<PlannedOp>,
    pub reply: Option<String>,
}

/// OpenAI-compatible chat-completions agent provider supporting multi-round `tools` calling
/// and automatic fallback to JSON `{"ops":[...],"reply":"..."}` plan mode.
#[derive(Debug, Clone)]
pub struct OpenAiEndpointProvider {
    pub model: CustomOcrModel,
    pub api_key: Option<String>,
    pub capabilities: EndpointCapabilityStore,
    pub max_rounds: usize,
    pub temperature: Option<f64>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl OpenAiEndpointProvider {
    pub const DEFAULT_MAX_ROUNDS: usize = 12;

    pub fn new(
        model: CustomOcrModel,
        api_key: Option<String>,
        capabilities: EndpointCapabilityStore,
    ) -> Self {
        Self {
            model,
            api_key,
            capabilities,
            max_rounds: Self::DEFAULT_MAX_ROUNDS,
            temperature: Some(0.2),
            cancel_flag: None,
        }
    }

    pub fn with_cancel_flag(mut self, cancel_flag: Arc<AtomicBool>) -> Self {
        self.cancel_flag = Some(cancel_flag);
        self
    }

    fn check_cancelled(&self) -> Result<(), AgentProviderError> {
        if self
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Err(AgentProviderError::Cancelled);
        }
        Ok(())
    }

    fn run_tools_mode(
        &self,
        url: &str,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
        mut allow_vision: bool,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let specs = toolbox.tool_specs();
        let tools_json: Vec<serde_json::Value> = specs
            .iter()
            .map(|spec| {
                let schema = serde_json::from_str::<serde_json::Value>(&spec.parameters_json)
                    .unwrap_or_else(|_| serde_json::json!({ "type": "object", "properties": {} }));
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": schema
                    }
                })
            })
            .collect();

        let attached_img = if allow_vision {
            request.attached_image()
        } else {
            None
        };
        let mut sys = format!(
            "{}\n\n{}",
            request.surface.instructions(),
            request.surface.tools_mode_note()
        );
        if attached_img.is_some() {
            sys.push_str("\n\n");
            sys.push_str(request.surface.image_attached_note());
        } else if request.sends_image && allow_vision {
            sys.push_str("\n\n");
            sys.push_str(request.surface.image_on_request_note());
        }

        let mut messages: Vec<serde_json::Value> = Vec::new();
        messages.push(serde_json::json!({
            "role": "system",
            "content": sys
        }));
        append_history_messages(&mut messages, &request.history);

        let user_text = build_scene_user_prompt(&toolbox.scene_summary(), &request.prompt);
        messages.push(build_user_message(&user_text, attached_img.as_ref()));

        let mut sends_temperature = self.temperature.is_some();
        let mut tool_image_msg_indices: Vec<usize> = Vec::new();

        for round in 0..self.max_rounds.max(1) {
            self.check_cancelled()?;

            let resp = loop {
                self.check_cancelled()?;
                let mut body = serde_json::json!({
                    "model": self.model.model_identifier.trim(),
                    "messages": messages,
                    "tools": tools_json,
                    "tool_choice": "auto"
                });
                if sends_temperature && let Some(temp) = self.temperature {
                    body["temperature"] = serde_json::json!(temp);
                }

                match post_json_http(url, self.api_key.as_deref(), &body, request.timeout) {
                    Ok(v) => break v,
                    Err(err) => {
                        if allow_vision
                            && messages_contain_images(&messages)
                            && err.is_vision_unsupported()
                        {
                            allow_vision = false;
                            self.capabilities.update(&self.model, None, Some(false));
                            strip_images_from_messages(&mut messages);
                            continue;
                        }
                        if sends_temperature && err.is_temperature_unsupported() {
                            sends_temperature = false;
                            continue;
                        }
                        if round == 0 && toolbox.change_count() == 0 && err.is_tools_unsupported() {
                            self.capabilities.update(&self.model, Some(false), None);
                            return self.run_plan_mode(url, request, toolbox, allow_vision);
                        }
                        return Err(AgentProviderError::Failed(err.message));
                    }
                }
            };

            let Some(choice_msg) = resp
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("message"))
            else {
                return Err(AgentProviderError::Failed(
                    "Model response did not contain choices[0].message.".to_string(),
                ));
            };

            let tool_calls = choice_msg
                .get("tool_calls")
                .and_then(|tc| tc.as_array())
                .cloned()
                .unwrap_or_default();

            if !tool_calls.is_empty() {
                self.capabilities.update(&self.model, Some(true), None);
                messages.push(choice_msg.clone());

                for (idx, tc) in tool_calls.iter().enumerate() {
                    self.check_cancelled()?;
                    let call_id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{round}_{idx}"));
                    let fn_obj = tc.get("function");
                    let name = fn_obj
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or("");
                    let args_str = match fn_obj.and_then(|f| f.get("arguments")) {
                        Some(serde_json::Value::String(s)) => {
                            if s.trim().is_empty() {
                                "{}".to_string()
                            } else {
                                s.clone()
                            }
                        }
                        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                        None => "{}".to_string(),
                    };

                    let result = if name == SNAPSHOT_TOOL_NAME {
                        match request.attached_image() {
                            Some(img) if allow_vision => {
                                crate::core::AgentToolResult::success("{\"ok\":true}")
                                    .with_image(Some(img))
                            }
                            _ => crate::core::AgentToolResult::failure(
                                "Snapshot image is not available.",
                            ),
                        }
                    } else {
                        toolbox.call_tool(name, &args_str)
                    };

                    messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": result.text
                    }));

                    if allow_vision
                        && request.sends_image
                        && let Some(img) = result.image
                    {
                        let img_msg_idx = messages.len();
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": [
                                {
                                    "type": "text",
                                    "text": format!("Image returned by {name}:")
                                },
                                {
                                    "type": "image_url",
                                    "image_url": { "url": img.data_url() }
                                }
                            ]
                        }));
                        tool_image_msg_indices.push(img_msg_idx);
                        if tool_image_msg_indices.len() > 2 {
                            let evicted = tool_image_msg_indices.remove(0);
                            if let Some(slot) = messages.get_mut(evicted) {
                                *slot = serde_json::json!({
                                    "role": "user",
                                    "content": "(Earlier tool image omitted from context.)"
                                });
                            }
                        }
                    }
                }
                continue;
            }

            let assistant_text = extract_message_text(choice_msg);
            // If round 0 returned a JSON plan inside content instead of calling tools, execute it!
            if round == 0
                && toolbox.change_count() == 0
                && let Some(plan) = parse_agent_plan(&assistant_text)
                && !plan.ops.is_empty()
            {
                let mut errors = Vec::new();
                for op in &plan.ops {
                    self.check_cancelled()?;
                    let args_json =
                        serde_json::to_string(&op.args).unwrap_or_else(|_| "{}".to_string());
                    let res = toolbox.call_tool(&op.tool, &args_json);
                    if res.is_error {
                        errors.push(format!("{}: {}", op.tool, res.text));
                    }
                }
                let reply = plan
                    .reply
                    .filter(|r| !r.trim().is_empty())
                    .unwrap_or_else(|| {
                        if errors.is_empty() {
                            "Done.".to_string()
                        } else {
                            errors.join("; ")
                        }
                    });
                return Ok(AgentRunOutput::new(AgentReplyFormatter::full(&reply), None));
            }

            let final_reply = if assistant_text.trim().is_empty() {
                if toolbox.change_count() > 0 {
                    "Done.".to_string()
                } else {
                    String::new()
                }
            } else {
                AgentReplyFormatter::full(&assistant_text)
            };
            return Ok(AgentRunOutput::new(final_reply, None));
        }

        Ok(AgentRunOutput::new(
            if toolbox.change_count() > 0 {
                "Completed requested changes."
            } else {
                "Reached maximum tool rounds."
            },
            None,
        ))
    }

    fn run_plan_mode(
        &self,
        url: &str,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
        mut allow_vision: bool,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let specs: Vec<AgentToolSpec> = toolbox
            .tool_specs()
            .into_iter()
            .filter(|s| !toolbox.is_read_only(&s.name))
            .collect();

        let mut catalog_lines = Vec::with_capacity(specs.len());
        for spec in &specs {
            catalog_lines.push(format!(
                "- {}: {} | args schema: {}",
                spec.name, spec.description, spec.parameters_json
            ));
        }

        let attached_img = if allow_vision {
            request.attached_image()
        } else {
            None
        };

        let system_prompt = format!(
            "{}\n\n\
             This endpoint does not use OpenAI function calling. Instead, output a single JSON plan object ONLY (no markdown prose outside JSON):\n\
             {{\"ops\": [{{\"tool\": \"<tool_name>\", \"args\": {{ ... }}}}], \"reply\": \"<short summary>\"}}\n\n\
             {}\n\n\
             Available operations:\n{}",
            request.surface.instructions(),
            request.surface.plan_mode_hint(),
            catalog_lines.join("\n")
        );

        let mut messages: Vec<serde_json::Value> = Vec::new();
        messages.push(serde_json::json!({
            "role": "system",
            "content": system_prompt
        }));
        append_history_messages(&mut messages, &request.history);

        let user_text = build_scene_user_prompt(&toolbox.scene_summary(), &request.prompt);
        messages.push(build_user_message(&user_text, attached_img.as_ref()));

        let mut sends_temperature = self.temperature.is_some();

        let call_plan_completion = |messages: &mut Vec<serde_json::Value>,
                                    allow_vision: &mut bool,
                                    sends_temperature: &mut bool|
         -> Result<String, AgentProviderError> {
            loop {
                self.check_cancelled()?;
                let mut body = serde_json::json!({
                    "model": self.model.model_identifier.trim(),
                    "messages": *messages
                });
                if *sends_temperature && let Some(temp) = self.temperature {
                    body["temperature"] = serde_json::json!(temp);
                }

                match post_json_http(url, self.api_key.as_deref(), &body, request.timeout) {
                    Ok(resp) => {
                        let msg = resp
                            .get("choices")
                            .and_then(|c| c.as_array())
                            .and_then(|arr| arr.first())
                            .and_then(|c| c.get("message"))
                            .ok_or_else(|| {
                                AgentProviderError::Failed(
                                    "Plan response missing choices[0].message.".to_string(),
                                )
                            })?;
                        return Ok(extract_message_text(msg));
                    }
                    Err(err) => {
                        if *allow_vision
                            && messages_contain_images(messages)
                            && err.is_vision_unsupported()
                        {
                            *allow_vision = false;
                            self.capabilities.update(&self.model, None, Some(false));
                            strip_images_from_messages(messages);
                            continue;
                        }
                        if *sends_temperature && err.is_temperature_unsupported() {
                            *sends_temperature = false;
                            continue;
                        }
                        return Err(AgentProviderError::Failed(err.message));
                    }
                }
            }
        };

        let mut raw_text =
            call_plan_completion(&mut messages, &mut allow_vision, &mut sends_temperature)?;

        let plan = if let Some(parsed) = parse_agent_plan(&raw_text) {
            parsed
        } else if request.surface == AgentSurface::AutomationDescribe && !raw_text.trim().is_empty()
        {
            return Ok(AgentRunOutput::new(
                AgentReplyFormatter::full(&raw_text),
                None,
            ));
        } else {
            // One format-reminder retry round
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": raw_text
            }));
            messages.push(serde_json::json!({
                "role": "user",
                "content": PLAN_FORMAT_REMINDER
            }));
            raw_text =
                call_plan_completion(&mut messages, &mut allow_vision, &mut sends_temperature)?;
            match parse_agent_plan(&raw_text) {
                Some(parsed) => parsed,
                None => {
                    return Ok(AgentRunOutput::new(
                        AgentReplyFormatter::full(&raw_text),
                        None,
                    ));
                }
            }
        };

        let mut failures = Vec::new();
        for op in &plan.ops {
            self.check_cancelled()?;
            let args_json = serde_json::to_string(&op.args).unwrap_or_else(|_| "{}".to_string());
            let res = toolbox.call_tool(&op.tool, &args_json);
            if res.is_error {
                failures.push(format!("{} failed: {}", op.tool, res.text));
            }
        }

        // One repair round if any planned ops failed
        let mut final_reply = plan.reply.unwrap_or_default();
        if !failures.is_empty() {
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": raw_text
            }));
            messages.push(serde_json::json!({
                "role": "user",
                "content": format!(
                    "Some operations failed:\n{}\n\nUpdated scene JSON:\n{}\n\nOutput a JSON plan with only the remaining corrective ops, or empty ops if nothing else can be done.",
                    failures.join("\n"),
                    toolbox.scene_summary()
                )
            }));
            if let Ok(repair_text) =
                call_plan_completion(&mut messages, &mut allow_vision, &mut sends_temperature)
                && let Some(repair_plan) = parse_agent_plan(&repair_text)
            {
                failures.clear();
                for op in &repair_plan.ops {
                    self.check_cancelled()?;
                    let args_json =
                        serde_json::to_string(&op.args).unwrap_or_else(|_| "{}".to_string());
                    let res = toolbox.call_tool(&op.tool, &args_json);
                    if res.is_error {
                        failures.push(format!("{} failed: {}", op.tool, res.text));
                    }
                }
                if let Some(rep) = repair_plan.reply.filter(|r| !r.trim().is_empty()) {
                    final_reply = rep;
                }
            }
        }

        if final_reply.trim().is_empty() {
            final_reply = if !failures.is_empty() {
                failures.join("; ")
            } else if toolbox.change_count() > 0 {
                "Done.".to_string()
            } else {
                "No changes were needed.".to_string()
            };
        }

        Ok(AgentRunOutput::new(
            AgentReplyFormatter::full(&final_reply),
            None,
        ))
    }
}

impl AgentProvider for OpenAiEndpointProvider {
    fn display_name(&self) -> String {
        if self.model.name.trim().is_empty() {
            self.model.model_identifier.trim().to_string()
        } else {
            self.model.name.trim().to_string()
        }
    }

    fn remote_destination(&self) -> Option<AgentRemoteDestination> {
        AgentRemoteDestination::for_endpoint(&self.model)
    }

    fn supports_vision(&self) -> bool {
        self.capabilities.get(&self.model).supports_vision != Some(false)
    }

    fn run(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        self.check_cancelled()?;
        let url = resolve_chat_completions_url(&self.model.base_url)
            .ok_or_else(|| AgentProviderError::NeedsSetup("Invalid endpoint URL.".to_string()))?;
        if self.model.model_identifier.trim().is_empty() {
            return Err(AgentProviderError::NeedsSetup(
                "Endpoint model identifier is empty.".to_string(),
            ));
        }

        let caps = self.capabilities.get(&self.model);
        let allow_vision = request.sends_image && caps.supports_vision != Some(false);

        if caps.supports_tools == Some(false) {
            self.run_plan_mode(&url, request, toolbox, allow_vision)
        } else {
            self.run_tools_mode(&url, request, toolbox, allow_vision)
        }
    }
}

fn append_history_messages(messages: &mut Vec<serde_json::Value>, history: &[AgentTurn]) {
    let start = history.len().saturating_sub(6);
    for turn in &history[start..] {
        if !turn.user_text.trim().is_empty() {
            messages.push(serde_json::json!({
                "role": "user",
                "content": turn.user_text
            }));
        }
        if !turn.assistant_reply.trim().is_empty() {
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": turn.assistant_reply
            }));
        }
    }
}

fn build_scene_user_prompt(scene_json: &str, user_prompt: &str) -> String {
    format!(
        "Scene JSON:\n{scene_json}\n\nUser request:\n{}",
        user_prompt.trim()
    )
}

fn build_user_message(text: &str, image: Option<&AgentToolImage>) -> serde_json::Value {
    if let Some(img) = image {
        serde_json::json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": text
                },
                {
                    "type": "image_url",
                    "image_url": { "url": img.data_url() }
                }
            ]
        })
    } else {
        serde_json::json!({
            "role": "user",
            "content": text
        })
    }
}

fn messages_contain_images(messages: &[serde_json::Value]) -> bool {
    messages.iter().any(|m| {
        m.get("content")
            .and_then(|c| c.as_array())
            .is_some_and(|parts| {
                parts
                    .iter()
                    .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
            })
    })
}

fn strip_images_from_messages(messages: &mut [serde_json::Value]) {
    for msg in messages.iter_mut() {
        let Some(parts) = msg.get("content").and_then(|c| c.as_array()).cloned() else {
            continue;
        };
        let mut texts = Vec::new();
        for p in parts {
            if p.get("type").and_then(|t| t.as_str()) == Some("text")
                && let Some(t) = p.get("text").and_then(|t| t.as_str())
            {
                texts.push(t.to_string());
            }
        }
        msg["content"] = serde_json::Value::String(texts.join("\n"));
    }
}

fn extract_message_text(msg: &serde_json::Value) -> String {
    match msg.get("content") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(|t| t.as_str()) == Some("text") {
                    item.get("text")
                        .and_then(|t| t.as_str())
                        .map(str::to_string)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Extracts and parses a JSON `{"ops":[...],"reply":"..."}` plan even if wrapped in code fences or prose.
pub fn parse_agent_plan(raw: &str) -> Option<ParsedAgentPlan> {
    let slice = extract_json_slice(raw)?;
    let val: serde_json::Value = serde_json::from_str(slice).ok()?;

    if let Some(arr) = val.as_array() {
        let ops: Vec<PlannedOp> =
            serde_json::from_value(serde_json::Value::Array(arr.clone())).ok()?;
        return Some(ParsedAgentPlan { ops, reply: None });
    }

    let obj = val.as_object()?;
    let ops_val = obj.get("ops")?;
    let ops: Vec<PlannedOp> = serde_json::from_value(ops_val.clone()).ok()?;
    let reply = obj
        .get("reply")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some(ParsedAgentPlan { ops, reply })
}

fn extract_json_slice(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(fence_start) = trimmed.find("```") {
        let after_ticks = &trimmed[fence_start + 3..];
        let body = if let Some(nl) = after_ticks.find('\n') {
            &after_ticks[nl + 1..]
        } else {
            after_ticks
        };
        if let Some(fence_end) = body.find("```") {
            let candidate = body[..fence_end].trim();
            if !candidate.is_empty() {
                return Some(candidate);
            }
        }
    }

    let obj_bounds = trimmed.find('{').zip(trimmed.rfind('}'));
    let arr_bounds = trimmed.find('[').zip(trimmed.rfind(']'));

    match (obj_bounds, arr_bounds) {
        (Some((os, oe)), Some((as_, ae))) => {
            if os <= as_ && oe >= os {
                Some(&trimmed[os..=oe])
            } else if ae >= as_ {
                Some(&trimmed[as_..=ae])
            } else {
                None
            }
        }
        (Some((os, oe)), None) if oe >= os => Some(&trimmed[os..=oe]),
        (None, Some((as_, ae))) if ae >= as_ => Some(&trimmed[as_..=ae]),
        _ => None,
    }
}

// =============================================================================
// 4. LocalOllamaProvider (Linux On-Device Loopback AI — Never Remote!)
// =============================================================================

/// Linux on-device AI provider backed by local loopback Ollama (`http://127.0.0.1:11434`).
/// Strictly enforces loopback-only communication; `Automatic` mode never falls back to a remote server.
#[derive(Debug, Clone)]
pub struct LocalOllamaProvider {
    pub base_url: String,
    pub model_identifier: Option<String>,
    pub capabilities: EndpointCapabilityStore,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl Default for LocalOllamaProvider {
    fn default() -> Self {
        Self::new(
            Self::DEFAULT_BASE_URL,
            None,
            EndpointCapabilityStore::new_in_memory(),
        )
    }
}

impl LocalOllamaProvider {
    pub const DEFAULT_BASE_URL: &'static str = "http://127.0.0.1:11434";
    pub const CHAT_COMPLETIONS_PATH: &'static str = "/v1/chat/completions";
    pub const TAGS_PATH: &'static str = "/api/tags";
    pub const LOCAL_ENDPOINT_ID: Uuid = Uuid::from_u128(0x534E_4150_4C49_4C4F_4341_4C5F_4F4C_4C41);

    pub fn new(
        base_url: impl Into<String>,
        model_identifier: Option<String>,
        capabilities: EndpointCapabilityStore,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model_identifier: model_identifier
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty()),
            capabilities,
            cancel_flag: None,
        }
    }

    pub fn validate_loopback_only(base_url: &str) -> Result<String, AgentProviderError> {
        let (scheme, host, port) = parse_url_authority(base_url).ok_or_else(|| {
            AgentProviderError::NeedsSetup("Invalid local Ollama URL.".to_string())
        })?;
        if !is_loopback_host(&host) {
            return Err(AgentProviderError::NeedsSetup(format!(
                "Local on-device provider refuses non-loopback host '{host}'."
            )));
        }
        let port_str = port.map_or_else(String::new, |p| format!(":{p}"));
        Ok(format!("{scheme}://{host}{port_str}"))
    }

    /// Queries `GET <base_url>/api/tags` on loopback to list locally installed Ollama models.
    pub fn probe_installed_models(
        &self,
        timeout: Duration,
    ) -> Result<Vec<String>, AgentProviderError> {
        let origin = Self::validate_loopback_only(&self.base_url)?;
        let tags_url = format!("{origin}{}", Self::TAGS_PATH);
        let agent = snapshotty_core::http::agent_builder()
            .timeout(timeout.max(Duration::from_millis(200)))
            .build();
        let resp = match agent.get(&tags_url).call() {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => {
                return Err(AgentProviderError::NeedsSetup(format!(
                    "Local Ollama returned HTTP {code} from {tags_url}."
                )));
            }
            Err(e) => {
                return Err(AgentProviderError::NeedsSetup(format!(
                    "Local Ollama is not reachable at {origin}: {e}"
                )));
            }
        };

        let mut body = String::new();
        let _ = resp
            .into_reader()
            .take(1024 * 1024)
            .read_to_string(&mut body);
        let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
            AgentProviderError::Failed(format!("Invalid JSON from Ollama /api/tags: {e}"))
        })?;

        let mut names = Vec::new();
        if let Some(models) = parsed.get("models").and_then(|m| m.as_array()) {
            for item in models {
                if let Some(name) = item
                    .get("name")
                    .or_else(|| item.get("model"))
                    .and_then(|n| n.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    names.push(name.to_string());
                }
            }
        }
        Ok(names)
    }

    pub fn resolve_model(&self, timeout: Duration) -> Result<String, AgentProviderError> {
        let _ = Self::validate_loopback_only(&self.base_url)?;
        if let Some(ref explicit) = self.model_identifier {
            return Ok(explicit.clone());
        }
        let models = self.probe_installed_models(timeout)?;
        models.into_iter().next().ok_or_else(|| {
            AgentProviderError::NeedsSetup(
                "Local Ollama is running, but no models are installed (run `ollama pull <model>`)."
                    .to_string(),
            )
        })
    }

    pub fn is_available(&self) -> bool {
        self.resolve_model(Duration::from_millis(800)).is_ok()
    }
}

impl AgentProvider for LocalOllamaProvider {
    fn display_name(&self) -> String {
        match &self.model_identifier {
            Some(model) => format!("On-Device ({model})"),
            None => "On-Device (Ollama)".to_string(),
        }
    }

    fn remote_destination(&self) -> Option<AgentRemoteDestination> {
        None
    }

    fn supports_vision(&self) -> bool {
        if let Some(ref model_name) = self.model_identifier {
            let model = make_endpoint_model(
                Self::LOCAL_ENDPOINT_ID,
                "Local Ollama",
                format!(
                    "{}/v1",
                    self.base_url
                        .trim()
                        .trim_end_matches('/')
                        .trim_end_matches("/v1")
                ),
                model_name.clone(),
            );
            return self.capabilities.get(&model).supports_vision != Some(false);
        }
        true
    }

    fn run(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let origin = Self::validate_loopback_only(&self.base_url)?;
        let model_name = self.resolve_model(Duration::from_secs(3))?;
        let custom_model = make_endpoint_model(
            Self::LOCAL_ENDPOINT_ID,
            format!("Local Ollama ({model_name})"),
            format!("{origin}/v1"),
            model_name,
        );
        let mut inner = OpenAiEndpointProvider::new(custom_model, None, self.capabilities.clone());
        if let Some(ref flag) = self.cancel_flag {
            inner = inner.with_cancel_flag(Arc::clone(flag));
        }
        inner.run(request, toolbox)
    }
}

// =============================================================================
// 5. AgentCliDetector & AgentCliProvider (Claude, Codex, OpenCode + MCP)
// =============================================================================

/// Discovered external CLI binary and version metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedCli {
    pub kind: AgentCliKind,
    pub binary_path: PathBuf,
    pub version: Option<String>,
}

/// Discovers `claude`, `codex`, and `opencode` across user overrides, login shell `PATH`, and `~/.local/bin`.
#[derive(Debug, Clone, Default)]
pub struct AgentCliDetector {
    pub custom_paths: BTreeMap<String, PathBuf>,
    pub extra_search_dirs: Vec<PathBuf>,
}

impl AgentCliDetector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_preferences(prefs: &AnnotatePreferences) -> Self {
        let custom_paths = prefs
            .ai_cli_paths
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .map(|(k, v)| (k.clone(), PathBuf::from(v.trim())))
            .collect();
        Self {
            custom_paths,
            extra_search_dirs: Vec::new(),
        }
    }

    pub fn is_executable_file(path: &Path) -> bool {
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }

    /// Collects deduplicated candidate search directories (`PATH`, login shell `PATH`, `~/.local/bin`, etc.).
    pub fn search_directories(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let mut push_unique = |p: PathBuf| {
            if !p.as_os_str().is_empty() && !dirs.contains(&p) {
                dirs.push(p);
            }
        };

        for d in &self.extra_search_dirs {
            push_unique(d.clone());
        }

        if let Some(path_os) = std::env::var_os("PATH") {
            for d in std::env::split_paths(&path_os) {
                push_unique(d);
            }
        }

        for d in login_shell_path_dirs() {
            push_unique(d.clone());
        }

        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for rel in [
                ".local/bin",
                ".opencode/bin",
                ".claude/local",
                ".bun/bin",
                ".npm-global/bin",
                ".volta/bin",
                ".cargo/bin",
            ] {
                push_unique(home.join(rel));
            }
        }

        for sys in ["/usr/local/bin", "/usr/bin", "/bin"] {
            push_unique(PathBuf::from(sys));
        }

        dirs
    }

    pub fn find_binary(&self, kind: AgentCliKind) -> Option<PathBuf> {
        if let Some(override_path) = self.custom_paths.get(kind.as_str())
            && Self::is_executable_file(override_path)
        {
            return Some(override_path.clone());
        }

        let bin_name = kind.binary_name();
        for dir in self.search_directories() {
            let candidate = dir.join(bin_name);
            if Self::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    pub fn detect(&self, kind: AgentCliKind) -> Option<DetectedCli> {
        let binary_path = self.find_binary(kind)?;
        let version = Self::read_version(&binary_path, Duration::from_secs(2));
        Some(DetectedCli {
            kind,
            binary_path,
            version,
        })
    }

    pub fn detect_all(&self) -> Vec<DetectedCli> {
        AgentCliKind::ALL
            .into_iter()
            .filter_map(|kind| self.detect(kind))
            .collect()
    }

    /// Reads `<binary> --version` in an isolated process group with bounded timeout.
    pub fn read_version(binary_path: &Path, timeout: Duration) -> Option<String> {
        let mut cmd = Command::new(binary_path);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let mut child = cmd.spawn().ok()?;
        let pgid = child.id() as i32;
        let deadline = Instant::now() + timeout;

        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return None;
                    }
                    let mut out = String::new();
                    if let Some(stdout) = child.stdout.take() {
                        let _ = stdout.take(4096).read_to_string(&mut out);
                    }
                    if out.trim().is_empty()
                        && let Some(stderr) = child.stderr.take()
                    {
                        let _ = stderr.take(4096).read_to_string(&mut out);
                    }
                    let line = out.lines().map(str::trim).find(|l| !l.is_empty())?;
                    let clipped: String = line.chars().take(80).collect();
                    return Some(clipped);
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        terminate_process_group(pgid, &mut child, Duration::from_millis(250));
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
    }
}

fn login_shell_path_dirs() -> &'static [PathBuf] {
    static LOGIN_DIRS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    LOGIN_DIRS.get_or_init(|| {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
            .unwrap_or_else(|| "/bin/sh".to_string());
        let mut cmd = Command::new(&shell);
        cmd.args(["-l", "-c", "printf '%s' \"$PATH\""])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let Ok(mut child) = cmd.spawn() else {
            return Vec::new();
        };
        let pgid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    let mut raw = String::new();
                    if let Some(stdout) = child.stdout.take() {
                        let _ = stdout.take(16 * 1024).read_to_string(&mut raw);
                    }
                    return std::env::split_paths(&raw).collect();
                }
                Ok(Some(_)) | Err(_) => return Vec::new(),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        terminate_process_group(pgid, &mut child, Duration::from_millis(100));
                        return Vec::new();
                    }
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
    })
}

/// Parameters used to build a sandboxed CLI invocation for `claude`, `codex`, or `opencode`.
#[derive(Debug, Clone)]
pub struct CliInvocationParams {
    pub kind: AgentCliKind,
    pub cli_binary: PathBuf,
    pub snapshotty_binary: PathBuf,
    pub session_token: String,
    pub socket_path: Option<PathBuf>,
    pub working_dir: PathBuf,
    pub system_prompt: String,
    pub user_prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub resume_session_id: Option<String>,
    pub screenshot_jpeg: Option<Vec<u8>>,
}

/// Complete, inspectable command + config specification produced for a CLI run.
#[derive(Debug, Clone)]
pub struct CliInvocation {
    pub kind: AgentCliKind,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin_data: Option<Vec<u8>>,
    pub working_dir: PathBuf,
    pub temp_files: Vec<PathBuf>,
    pub mcp_config_json: Option<String>,
}

impl CliInvocation {
    pub fn cleanup_temp_files(&self) {
        for file in &self.temp_files {
            let _ = fs::remove_file(file);
        }
    }
}

/// Builds per-CLI command arguments, `0700` work directories, and `0600` MCP config files.
pub struct AgentCliAdapter;

impl AgentCliAdapter {
    pub const MCP_SERVER_NAME: &'static str = "snapshotty";
    pub const CLAUDE_ALLOWED_TOOL_PREFIX: &'static str = "mcp__snapshotty";

    pub fn ensure_private_work_dir(dir: &Path) -> Result<(), AgentProviderError> {
        fs::create_dir_all(dir).map_err(|e| {
            AgentProviderError::Failed(format!(
                "Failed to create CLI work directory {}: {e}",
                dir.display()
            ))
        })?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
            AgentProviderError::Failed(format!(
                "Failed to set 0700 permissions on {}: {e}",
                dir.display()
            ))
        })
    }

    fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), AgentProviderError> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
        let mut file = opts.open(path).map_err(|e| {
            AgentProviderError::Failed(format!("Failed to create {}: {e}", path.display()))
        })?;
        file.write_all(bytes).map_err(|e| {
            AgentProviderError::Failed(format!("Failed to write {}: {e}", path.display()))
        })?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|e| {
            AgentProviderError::Failed(format!("Failed to chmod 0600 {}: {e}", path.display()))
        })
    }

    pub fn build_invocation(
        params: &CliInvocationParams,
    ) -> Result<CliInvocation, AgentProviderError> {
        Self::ensure_private_work_dir(&params.working_dir)?;
        let run_id = Uuid::new_v4().simple().to_string();
        let mut temp_files = Vec::new();
        let mut env = Vec::new();

        let mut mcp_env_map = serde_json::Map::new();
        mcp_env_map.insert(
            AGENT_SESSION_ENV_KEY.to_string(),
            serde_json::Value::String(params.session_token.clone()),
        );
        if let Some(ref sock) = params.socket_path {
            mcp_env_map.insert(
                "SNAPSHOTTY_SOCKET".to_string(),
                serde_json::Value::String(sock.to_string_lossy().into_owned()),
            );
        }

        let snapshotty_bin_str = params.snapshotty_binary.to_string_lossy().into_owned();
        let is_resuming = params
            .resume_session_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        let shot_path = if !is_resuming
            && params.kind != AgentCliKind::Claude
            && let Some(ref jpeg) = params.screenshot_jpeg
            && !jpeg.is_empty()
        {
            let p = params
                .working_dir
                .join(format!("snapshotty-shot-{run_id}.jpg"));
            Self::write_private_file(&p, jpeg)?;
            temp_files.push(p.clone());
            Some(p)
        } else {
            None
        };

        match params.kind {
            AgentCliKind::Claude => {
                let cfg_json = serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        Self::MCP_SERVER_NAME: {
                            "type": "stdio",
                            "command": snapshotty_bin_str,
                            "args": ["mcp"],
                            "env": mcp_env_map
                        }
                    }
                }))
                .map_err(|e| AgentProviderError::Failed(e.to_string()))?;

                let cfg_path = params
                    .working_dir
                    .join(format!("snapshotty-mcp-{run_id}.json"));
                Self::write_private_file(&cfg_path, cfg_json.as_bytes())?;
                temp_files.push(cfg_path.clone());

                let mut args = vec![
                    "-p".to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--verbose".to_string(),
                    "--mcp-config".to_string(),
                    cfg_path.to_string_lossy().into_owned(),
                    "--strict-mcp-config".to_string(),
                    "--tools".to_string(),
                    String::new(),
                    "--allowedTools".to_string(),
                    Self::CLAUDE_ALLOWED_TOOL_PREFIX.to_string(),
                    "--permission-mode".to_string(),
                    "dontAsk".to_string(),
                    "--append-system-prompt".to_string(),
                    params.system_prompt.clone(),
                ];

                if let Some(ref resume_id) = params.resume_session_id
                    && !resume_id.trim().is_empty()
                {
                    args.push("--resume".to_string());
                    args.push(resume_id.trim().to_string());
                }
                if let Some(ref model) = params.model
                    && !model.trim().is_empty()
                {
                    args.push("--model".to_string());
                    args.push(model.trim().to_string());
                }
                if let Some(ref effort) = params.effort
                    && !effort.trim().is_empty()
                {
                    args.push("--effort".to_string());
                    args.push(effort.trim().to_string());
                }

                Ok(CliInvocation {
                    kind: params.kind,
                    program: params.cli_binary.clone(),
                    args,
                    env,
                    stdin_data: Some(params.user_prompt.as_bytes().to_vec()),
                    working_dir: params.working_dir.clone(),
                    temp_files,
                    mcp_config_json: Some(cfg_json),
                })
            }

            AgentCliKind::Codex => {
                let mut args = vec!["exec".to_string()];
                if is_resuming {
                    args.push("resume".to_string());
                }
                args.push("--json".to_string());
                args.push("--skip-git-repo-check".to_string());

                let cmd_toml = serde_json::to_string(&snapshotty_bin_str)
                    .unwrap_or_else(|_| format!("\"{snapshotty_bin_str}\""));
                let mut env_pairs = vec![format!(
                    "{}={}",
                    AGENT_SESSION_ENV_KEY,
                    serde_json::to_string(&params.session_token)
                        .unwrap_or_else(|_| format!("\"{}\"", params.session_token))
                )];
                if let Some(ref sock) = params.socket_path {
                    let sock_s = sock.to_string_lossy().into_owned();
                    env_pairs.push(format!(
                        "SNAPSHOTTY_SOCKET={}",
                        serde_json::to_string(&sock_s).unwrap_or_else(|_| format!("\"{sock_s}\""))
                    ));
                }
                let env_inline_toml = format!("{{{}}}", env_pairs.join(", "));

                for cfg_item in [
                    format!("mcp_servers.{}.command={cmd_toml}", Self::MCP_SERVER_NAME),
                    format!("mcp_servers.{}.args=[\"mcp\"]", Self::MCP_SERVER_NAME),
                    format!(
                        "mcp_servers.{}.env={env_inline_toml}",
                        Self::MCP_SERVER_NAME
                    ),
                    format!(
                        "mcp_servers.{}.default_tools_approval_mode=\"approve\"",
                        Self::MCP_SERVER_NAME
                    ),
                    "sandbox_mode=\"read-only\"".to_string(),
                    "approval_policy=\"never\"".to_string(),
                ] {
                    args.push("-c".to_string());
                    args.push(cfg_item);
                }

                if let Some(ref model) = params.model
                    && !model.trim().is_empty()
                {
                    args.push("--model".to_string());
                    args.push(model.trim().to_string());
                }
                if let Some(ref effort) = params.effort
                    && !effort.trim().is_empty()
                {
                    args.push("-c".to_string());
                    args.push(format!("model_reasoning_effort=\"{}\"", effort.trim()));
                }
                if let Some(ref shot) = shot_path {
                    args.push("--image".to_string());
                    args.push(shot.to_string_lossy().into_owned());
                }
                if let Some(ref resume_id) = params.resume_session_id
                    && !resume_id.trim().is_empty()
                {
                    args.push(resume_id.trim().to_string());
                }
                args.push("-".to_string());

                let stdin_text = if is_resuming {
                    params.user_prompt.clone()
                } else {
                    format!("{}\n\n{}", params.system_prompt, params.user_prompt)
                };

                Ok(CliInvocation {
                    kind: params.kind,
                    program: params.cli_binary.clone(),
                    args,
                    env,
                    stdin_data: Some(stdin_text.into_bytes()),
                    working_dir: params.working_dir.clone(),
                    temp_files,
                    mcp_config_json: None,
                })
            }

            AgentCliKind::OpenCode => {
                let mut deny_perms = serde_json::Map::new();
                for tool in [
                    "bash",
                    "edit",
                    "webfetch",
                    "websearch",
                    "read",
                    "grep",
                    "glob",
                    "list",
                    "task",
                    "codesearch",
                ] {
                    deny_perms.insert(
                        tool.to_string(),
                        serde_json::Value::String("deny".to_string()),
                    );
                }

                let cfg_json = serde_json::to_string_pretty(&serde_json::json!({
                    "$schema": "https://opencode.ai/config.json",
                    "mcp": {
                        Self::MCP_SERVER_NAME: {
                            "type": "local",
                            "command": [snapshotty_bin_str, "mcp"],
                            "environment": mcp_env_map,
                            "enabled": true
                        }
                    },
                    "permission": deny_perms
                }))
                .map_err(|e| AgentProviderError::Failed(e.to_string()))?;

                let cfg_path = params
                    .working_dir
                    .join(format!("snapshotty-opencode-{run_id}.json"));
                Self::write_private_file(&cfg_path, cfg_json.as_bytes())?;
                temp_files.push(cfg_path.clone());
                env.push((
                    "OPENCODE_CONFIG".to_string(),
                    cfg_path.to_string_lossy().into_owned(),
                ));

                let mut args = vec![
                    "run".to_string(),
                    "--standalone".to_string(),
                    "--format".to_string(),
                    "json".to_string(),
                ];

                if let Some(ref resume_id) = params.resume_session_id
                    && !resume_id.trim().is_empty()
                {
                    args.push("--session".to_string());
                    args.push(resume_id.trim().to_string());
                }
                if let Some(ref model) = params.model
                    && !model.trim().is_empty()
                {
                    args.push("--model".to_string());
                    args.push(model.trim().to_string());
                }
                if let Some(ref effort) = params.effort
                    && !effort.trim().is_empty()
                {
                    args.push("--variant".to_string());
                    args.push(effort.trim().to_string());
                }
                if let Some(ref shot) = shot_path {
                    args.push("--file".to_string());
                    args.push(shot.to_string_lossy().into_owned());
                }

                let full_prompt = if is_resuming {
                    params.user_prompt.clone()
                } else {
                    format!("{}\n\n{}", params.system_prompt, params.user_prompt)
                };
                args.push("--".to_string());
                args.push(full_prompt);

                Ok(CliInvocation {
                    kind: params.kind,
                    program: params.cli_binary.clone(),
                    args,
                    env,
                    stdin_data: None,
                    working_dir: params.working_dir.clone(),
                    temp_files,
                    mcp_config_json: Some(cfg_json),
                })
            }
        }
    }
}

/// Parsed JSON-lines stream event from `claude`, `codex`, or `opencode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliStreamEvent {
    Session(String),
    Message(String),
    Failure(String),
}

pub struct AgentCliEventParser;

impl AgentCliEventParser {
    pub fn parse_line(kind: AgentCliKind, line: &str) -> Vec<CliStreamEvent> {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return Vec::new();
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            return Vec::new();
        };
        let mut events = Vec::new();

        match kind {
            AgentCliKind::Claude => {
                if let Some(sid) = val
                    .get("session_id")
                    .or_else(|| val.get("sessionId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    events.push(CliStreamEvent::Session(sid.to_string()));
                }
                let ty = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ty == "assistant" {
                    if let Some(content) = val
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_array())
                    {
                        for item in content {
                            if item.get("type").and_then(|t| t.as_str()) == Some("text")
                                && let Some(t) = item.get("text").and_then(|t| t.as_str())
                                && !t.trim().is_empty()
                            {
                                events.push(CliStreamEvent::Message(t.to_string()));
                            }
                        }
                    }
                } else if ty == "result" {
                    let is_err = val
                        .get("is_error")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if let Some(res_str) = val.get("result").and_then(|v| v.as_str())
                        && !res_str.trim().is_empty()
                    {
                        if is_err {
                            events.push(CliStreamEvent::Failure(res_str.to_string()));
                        } else {
                            events.push(CliStreamEvent::Message(res_str.to_string()));
                        }
                    }
                } else if ty == "error"
                    && let Some(err_msg) = val.get("error").and_then(|e| {
                        e.get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| e.as_str())
                    })
                {
                    events.push(CliStreamEvent::Failure(err_msg.to_string()));
                }
            }

            AgentCliKind::Codex => {
                let ty = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ty == "thread.started"
                    && let Some(tid) = val
                        .get("thread_id")
                        .or_else(|| val.get("session_id"))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                {
                    events.push(CliStreamEvent::Session(tid.to_string()));
                } else if ty == "item.completed" {
                    if let Some(item) = val.get("item") {
                        let item_ty = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if matches!(item_ty, "agent_message" | "message")
                            && let Some(txt) = item.get("text").and_then(|t| t.as_str())
                            && !txt.trim().is_empty()
                        {
                            events.push(CliStreamEvent::Message(txt.to_string()));
                        }
                    }
                } else if matches!(ty, "turn.failed" | "error") {
                    let msg = val
                        .get("error")
                        .and_then(|e| {
                            e.get("message")
                                .and_then(|m| m.as_str())
                                .or_else(|| e.as_str())
                        })
                        .or_else(|| val.get("message").and_then(|m| m.as_str()))
                        .unwrap_or("Codex CLI turn failed");
                    events.push(CliStreamEvent::Failure(msg.to_string()));
                }
            }

            AgentCliKind::OpenCode => {
                if let Some(sid) = val
                    .get("sessionID")
                    .or_else(|| val.get("sessionId"))
                    .or_else(|| val.get("session_id"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    events.push(CliStreamEvent::Session(sid.to_string()));
                }
                let ty = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if ty == "text" {
                    if let Some(txt) = val
                        .get("part")
                        .and_then(|p| p.get("text"))
                        .or_else(|| val.get("text"))
                        .and_then(|t| t.as_str())
                        && !txt.trim().is_empty()
                    {
                        events.push(CliStreamEvent::Message(txt.to_string()));
                    }
                } else if ty == "error" {
                    let msg = val
                        .get("error")
                        .and_then(|e| {
                            e.get("data")
                                .and_then(|d| d.get("message"))
                                .and_then(|m| m.as_str())
                                .or_else(|| e.get("message").and_then(|m| m.as_str()))
                                .or_else(|| e.as_str())
                        })
                        .unwrap_or("OpenCode CLI failed");
                    events.push(CliStreamEvent::Failure(msg.to_string()));
                }
            }
        }

        events
    }
}

/// Sends `SIGTERM` to `-pgid`, waits up to `grace` (`2s` for CLI timeouts), then sends `SIGKILL` to `-pgid`.
pub fn terminate_process_group(pgid: i32, child: &mut std::process::Child, grace: Duration) {
    if pgid > 0 {
        // SAFETY: `child` was spawned with `.process_group(0)` so `pgid == child.id()` is its dedicated group.
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGTERM);
        }
    }
    let kill_deadline = Instant::now() + grace;
    loop {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        if Instant::now() >= kill_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if pgid > 0 {
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Executes a prepared `CliInvocation` inside its own process group, enforcing `timeout` (`SIGTERM` -> 2s -> `SIGKILL`).
pub fn execute_cli_invocation(
    invocation: &CliInvocation,
    timeout: Duration,
    cancel_flag: Option<&AtomicBool>,
) -> Result<AgentRunOutput, AgentProviderError> {
    struct TempFileCleanup<'a>(&'a CliInvocation);
    impl Drop for TempFileCleanup<'_> {
        fn drop(&mut self) {
            self.0.cleanup_temp_files();
        }
    }
    let _cleanup = TempFileCleanup(invocation);

    let mut cmd = Command::new(&invocation.program);
    cmd.args(&invocation.args)
        .current_dir(&invocation.working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    if invocation.stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    for (k, v) in &invocation.env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|e| {
        AgentProviderError::Failed(format!(
            "Failed to launch {} ({}): {e}",
            invocation.kind.display_name(),
            invocation.program.display()
        ))
    })?;
    let pgid = child.id() as i32;

    if let Some(ref input_bytes) = invocation.stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = input_bytes.clone();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
            let _ = stdin.flush();
        });
    }

    let events_acc: Arc<Mutex<Vec<CliStreamEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let stdout_thread = child.stdout.take().map(|stdout| {
        let events_clone = Arc::clone(&events_acc);
        let kind = invocation.kind;
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let parsed = AgentCliEventParser::parse_line(kind, &line);
                if !parsed.is_empty()
                    && let Ok(mut guard) = events_clone.lock()
                {
                    guard.extend(parsed);
                }
            }
        })
    });

    let stderr_tail: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let stderr_thread = child.stderr.take().map(|mut stderr| {
        let tail_clone = Arc::clone(&stderr_tail);
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                if let Ok(mut guard) = tail_clone.lock() {
                    guard.extend_from_slice(&buf[..n]);
                    if guard.len() > 4096 {
                        let excess = guard.len() - 4096;
                        guard.drain(0..excess);
                    }
                }
            }
        })
    });

    let deadline = Instant::now() + timeout.max(Duration::from_millis(100));
    let exit_status = loop {
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            terminate_process_group(pgid, &mut child, Duration::from_secs(2));
            return Err(AgentProviderError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_process_group(pgid, &mut child, Duration::from_secs(2));
                    return Err(AgentProviderError::Failed(format!(
                        "{} timed out after {}s.",
                        invocation.kind.display_name(),
                        timeout.as_secs().max(1)
                    )));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                terminate_process_group(pgid, &mut child, Duration::from_secs(2));
                return Err(AgentProviderError::Failed(format!(
                    "Failed waiting on {}: {e}",
                    invocation.kind.display_name()
                )));
            }
        }
    };

    if let Some(h) = stdout_thread {
        let _ = h.join();
    }
    if let Some(h) = stderr_thread {
        let _ = h.join();
    }

    let events = events_acc.lock().map(|g| g.clone()).unwrap_or_default();
    let stderr_str = stderr_tail
        .lock()
        .map(|g| String::from_utf8_lossy(&g).trim().to_string())
        .unwrap_or_default();

    let mut session_id: Option<String> = None;
    let mut last_message: Option<String> = None;
    let mut last_failure: Option<String> = None;

    for ev in events {
        match ev {
            CliStreamEvent::Session(id) => session_id = Some(id),
            CliStreamEvent::Message(m) => last_message = Some(m),
            CliStreamEvent::Failure(f) => last_failure = Some(f),
        }
    }

    if let Some(failure) = last_failure {
        return Err(AgentProviderError::Failed(failure));
    }
    if !exit_status.success() && last_message.is_none() {
        let detail = if stderr_str.is_empty() {
            format!(
                "{} exited with status {exit_status}.",
                invocation.kind.display_name()
            )
        } else {
            stderr_str
        };
        return Err(AgentProviderError::Failed(detail));
    }

    let reply = last_message
        .map(|m| AgentReplyFormatter::full(&m))
        .unwrap_or_default();
    Ok(AgentRunOutput::new(reply, session_id))
}

struct BorrowingToolboxProxy<'a>(&'a mut dyn AgentToolbox);

// SAFETY: `BorrowingToolboxProxy` is only registered on `AgentBridge` for the synchronous duration of
// `AgentCliProvider::run` and explicitly unregistered before `run` returns, so the borrowed reference
// never outlives the stack frame.
unsafe impl Send for BorrowingToolboxProxy<'_> {}

impl AgentToolbox for BorrowingToolboxProxy<'_> {
    fn tool_specs(&self) -> Vec<AgentToolSpec> {
        self.0.tool_specs()
    }

    fn scene_summary(&self) -> String {
        self.0.scene_summary()
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> crate::core::AgentToolResult {
        self.0.call_tool(name, args_json)
    }

    fn surface(&self) -> AgentSurface {
        self.0.surface()
    }

    fn is_read_only(&self, name: &str) -> bool {
        self.0.is_read_only(name)
    }

    fn change_count(&self) -> usize {
        self.0.change_count()
    }
}

/// External CLI agent provider (`claude`, `codex`, `opencode`) bridged over `snapshotty mcp` + `SNAPSHOTTY_AGENT_SESSION`.
#[derive(Clone)]
pub struct AgentCliProvider {
    pub kind: AgentCliKind,
    pub cli_binary: PathBuf,
    pub snapshotty_binary: PathBuf,
    pub bridge: AgentBridge,
    pub paths: SnapshottyPaths,
    pub socket_path: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cli_timeout: Duration,
    pub window_id: Option<Uuid>,
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

impl std::fmt::Debug for AgentCliProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentCliProvider")
            .field("kind", &self.kind)
            .field("cli_binary", &self.cli_binary)
            .field("snapshotty_binary", &self.snapshotty_binary)
            .field("cli_timeout", &self.cli_timeout)
            .finish()
    }
}

impl AgentCliProvider {
    pub fn new(
        kind: AgentCliKind,
        cli_binary: PathBuf,
        snapshotty_binary: PathBuf,
        bridge: AgentBridge,
        paths: SnapshottyPaths,
    ) -> Self {
        Self {
            kind,
            cli_binary,
            snapshotty_binary,
            bridge,
            paths,
            socket_path: None,
            model: None,
            effort: None,
            cli_timeout: Duration::from_secs(180),
            window_id: None,
            cancel_flag: None,
        }
    }

    pub fn resolve_snapshotty_binary() -> Option<PathBuf> {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                let sibling = parent.join("snapshotty");
                if AgentCliDetector::is_executable_file(&sibling) {
                    return Some(sibling);
                }
            }
            if exe
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == "snapshotty")
                && AgentCliDetector::is_executable_file(&exe)
            {
                return Some(exe);
            }
        }
        let detector = AgentCliDetector::new();
        for dir in detector.search_directories() {
            let candidate = dir.join("snapshotty");
            if AgentCliDetector::is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn build_prompts(
        &self,
        request: &AgentRequest,
        scene_json: &str,
        resume_session_id: Option<&str>,
        include_history_summary: bool,
    ) -> (String, String) {
        let mut system_prompt = format!(
            "{}\n\n{}",
            request.surface.instructions(),
            request.surface.cli_mode_note()
        );
        if request.sends_image {
            if self.kind == AgentCliKind::Claude || resume_session_id.is_some() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(request.surface.image_on_request_note());
            } else if request.image_jpeg.is_some() {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(request.surface.image_attached_note());
            }
        }

        let mut user_prompt = String::new();
        if include_history_summary && !request.history.is_empty() {
            user_prompt.push_str("Previous conversation summary:\n");
            let start = request.history.len().saturating_sub(6);
            for turn in &request.history[start..] {
                user_prompt.push_str(&format!(
                    "- User: {}\n  Assistant: {}\n",
                    turn.user_text.trim(),
                    turn.assistant_reply.trim()
                ));
            }
            user_prompt.push('\n');
        }
        user_prompt.push_str(&build_scene_user_prompt(scene_json, &request.prompt));
        (system_prompt, user_prompt)
    }

    fn execute_once(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
        resume_session_id: Option<String>,
        include_history_summary: bool,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let scene_json = toolbox.scene_summary();
        let (system_prompt, user_prompt) = self.build_prompts(
            request,
            &scene_json,
            resume_session_id.as_deref(),
            include_history_summary,
        );
        let snapshot_img = request.attached_image();
        let screenshot_jpeg = if request.sends_image {
            request.image_jpeg.clone()
        } else {
            None
        };

        // Erase lifetime for the strictly scoped synchronous session guard; `session_guard` drops
        // before `shared_tb` and before `execute_once` returns!
        let proxy = BorrowingToolboxProxy(toolbox);
        let static_proxy: Box<dyn AgentToolbox + Send + 'static> = unsafe {
            std::mem::transmute::<
                Box<dyn AgentToolbox + Send + '_>,
                Box<dyn AgentToolbox + Send + 'static>,
            >(Box::new(proxy))
        };
        let shared_tb: Arc<Mutex<dyn AgentToolbox + Send>> =
            Arc::new(Mutex::new(BoxedToolbox(static_proxy)));
        let session_guard = self.bridge.open_session(
            Arc::clone(&shared_tb),
            snapshot_img,
            request.sends_image,
            self.window_id,
        );

        let inv_params = CliInvocationParams {
            kind: self.kind,
            cli_binary: self.cli_binary.clone(),
            snapshotty_binary: self.snapshotty_binary.clone(),
            session_token: session_guard.token().to_string(),
            socket_path: self
                .socket_path
                .clone()
                .or_else(|| Some(self.paths.cli_socket_path())),
            working_dir: self.paths.agent_work_dir(self.kind.as_str()),
            system_prompt,
            user_prompt,
            model: self.model.clone(),
            effort: self.effort.clone(),
            resume_session_id,
            screenshot_jpeg,
        };

        let invocation = AgentCliAdapter::build_invocation(&inv_params)?;
        let timeout = self.cli_timeout.max(Duration::from_millis(200));
        let res = execute_cli_invocation(&invocation, timeout, self.cancel_flag.as_deref());

        // Immediately close session token before dropping `shared_tb`.
        session_guard.close();
        drop(shared_tb);

        res
    }
}

struct BoxedToolbox(Box<dyn AgentToolbox + Send>);

impl AgentToolbox for BoxedToolbox {
    fn tool_specs(&self) -> Vec<AgentToolSpec> {
        self.0.tool_specs()
    }

    fn scene_summary(&self) -> String {
        self.0.scene_summary()
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> crate::core::AgentToolResult {
        self.0.call_tool(name, args_json)
    }

    fn surface(&self) -> AgentSurface {
        self.0.surface()
    }

    fn is_read_only(&self, name: &str) -> bool {
        self.0.is_read_only(name)
    }

    fn change_count(&self) -> usize {
        self.0.change_count()
    }
}

impl AgentProvider for AgentCliProvider {
    fn display_name(&self) -> String {
        self.kind.display_name().to_string()
    }

    fn remote_destination(&self) -> Option<AgentRemoteDestination> {
        Some(AgentRemoteDestination::for_cli(
            self.kind.as_str(),
            self.kind.display_name(),
        ))
    }

    fn run(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let initial_changes = toolbox.change_count();
        if let Some(ref resume_id) = request.resume_session_id
            && !resume_id.trim().is_empty()
        {
            match self.execute_once(request, toolbox, Some(resume_id.clone()), false) {
                Ok(mut out) => {
                    if out.session_id.is_none() {
                        out.session_id = Some(resume_id.clone());
                    }
                    if out.reply.trim().is_empty() && toolbox.change_count() > initial_changes {
                        out.reply = "Done.".to_string();
                    }
                    return Ok(out);
                }
                Err(AgentProviderError::Cancelled) => return Err(AgentProviderError::Cancelled),
                Err(_err) if toolbox.change_count() == initial_changes => {
                    // `--resume` failed before making any edits: retry fresh with conversation summary!
                    let mut fresh = self.execute_once(request, toolbox, None, true)?;
                    if fresh.reply.trim().is_empty() && toolbox.change_count() > initial_changes {
                        fresh.reply = "Done.".to_string();
                    }
                    return Ok(fresh);
                }
                Err(err) => return Err(err),
            }
        }

        let mut out = self.execute_once(request, toolbox, None, !request.history.is_empty())?;
        if out.reply.trim().is_empty() && toolbox.change_count() > initial_changes {
            out.reply = "Done.".to_string();
        }
        Ok(out)
    }
}

// =============================================================================
// 6. MockAgentProvider (Deterministic Scriptable & Rule-Based Offline Provider)
// =============================================================================

/// One scripted turn for `MockAgentProvider`.
#[derive(Debug, Clone)]
pub struct MockScriptTurn {
    pub tool_calls: Vec<(String, serde_json::Value)>,
    pub reply: String,
    pub session_id: Option<String>,
}

impl MockScriptTurn {
    pub fn new(tool_calls: Vec<(String, serde_json::Value)>, reply: impl Into<String>) -> Self {
        Self {
            tool_calls,
            reply: reply.into(),
            session_id: None,
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }
}

/// Deterministic offline provider for automated tests and debug runs.
#[derive(Debug, Clone, Default)]
pub struct MockAgentProvider {
    script: Arc<Mutex<Vec<MockScriptTurn>>>,
    pub remote_dest: Option<AgentRemoteDestination>,
    pub vision_enabled: bool,
}

impl MockAgentProvider {
    pub fn new() -> Self {
        Self {
            script: Arc::new(Mutex::new(Vec::new())),
            remote_dest: None,
            vision_enabled: true,
        }
    }

    pub fn with_script(turns: Vec<MockScriptTurn>) -> Self {
        let mut reversed = turns;
        reversed.reverse();
        Self {
            script: Arc::new(Mutex::new(reversed)),
            remote_dest: None,
            vision_enabled: true,
        }
    }

    pub fn with_remote_destination(mut self, dest: AgentRemoteDestination) -> Self {
        self.remote_dest = Some(dest);
        self
    }

    pub fn with_vision(mut self, vision_enabled: bool) -> Self {
        self.vision_enabled = vision_enabled;
        self
    }

    fn run_rule_based(request: &AgentRequest, toolbox: &mut dyn AgentToolbox) -> AgentRunOutput {
        let lower = request.prompt.to_ascii_lowercase();
        let scene_str = toolbox.scene_summary();
        let scene: serde_json::Value = serde_json::from_str(&scene_str).unwrap_or_default();

        match request.surface {
            AgentSurface::AutomationDescribe => {
                let text = format!("Described image for: {}", request.prompt.trim());
                let args = serde_json::json!({ "text": text }).to_string();
                let _ = toolbox.call_tool("write_result", &args);
                AgentRunOutput::new(text, Some("mock-describe-session".to_string()))
            }

            AgentSurface::Annotate | AgentSurface::InlineAnnotate => {
                let first_target = scene
                    .get("texts")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|b| b.get("id"))
                    .and_then(|id| id.as_str())
                    .map(|id| serde_json::Value::String(id.to_string()))
                    .unwrap_or_else(|| serde_json::json!({ "rect": [40.0, 40.0, 120.0, 48.0] }));

                if lower.contains("blur") || lower.contains("redact") || lower.contains("hide") {
                    let args = serde_json::json!({ "target": first_target }).to_string();
                    let res = toolbox.call_tool("add_blur", &args);
                    let reply = if res.is_error {
                        res.text
                    } else {
                        "Blurred the target region.".to_string()
                    };
                    AgentRunOutput::new(reply, Some("mock-annotate-session".to_string()))
                } else if lower.contains("highlight") {
                    let args = serde_json::json!({ "target": first_target, "color": "yellow" })
                        .to_string();
                    let res = toolbox.call_tool("add_highlight", &args);
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Highlighted text.".to_string()
                        },
                        Some("mock-annotate-session".to_string()),
                    )
                } else if lower.contains("arrow") {
                    let args =
                        serde_json::json!({ "to": first_target, "color": "red" }).to_string();
                    let res = toolbox.call_tool("add_arrow", &args);
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Added arrow.".to_string()
                        },
                        Some("mock-annotate-session".to_string()),
                    )
                } else if lower.contains("delete") || lower.contains("clear") {
                    let res = toolbox.call_tool("delete_annotations", "{\"all\":true}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Cleared annotations.".to_string()
                        },
                        Some("mock-annotate-session".to_string()),
                    )
                } else {
                    let args =
                        serde_json::json!({ "target": first_target, "color": "red" }).to_string();
                    let res = toolbox.call_tool("add_box", &args);
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Added box annotation.".to_string()
                        },
                        Some("mock-annotate-session".to_string()),
                    )
                }
            }

            AgentSurface::VideoEditor => {
                if lower.contains("silence") {
                    let res = toolbox.call_tool("remove_silences", "{}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Removed silent stretches.".to_string()
                        },
                        Some("mock-video-session".to_string()),
                    )
                } else if lower.contains("idle") {
                    let res = toolbox.call_tool("speed_up_idle", "{}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Sped up idle stretches.".to_string()
                        },
                        Some("mock-video-session".to_string()),
                    )
                } else if lower.contains("click") && lower.contains("zoom") {
                    let res = toolbox.call_tool("auto_zoom_activity", "{\"on\":\"clicks\"}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Added click zooms.".to_string()
                        },
                        Some("mock-video-session".to_string()),
                    )
                } else if lower.contains("auto") && lower.contains("zoom") {
                    let res = toolbox.call_tool("auto_zoom_activity", "{}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Added activity zooms.".to_string()
                        },
                        Some("mock-video-session".to_string()),
                    )
                } else if lower.contains("mute") {
                    let res = toolbox.call_tool("set_audio", "{\"mode\":\"mute\"}");
                    AgentRunOutput::new(
                        if res.is_error {
                            res.text
                        } else {
                            "Muted audio.".to_string()
                        },
                        Some("mock-video-session".to_string()),
                    )
                } else {
                    let _ = toolbox.call_tool("get_timeline", "{}");
                    AgentRunOutput::new(
                        "Inspected video timeline.",
                        Some("mock-video-session".to_string()),
                    )
                }
            }
        }
    }
}

impl AgentProvider for MockAgentProvider {
    fn display_name(&self) -> String {
        "Mock AI Provider".to_string()
    }

    fn remote_destination(&self) -> Option<AgentRemoteDestination> {
        self.remote_dest.clone()
    }

    fn supports_vision(&self) -> bool {
        self.vision_enabled
    }

    fn run(
        &self,
        request: &AgentRequest,
        toolbox: &mut dyn AgentToolbox,
    ) -> Result<AgentRunOutput, AgentProviderError> {
        let scripted = self.script.lock().ok().and_then(|mut s| s.pop());
        if let Some(turn) = scripted {
            for (tool, args) in turn.tool_calls {
                let args_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                let _ = toolbox.call_tool(&tool, &args_json);
            }
            return Ok(AgentRunOutput::new(turn.reply, turn.session_id));
        }
        Ok(Self::run_rule_based(request, toolbox))
    }
}

// =============================================================================
// 7. AgentProviderResolver
// =============================================================================

/// Resolves an `AgentProviderSelection` into a concrete `Box<dyn AgentProvider>`.
/// Crucially, `Automatic` checks ONLY local on-device AI (`LocalOllamaProvider`) and NEVER
/// falls back to any remote endpoint or external CLI!
pub struct AgentProviderResolver;

impl AgentProviderResolver {
    #[allow(clippy::too_many_arguments)]
    pub fn resolve<F>(
        selection: &AgentProviderSelection,
        annotate_prefs: &AnnotatePreferences,
        endpoints: &[CustomOcrModel],
        api_key_lookup: F,
        bridge: &AgentBridge,
        paths: &SnapshottyPaths,
        capabilities: &EndpointCapabilityStore,
        snapshotty_binary_override: Option<PathBuf>,
    ) -> Result<Box<dyn AgentProvider>, AgentProviderError>
    where
        F: Fn(&Uuid) -> Option<String>,
    {
        match selection {
            AgentProviderSelection::Automatic => {
                let local = LocalOllamaProvider::new(
                    LocalOllamaProvider::DEFAULT_BASE_URL,
                    None,
                    capabilities.clone(),
                );
                if local.is_available() {
                    Ok(Box::new(local))
                } else {
                    // `Automatic` NEVER silently falls back to a remote server or CLI.
                    Err(AgentProviderError::NotConfigured)
                }
            }

            AgentProviderSelection::LocalOnDevice => {
                let local = LocalOllamaProvider::new(
                    LocalOllamaProvider::DEFAULT_BASE_URL,
                    None,
                    capabilities.clone(),
                );
                let _ = local.resolve_model(Duration::from_secs(2))?;
                Ok(Box::new(local))
            }

            AgentProviderSelection::Endpoint(id) => {
                let model = endpoints
                    .iter()
                    .find(|m| m.id == *id)
                    .cloned()
                    .ok_or_else(|| {
                        AgentProviderError::NeedsSetup(format!(
                            "Configured AI endpoint {id} was not found."
                        ))
                    })?;
                let api_key = api_key_lookup(&model.id);
                Ok(Box::new(OpenAiEndpointProvider::new(
                    model,
                    api_key,
                    capabilities.clone(),
                )))
            }

            AgentProviderSelection::Cli(kind) => {
                let detector = AgentCliDetector::from_preferences(annotate_prefs);
                let cli_bin = detector.find_binary(*kind).ok_or_else(|| {
                    AgentProviderError::NeedsSetup(format!(
                        "{} CLI (`{}`) was not found on PATH.",
                        kind.display_name(),
                        kind.binary_name()
                    ))
                })?;
                let snapshotty_bin = snapshotty_binary_override
                    .or_else(AgentCliProvider::resolve_snapshotty_binary)
                    .ok_or_else(|| {
                        AgentProviderError::NeedsSetup(
                            "The `snapshotty` CLI binary was not found for MCP bridging."
                                .to_string(),
                        )
                    })?;

                let mut provider = AgentCliProvider::new(
                    *kind,
                    cli_bin,
                    snapshotty_bin,
                    bridge.clone(),
                    paths.clone(),
                );
                let timeout_secs = annotate_prefs.ai_cli_timeout.clamp(30.0, 600.0).round() as u64;
                provider.cli_timeout = Duration::from_secs(timeout_secs);
                provider.model = annotate_prefs.ai_cli_models.get(kind.as_str()).cloned();
                provider.effort = annotate_prefs.ai_cli_efforts.get(kind.as_str()).cloned();
                Ok(Box::new(provider))
            }

            AgentProviderSelection::Mock => Ok(Box::new(MockAgentProvider::new())),
        }
    }
}
