use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use thiserror::Error;

pub const PROTOCOL_VERSION: &str = "1.1";
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
pub const AGENT_SESSION_ENV_KEY: &str = "SNAPSHOTTY_AGENT_SESSION";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliErrorCode {
    InvalidArguments,
    UnknownMethod,
    PermissionDenied,
    OnboardingIncomplete,
    TargetNotFound,
    AppUnavailable,
    LaunchTimeout,
    Disabled,
    Busy,
    VersionMismatch,
    NotAuthorized,
    #[serde(other)]
    Internal,
}

impl CliErrorCode {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Internal => 1,
            Self::InvalidArguments => 2,
            Self::PermissionDenied | Self::OnboardingIncomplete => 3,
            Self::TargetNotFound => 4,
            Self::AppUnavailable
            | Self::LaunchTimeout
            | Self::Disabled
            | Self::Busy
            | Self::VersionMismatch
            | Self::UnknownMethod => 5,
            Self::NotAuthorized => 7,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
#[error("{code:?}: {message}")]
pub struct CliError {
    pub code: CliErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl CliError {
    pub fn new(code: CliErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CliRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl CliRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliImageFormat {
    Png,
    Jpeg,
    Webp,
    Heic,
    Avif,
}

impl CliImageFormat {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "heic" | "heif" => Some(Self::Heic),
            "avif" => Some(Self::Avif),
            _ => None,
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Heic => "heic",
            Self::Avif => "avif",
        }
    }

    pub fn accepts_quality(self) -> bool {
        matches!(self, Self::Jpeg | Self::Heic | Self::Avif)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureOptions {
    pub format: CliImageFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_dimension: Option<u32>,
    pub show_cursor: bool,
    pub window_shadow: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            format: CliImageFormat::Png,
            quality: None,
            max_dimension: None,
            show_cursor: false,
            window_shadow: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DisplaySelector {
    Id(u32),
    Named(DisplayNamedSelector),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayNamedSelector {
    Main,
    All,
}

impl DisplaySelector {
    pub fn parse_arg(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "main" => Some(Self::Named(DisplayNamedSelector::Main)),
            "all" => Some(Self::Named(DisplayNamedSelector::All)),
            other => other.parse::<u32>().ok().map(Self::Id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AppWindowQuery {
    pub app: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum WindowSelector {
    Id { id: u32 },
    App(AppWindowQuery),
    Active { active: bool },
}

impl<'de> Deserialize<'de> for WindowSelector {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let val = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = val.as_object() else {
            return Err(serde::de::Error::custom("WindowSelector must be an object"));
        };
        if let Some(id_val) = obj.get("id") {
            if obj.len() != 1 {
                return Err(serde::de::Error::custom(
                    "WindowSelector::Id accepts only 'id'",
                ));
            }
            let id = serde_json::from_value::<u32>(id_val.clone())
                .map_err(|_| serde::de::Error::custom("WindowSelector 'id' must be u32"))?;
            return Ok(WindowSelector::Id { id });
        }
        if let Some(active_val) = obj.get("active") {
            if obj.len() != 1 {
                return Err(serde::de::Error::custom(
                    "WindowSelector::Active accepts only 'active'",
                ));
            }
            let active = active_val
                .as_bool()
                .ok_or_else(|| serde::de::Error::custom("'active' must be a boolean"))?;
            if !active {
                return Err(serde::de::Error::custom(
                    "WindowSelector::Active requires active = true",
                ));
            }
            return Ok(WindowSelector::Active { active: true });
        }
        let q: AppWindowQuery = serde_json::from_value(val)
            .map_err(|e| serde::de::Error::custom(format!("Invalid AppWindowQuery: {e}")))?;
        if q.app.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "WindowSelector::App requires a non-empty 'app'",
            ));
        }
        Ok(WindowSelector::App(q))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureScreenParams {
    pub display: DisplaySelector,
    pub options: CaptureOptions,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureWindowParams {
    pub window: WindowSelector,
    pub options: CaptureOptions,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureAreaParams {
    pub rect: CliRect,
    pub options: CaptureOptions,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListWindowsParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default)]
    pub include_offscreen: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliDisplay {
    pub id: u32,
    pub name: String,
    pub frame: CliRect,
    pub scale: f64,
    pub is_main: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliWindowOwner {
    pub name: String,
    #[serde(
        rename = "bundleID",
        alias = "bundleId",
        skip_serializing_if = "Option::is_none"
    )]
    pub bundle_id: Option<String>,
    pub pid: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliWindow {
    pub id: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub app: CliWindowOwner,
    pub frame: CliRect,
    #[serde(
        rename = "displayID",
        alias = "displayId",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_id: Option<u32>,
    pub is_on_screen: bool,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliApp {
    pub name: String,
    #[serde(
        rename = "bundleID",
        alias = "bundleId",
        skip_serializing_if = "Option::is_none"
    )]
    pub bundle_id: Option<String>,
    pub pid: i32,
    pub window_count: usize,
    pub is_active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliDisplayList {
    pub displays: Vec<CliDisplay>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliWindowList {
    pub windows: Vec<CliWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAppList {
    pub apps: Vec<CliApp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliCapturedFile {
    pub path: String,
    pub format: CliImageFormat,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub bytes: u64,
    #[serde(
        rename = "displayID",
        alias = "displayId",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<CliWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_candidates: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliCaptureResult {
    pub files: Vec<CliCapturedFile>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliVideoFormat {
    Mov,
    Mp4,
}

impl CliVideoFormat {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "mov" => Some(Self::Mov),
            "mp4" => Some(Self::Mp4),
            _ => None,
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Mp4 => "mp4",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliVideoQuality {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingOptions {
    pub format: CliVideoFormat,
    pub quality: CliVideoQuality,
    pub fps: u32,
    pub show_cursor: bool,
    pub system_audio: bool,
    pub microphone: bool,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            format: CliVideoFormat::Mp4,
            quality: CliVideoQuality::High,
            fps: 30,
            show_cursor: true,
            system_audio: false,
            microphone: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRecordingOutput {
    pub path: String,
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordScreenParams {
    pub display: DisplaySelector,
    pub options: RecordingOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CliRecordingOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordWindowParams {
    pub window: WindowSelector,
    pub options: RecordingOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CliRecordingOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordAreaParams {
    pub rect: CliRect,
    pub options: RecordingOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CliRecordingOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordStopParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliRecordingState {
    Paused,
    Stopping,
    #[serde(other)]
    Recording,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRecordingInfo {
    pub id: String,
    pub state: CliRecordingState,
    pub format: CliVideoFormat,
    pub rect: CliRect,
    #[serde(
        rename = "displayID",
        alias = "displayId",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<CliWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_candidates: Option<usize>,
    pub elapsed_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CliRecordingOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRecordingStatus {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<CliRecordingInfo>,
    pub interactive_recording_active: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRecordedFile {
    pub path: String,
    pub format: CliVideoFormat,
    pub width: u32,
    pub height: u32,
    pub duration_seconds: f64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRecordingResult {
    pub id: String,
    pub file: CliRecordedFile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<CliRecordingOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAutomationSummary {
    pub id: String,
    pub name: String,
    pub source: String,
    pub steps: Vec<String>,
    pub enabled: bool,
    pub external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAutomationList {
    pub automations: Vec<CliAutomationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAutomationRunParams {
    #[serde(rename = "ref", alias = "refId")]
    pub ref_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CliAutomationRunState {
    Cancelled,
    #[serde(other)]
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliAutomationRunResult {
    pub run_id: String,
    pub automation_id: String,
    pub state: CliAutomationRunState,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub message: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolsParams {
    pub session: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolList {
    pub tools: Vec<AgentToolDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCallParams {
    pub session: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentImage {
    pub mime_type: String,
    pub base64: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCallResult {
    pub text: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<AgentImage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusPermission {
    Granted,
    Denied,
    #[serde(other)]
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusAuthorization {
    Allowed,
    Denied,
    #[serde(other)]
    Undetermined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliStatus {
    pub app_version: String,
    pub cli_enabled: bool,
    pub onboarding_completed: bool,
    pub screen_recording_permission: StatusPermission,
    pub authorization: StatusAuthorization,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloRequest {
    pub protocol_version: String,
    pub client_pid: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelloResponse {
    pub protocol_version: String,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_build: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireResponse {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CliError>,
}

impl WireResponse {
    pub fn ok(id: u64, result: serde_json::Value) -> Self {
        Self {
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: CliError) -> Self {
        Self {
            id,
            result: None,
            error: Some(error),
        }
    }
}

pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, payload: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("frame exceeds {MAX_FRAME_BYTES} byte limit"),
        ));
    }
    let len = (bytes.len() as u32).to_be_bytes();
    writer.write_all(&len)?;
    writer.write_all(&bytes)?;
    writer.flush()
}

pub fn read_frame<R: Read, T: for<'de> Deserialize<'de>>(reader: &mut R) -> std::io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_frame_round_trip_and_exit_codes() {
        let req = WireRequest {
            id: 42,
            method: "system.status".into(),
            params: serde_json::json!({}),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).unwrap();
        let decoded: WireRequest = read_frame(&mut &buf[..]).unwrap();
        assert_eq!(decoded, req);
        assert_eq!(CliErrorCode::NotAuthorized.exit_code(), 7);
        assert_eq!(CliErrorCode::TargetNotFound.exit_code(), 4);
    }

    #[test]
    fn automation_run_uses_ref_and_strict_window_selector() {
        let p = CliAutomationRunParams {
            ref_id: "my-auto".into(),
            files: None,
        };
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["ref"], "my-auto");
        assert!(v.get("refId").is_none());

        assert!(serde_json::from_str::<WindowSelector>(r#"{"active":false}"#).is_err());
        assert!(serde_json::from_str::<WindowSelector>(r#"{"id":5,"extra":1}"#).is_err());
        assert_eq!(
            serde_json::from_str::<WindowSelector>(r#"{"id":5}"#).unwrap(),
            WindowSelector::Id { id: 5 }
        );
        assert_eq!(
            serde_json::from_str::<WindowSelector>(r#"{"active":true}"#).unwrap(),
            WindowSelector::Active { active: true }
        );
    }
}
