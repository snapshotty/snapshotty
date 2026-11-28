use std::time::Duration;

use image::RgbaImage;
use serde::Deserialize;

use crate::core::{
    AgentRemoteConsent, AgentRemoteDestination, AgentRequest, AgentSurface, AgentToolImage,
    AgentToolResult, AgentToolSpec, AgentToolbox, ConsentPromptCopy, ConsentScope,
};
use crate::providers::{AgentProvider, AgentProviderError};

// =============================================================================
// 1. AutomationDescribeToolbox (`write_result` single-tool surface)
// =============================================================================

pub const WRITE_RESULT_TOOL_NAME: &str = "write_result";

/// Single-tool (`write_result`) toolbox used by M6 Automation's `aiAnnotate` ("AI Describe") step.
#[derive(Debug, Clone)]
pub struct AutomationDescribeToolbox {
    image_width: u32,
    image_height: u32,
    written_result: Option<String>,
    changes: usize,
}

impl AutomationDescribeToolbox {
    pub fn new(image_width: u32, image_height: u32) -> Self {
        Self {
            image_width,
            image_height,
            written_result: None,
            changes: 0,
        }
    }

    pub fn written_result(&self) -> Option<&str> {
        self.written_result.as_deref()
    }
}

#[derive(Debug, Deserialize)]
struct WriteResultArgs {
    text: String,
}

impl AgentToolbox for AutomationDescribeToolbox {
    fn tool_specs(&self) -> Vec<AgentToolSpec> {
        vec![AgentToolSpec::from_schema(
            WRITE_RESULT_TOOL_NAME,
            "Write the final plain-text answer for this automation step.",
            &serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "The final plain-text result matching the prompt."
                    }
                },
                "required": ["text"]
            }),
        )]
    }

    fn scene_summary(&self) -> String {
        serde_json::json!({
            "image": {
                "width": self.image_width,
                "height": self.image_height
            }
        })
        .to_string()
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> AgentToolResult {
        if name != WRITE_RESULT_TOOL_NAME {
            return AgentToolResult::failure(format!("Unknown tool '{name}'."));
        }
        let parsed: WriteResultArgs = match serde_json::from_str(args_json) {
            Ok(v) => v,
            Err(err) => {
                return AgentToolResult::failure(format!(
                    "Invalid arguments for write_result: {err}"
                ));
            }
        };
        let trimmed = parsed.text.trim();
        if trimmed.is_empty() {
            return AgentToolResult::failure("write_result 'text' must not be empty.");
        }
        self.written_result = Some(trimmed.to_string());
        self.changes += 1;
        AgentToolResult::success("{\"ok\":true}")
    }

    fn surface(&self) -> AgentSurface {
        AgentSurface::AutomationDescribe
    }

    fn is_read_only(&self, _name: &str) -> bool {
        false
    }

    fn change_count(&self) -> usize {
        self.changes
    }
}

// =============================================================================
// 2. AiDescribeRunner & Errors
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AiDescribeError {
    #[error("AI Describe prompt cannot be empty.")]
    EmptyPrompt,
    #[error("Failed to prepare image for AI Describe: {0}")]
    InvalidImage(String),
    #[error("{0}")]
    ProviderUnavailable(String),
    #[error("Remote AI consent is required for {} (#automation).", destination.provider_name)]
    ConsentRequired {
        destination: AgentRemoteDestination,
        copy: ConsentPromptCopy,
    },
    #[error("Remote AI consent was declined.")]
    ConsentDeclined,
    #[error("AI Describe returned an empty response.")]
    EmptyResult,
    #[error(transparent)]
    ProviderFailed(#[from] AgentProviderError),
}

/// Executes the M6 Automation `aiAnnotate` ("AI Describe") step with a 120s timeout,
/// `automation` consent scope enforcement, `write_result` tool execution, and plain-prose fallback.
pub struct AiDescribeRunner {
    pub timeout: Duration,
}

impl Default for AiDescribeRunner {
    fn default() -> Self {
        Self {
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }
}

impl AiDescribeRunner {
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self { timeout }
    }

    /// Runs AI Describe in non-interactive mode (headless/CLI automation runs fail immediately
    /// if the remote destination has not already been granted `#automation` consent).
    pub fn run_non_interactive(
        &self,
        provider: &dyn AgentProvider,
        image: &RgbaImage,
        prompt: &str,
        consent: &AgentRemoteConsent,
    ) -> Result<String, AiDescribeError> {
        let mut cloned = consent.clone();
        self.run_internal::<fn(&AgentRemoteDestination, &ConsentPromptCopy) -> bool>(
            provider,
            image,
            prompt,
            &mut cloned,
            None,
        )
    }

    /// Runs AI Describe with an interactive consent callback invoked when `#automation` consent
    /// has not yet been recorded for a remote provider.
    pub fn run_interactive<F>(
        &self,
        provider: &dyn AgentProvider,
        image: &RgbaImage,
        prompt: &str,
        consent: &mut AgentRemoteConsent,
        consent_prompt: F,
    ) -> Result<String, AiDescribeError>
    where
        F: FnOnce(&AgentRemoteDestination, &ConsentPromptCopy) -> bool,
    {
        self.run_internal(provider, image, prompt, consent, Some(consent_prompt))
    }

    fn run_internal<F>(
        &self,
        provider: &dyn AgentProvider,
        image: &RgbaImage,
        prompt: &str,
        consent: &mut AgentRemoteConsent,
        consent_prompt: Option<F>,
    ) -> Result<String, AiDescribeError>
    where
        F: FnOnce(&AgentRemoteDestination, &ConsentPromptCopy) -> bool,
    {
        let trimmed_prompt = prompt.trim();
        if trimmed_prompt.is_empty() {
            return Err(AiDescribeError::EmptyPrompt);
        }

        if !provider.supports_vision() {
            return Err(AiDescribeError::ProviderUnavailable(format!(
                "{} does not support image inputs required by AI Describe.",
                provider.display_name()
            )));
        }

        let jpeg_bytes =
            AgentToolImage::encode_rgba_jpeg_bytes(image, AgentToolImage::MAX_LONG_EDGE)
                .ok_or_else(|| {
                    AiDescribeError::InvalidImage(
                        "Image is empty or could not be encoded within size limits.".to_string(),
                    )
                })?;

        if let Some(dest) = provider.remote_destination()
            && !consent.is_consented(&dest, ConsentScope::Automation)
        {
            let copy = AgentRemoteConsent::prompt_copy(&dest, ConsentScope::Automation, true);
            match consent_prompt {
                Some(ask) => {
                    if ask(&dest, &copy) {
                        consent.grant(&dest, ConsentScope::Automation);
                    } else {
                        return Err(AiDescribeError::ConsentDeclined);
                    }
                }
                None => {
                    return Err(AiDescribeError::ConsentRequired {
                        destination: dest,
                        copy,
                    });
                }
            }
        }

        let mut toolbox = AutomationDescribeToolbox::new(image.width(), image.height());
        let mut req = AgentRequest::new(AgentSurface::AutomationDescribe, trimmed_prompt);
        req.image_jpeg = Some(jpeg_bytes);
        req.sends_image = true;
        req.timeout = self.timeout;

        let output = provider.run(&req, &mut toolbox)?;

        if let Some(written) = toolbox
            .written_result()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(written.to_string());
        }

        let prose_fallback = output.reply.trim();
        if !prose_fallback.is_empty() {
            return Ok(prose_fallback.to_string());
        }

        Err(AiDescribeError::EmptyResult)
    }
}
