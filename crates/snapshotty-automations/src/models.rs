use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use snapshotty_config::{
    AfterCaptureActions, AfterCaptureMatrix, AfterCaptureType, ShortcutConfig,
};
use snapshotty_core::Point;
use snapshotty_media::SensitiveCategory;
use uuid::Uuid;

// =============================================================================
// Tolerant JSON Helpers
// =============================================================================

pub(crate) fn value_or_default<T: DeserializeOwned>(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: T,
) -> T {
    obj.get(key)
        .and_then(|v| serde_json::from_value::<T>(v.clone()).ok())
        .unwrap_or(default)
}

pub(crate) fn opt_value<T: DeserializeOwned>(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<T> {
    obj.get(key)
        .and_then(|v| serde_json::from_value::<T>(v.clone()).ok())
}

// =============================================================================
// Invocations, Refs, File & Payload Kinds
// =============================================================================

/// What started an automation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutomationInvocation {
    Hotkey,
    UrlScheme,
    Cli,
    MenuBar,
    QuickAccess,
    History,
    AppIntent,
    Retry,
    FileManager,
    MenuBarDrop,
    AfterCapture,
    CaptureToolbar,
    CaptureSaved,
    ClipboardChange,
    FolderWatch,
}

impl AutomationInvocation {
    pub const ALL: [Self; 15] = [
        Self::Hotkey,
        Self::UrlScheme,
        Self::Cli,
        Self::MenuBar,
        Self::QuickAccess,
        Self::History,
        Self::AppIntent,
        Self::Retry,
        Self::FileManager,
        Self::MenuBarDrop,
        Self::AfterCapture,
        Self::CaptureToolbar,
        Self::CaptureSaved,
        Self::ClipboardChange,
        Self::FolderWatch,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Hotkey => "hotkey",
            Self::UrlScheme => "urlScheme",
            Self::Cli => "cli",
            Self::MenuBar => "menuBar",
            Self::QuickAccess => "quickAccess",
            Self::History => "history",
            Self::AppIntent => "appIntent",
            Self::Retry => "retry",
            Self::FileManager => "fileManager",
            Self::MenuBarDrop => "menuBarDrop",
            Self::AfterCapture => "afterCapture",
            Self::CaptureToolbar => "captureToolbar",
            Self::CaptureSaved => "captureSaved",
            Self::ClipboardChange => "clipboardChange",
            Self::FolderWatch => "folderWatch",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "hotkey" => Some(Self::Hotkey),
            "urlScheme" | "url_scheme" => Some(Self::UrlScheme),
            "cli" => Some(Self::Cli),
            "menuBar" | "menu_bar" => Some(Self::MenuBar),
            "quickAccess" | "quick_access" => Some(Self::QuickAccess),
            "history" => Some(Self::History),
            "appIntent" | "app_intent" | "desktopAction" => Some(Self::AppIntent),
            "retry" => Some(Self::Retry),
            "fileManager" | "file_manager" | "finder" | "nautilus" => Some(Self::FileManager),
            "menuBarDrop" | "menu_bar_drop" => Some(Self::MenuBarDrop),
            "afterCapture" | "after_capture" => Some(Self::AfterCapture),
            "captureToolbar" | "capture_toolbar" => Some(Self::CaptureToolbar),
            "captureSaved" | "capture_saved" => Some(Self::CaptureSaved),
            "clipboardChange" | "clipboard_change" => Some(Self::ClipboardChange),
            "folderWatch" | "folder_watch" => Some(Self::FolderWatch),
            _ => None,
        }
    }

    pub fn is_external(self) -> bool {
        matches!(self, Self::UrlScheme | Self::Cli | Self::AppIntent)
    }

    pub fn is_event(self) -> bool {
        matches!(
            self,
            Self::CaptureSaved | Self::ClipboardChange | Self::FolderWatch
        )
    }

    pub fn hands_in_foreign_content(self) -> bool {
        matches!(self, Self::ClipboardChange | Self::FolderWatch)
    }
}

impl Serialize for AutomationInvocation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.raw_value())
    }
}

impl<'de> Deserialize<'de> for AutomationInvocation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_raw(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown invocation: {raw}")))
    }
}

/// Reference to an automation by UUID or by display/stored name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AutomationRef {
    Id(Uuid),
    Name(String),
}

impl AutomationRef {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if let Ok(id) = Uuid::parse_str(trimmed) {
            Self::Id(id)
        } else {
            Self::Name(trimmed.to_string())
        }
    }
}

impl From<Uuid> for AutomationRef {
    fn from(id: Uuid) -> Self {
        Self::Id(id)
    }
}

impl From<&str> for AutomationRef {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl From<String> for AutomationRef {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

/// Media kind of an input/capture file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationFileKind {
    Image,
    Video,
    Gif,
}

impl AutomationFileKind {
    pub const ALL: [Self; 3] = [Self::Image, Self::Video, Self::Gif];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "image" => Some(Self::Image),
            "video" => Some(Self::Video),
            "gif" => Some(Self::Gif),
            _ => None,
        }
    }

    pub fn of(path: &Path) -> Option<Self> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())?
            .to_ascii_lowercase();
        match ext.as_str() {
            "gif" => Some(Self::Gif),
            "png" | "jpg" | "jpeg" | "webp" | "heic" | "heif" | "avif" | "bmp" | "tif" | "tiff"
            | "ico" => Some(Self::Image),
            "mp4" | "mov" | "webm" | "mkv" | "avi" | "m4v" => Some(Self::Video),
            _ => None,
        }
    }
}

/// Payload kinds flowing between pipeline steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationPayloadKind {
    Image,
    Video,
    Gif,
    Text,
    Link,
}

impl AutomationPayloadKind {
    pub const ALL: [Self; 5] = [Self::Image, Self::Video, Self::Gif, Self::Text, Self::Link];

    pub fn files() -> BTreeSet<Self> {
        BTreeSet::from([Self::Image, Self::Video, Self::Gif])
    }

    pub fn all() -> BTreeSet<Self> {
        Self::ALL.into_iter().collect()
    }

    pub fn file_kind(self) -> Option<AutomationFileKind> {
        match self {
            Self::Image => Some(AutomationFileKind::Image),
            Self::Video => Some(AutomationFileKind::Video),
            Self::Gif => Some(AutomationFileKind::Gif),
            Self::Text | Self::Link => None,
        }
    }
}

impl From<AutomationFileKind> for AutomationPayloadKind {
    fn from(kind: AutomationFileKind) -> Self {
        match kind {
            AutomationFileKind::Image => Self::Image,
            AutomationFileKind::Video => Self::Video,
            AutomationFileKind::Gif => Self::Gif,
        }
    }
}

/// UI surfaces that list eligible automations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutomationTriggerSlot {
    MenuBar,
    QuickAccess,
    History,
    External,
    FileManager,
    CaptureToolbar,
}

impl AutomationTriggerSlot {
    #[allow(non_upper_case_globals)]
    pub const Finder: Self = Self::FileManager;
}

// =============================================================================
// Sources (3 kinds + Unsupported)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationCaptureMode {
    Area,
    Fullscreen,
    ActiveWindow,
    ApplicationWindow,
    RecordingArea,
    RecordingWindow,
    Scrolling,
}

impl AutomationCaptureMode {
    pub const ALL: [Self; 7] = [
        Self::Area,
        Self::Fullscreen,
        Self::ActiveWindow,
        Self::ApplicationWindow,
        Self::RecordingArea,
        Self::RecordingWindow,
        Self::Scrolling,
    ];

    pub fn is_recording(self) -> bool {
        matches!(self, Self::RecordingArea | Self::RecordingWindow)
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Area => "area",
            Self::Fullscreen => "fullscreen",
            Self::ActiveWindow => "activeWindow",
            Self::ApplicationWindow => "applicationWindow",
            Self::RecordingArea => "recordingArea",
            Self::RecordingWindow => "recordingWindow",
            Self::Scrolling => "scrolling",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "area" => Some(Self::Area),
            "fullscreen" => Some(Self::Fullscreen),
            "activeWindow" | "active_window" => Some(Self::ActiveWindow),
            "applicationWindow" | "application_window" => Some(Self::ApplicationWindow),
            "recordingArea" | "recording_area" => Some(Self::RecordingArea),
            "recordingWindow" | "recording_window" => Some(Self::RecordingWindow),
            "scrolling" => Some(Self::Scrolling),
            _ => None,
        }
    }

    pub fn toml_token(self) -> &'static str {
        match self {
            Self::Area => "area",
            Self::Fullscreen => "fullscreen",
            Self::ActiveWindow => "active_window",
            Self::ApplicationWindow => "application_window",
            Self::RecordingArea => "recording_area",
            Self::RecordingWindow => "recording_window",
            Self::Scrolling => "scrolling",
        }
    }

    pub fn from_toml_token(token: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|m| m.toml_token() == token.trim().to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationRecordingOutput {
    #[default]
    Video,
    Gif,
}

impl AutomationRecordingOutput {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "video" => Some(Self::Video),
            "gif" => Some(Self::Gif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationCaptureSpec {
    pub mode: AutomationCaptureMode,
    #[serde(default)]
    pub save_to_export_directory: bool,
    #[serde(default)]
    pub recording_output: AutomationRecordingOutput,
}

impl AutomationCaptureSpec {
    pub fn new(mode: AutomationCaptureMode, save_to_export_directory: bool) -> Self {
        Self {
            mode,
            save_to_export_directory,
            recording_output: AutomationRecordingOutput::Video,
        }
    }

    pub fn with_recording_output(
        mode: AutomationCaptureMode,
        save_to_export_directory: bool,
        recording_output: AutomationRecordingOutput,
    ) -> Self {
        Self {
            mode,
            save_to_export_directory,
            recording_output,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationSource {
    Capture {
        mode: AutomationCaptureMode,
        save_to_export_directory: bool,
        recording_output: AutomationRecordingOutput,
    },
    Input,
    ClipboardImage,
    Unsupported(serde_json::Value),
}

impl AutomationSource {
    pub fn capture(spec: AutomationCaptureSpec) -> Self {
        Self::Capture {
            mode: spec.mode,
            save_to_export_directory: spec.save_to_export_directory,
            recording_output: spec.recording_output,
        }
    }

    pub fn capture_mode(mode: AutomationCaptureMode, save_to_export_directory: bool) -> Self {
        Self::Capture {
            mode,
            save_to_export_directory,
            recording_output: AutomationRecordingOutput::Video,
        }
    }

    pub fn capture_spec(&self) -> Option<AutomationCaptureSpec> {
        match self {
            Self::Capture {
                mode,
                save_to_export_directory,
                recording_output,
            } => Some(AutomationCaptureSpec {
                mode: *mode,
                save_to_export_directory: *save_to_export_directory,
                recording_output: *recording_output,
            }),
            _ => None,
        }
    }

    pub fn initial_payload_kinds(&self) -> BTreeSet<AutomationPayloadKind> {
        match self {
            Self::Capture {
                mode,
                recording_output,
                ..
            } => {
                if !mode.is_recording() {
                    BTreeSet::from([AutomationPayloadKind::Image])
                } else if *recording_output == AutomationRecordingOutput::Gif {
                    BTreeSet::from([AutomationPayloadKind::Gif])
                } else {
                    BTreeSet::from([AutomationPayloadKind::Video])
                }
            }
            Self::ClipboardImage => BTreeSet::from([AutomationPayloadKind::Image]),
            Self::Input | Self::Unsupported(_) => AutomationPayloadKind::files(),
        }
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }
}

impl Serialize for AutomationSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Capture {
                mode,
                save_to_export_directory,
                recording_output,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("kind".into(), serde_json::Value::String("capture".into()));
                map.insert(
                    "mode".into(),
                    serde_json::Value::String(mode.raw_value().into()),
                );
                map.insert(
                    "saveToExportDirectory".into(),
                    serde_json::Value::Bool(*save_to_export_directory),
                );
                if mode.is_recording() {
                    map.insert(
                        "recordingOutput".into(),
                        serde_json::Value::String(recording_output.raw_value().into()),
                    );
                }
                serde_json::Value::Object(map).serialize(serializer)
            }
            Self::Input => serde_json::json!({ "kind": "input" }).serialize(serializer),
            Self::ClipboardImage => {
                serde_json::json!({ "kind": "clipboardImage" }).serialize(serializer)
            }
            Self::Unsupported(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AutomationSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::Unsupported(raw));
        };
        let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) else {
            return Ok(Self::Unsupported(raw));
        };
        match kind {
            "capture" => {
                let Some(mode_str) = obj.get("mode").and_then(|v| v.as_str()) else {
                    return Ok(Self::Unsupported(raw));
                };
                let Some(mode) = AutomationCaptureMode::from_raw(mode_str) else {
                    return Ok(Self::Unsupported(raw));
                };
                let save = obj
                    .get("saveToExportDirectory")
                    .or_else(|| obj.get("save_to_export_directory"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let recording_output = obj
                    .get("recordingOutput")
                    .or_else(|| obj.get("recording_output"))
                    .and_then(|v| v.as_str())
                    .and_then(AutomationRecordingOutput::from_raw)
                    .unwrap_or(AutomationRecordingOutput::Video);
                Ok(Self::Capture {
                    mode,
                    save_to_export_directory: save,
                    recording_output,
                })
            }
            "input" => Ok(Self::Input),
            "clipboardImage" | "clipboard_image" => Ok(Self::ClipboardImage),
            _ => Ok(Self::Unsupported(raw)),
        }
    }
}

// =============================================================================
// Folder References & Event Trigger Configs
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutomationFolderRef {
    ExportDirectory,
    Bookmark(Uuid),
}

impl AutomationFolderRef {
    pub const EXPORT_TOKEN: &'static str = "export";

    pub fn token(self) -> String {
        match self {
            Self::ExportDirectory => Self::EXPORT_TOKEN.to_string(),
            Self::Bookmark(id) => id.hyphenated().to_string(),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed == Self::EXPORT_TOKEN {
            Some(Self::ExportDirectory)
        } else {
            Uuid::parse_str(trimmed).ok().map(Self::Bookmark)
        }
    }
}

impl From<Uuid> for AutomationFolderRef {
    fn from(id: Uuid) -> Self {
        Self::Bookmark(id)
    }
}

impl Serialize for AutomationFolderRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.token())
    }
}

impl<'de> Deserialize<'de> for AutomationFolderRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown folder ref: {raw}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationCaptureEventKind {
    Screenshot,
    Recording,
}

impl AutomationCaptureEventKind {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Recording => "recording",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "screenshot" => Some(Self::Screenshot),
            "recording" => Some(Self::Recording),
            _ => None,
        }
    }
}

impl From<AfterCaptureType> for AutomationCaptureEventKind {
    fn from(t: AfterCaptureType) -> Self {
        match t {
            AfterCaptureType::Screenshot => Self::Screenshot,
            AfterCaptureType::Recording => Self::Recording,
        }
    }
}

// =============================================================================
// Triggers (All 9 + Unsupported)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationTrigger {
    Hotkey(ShortcutConfig),
    MenuBar,
    QuickAccessAction,
    HistoryAction,
    FileManagerQuickAction,
    CaptureToolbar,
    CaptureSaved {
        kinds: BTreeSet<AutomationCaptureEventKind>,
    },
    ClipboardChange,
    FolderWatch {
        folder_id: Option<AutomationFolderRef>,
        folder_path: Option<String>,
    },
    Unsupported(serde_json::Value),
}

impl AutomationTrigger {
    pub fn is_event(&self) -> bool {
        matches!(
            self,
            Self::CaptureSaved { .. } | Self::ClipboardChange | Self::FolderWatch { .. }
        )
    }

    pub(crate) fn event_kind(&self) -> Option<&'static str> {
        match self {
            Self::CaptureSaved { .. } => Some("captureSaved"),
            Self::ClipboardChange => Some("clipboardChange"),
            Self::FolderWatch { .. } => Some("folderWatch"),
            _ => None,
        }
    }

    pub(crate) fn simple_kind(&self) -> Option<&'static str> {
        match self {
            Self::MenuBar => Some("menuBar"),
            Self::QuickAccessAction => Some("quickAccessAction"),
            Self::HistoryAction => Some("historyAction"),
            Self::FileManagerQuickAction => Some("fileManagerQuickAction"),
            Self::CaptureToolbar => Some("captureToolbar"),
            Self::ClipboardChange => Some("clipboardChange"),
            _ => None,
        }
    }
}

impl Serialize for AutomationTrigger {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Hotkey(shortcut) => serde_json::json!({
                "kind": "hotkey",
                "shortcut": shortcut,
            })
            .serialize(serializer),
            Self::MenuBar
            | Self::QuickAccessAction
            | Self::HistoryAction
            | Self::FileManagerQuickAction
            | Self::CaptureToolbar
            | Self::ClipboardChange => serde_json::json!({
                "kind": self.simple_kind().unwrap_or("unknown"),
            })
            .serialize(serializer),
            Self::CaptureSaved { kinds } => {
                let mut sorted: Vec<&str> = kinds.iter().map(|k| k.raw_value()).collect();
                sorted.sort_unstable();
                serde_json::json!({
                    "kind": "captureSaved",
                    "config": { "kinds": sorted },
                })
                .serialize(serializer)
            }
            Self::FolderWatch {
                folder_id,
                folder_path,
            } => {
                let mut cfg = serde_json::Map::new();
                if let Some(f) = folder_id {
                    cfg.insert("folder".into(), serde_json::Value::String(f.token()));
                }
                if let Some(p) = folder_path {
                    cfg.insert("folderPath".into(), serde_json::Value::String(p.clone()));
                }
                serde_json::json!({
                    "kind": "folderWatch",
                    "config": cfg,
                })
                .serialize(serializer)
            }
            Self::Unsupported(raw) => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AutomationTrigger {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::Unsupported(raw));
        };
        let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) else {
            return Ok(Self::Unsupported(raw));
        };
        match kind {
            "hotkey" => {
                if let Some(sc) = opt_value::<ShortcutConfig>(obj, "shortcut") {
                    Ok(Self::Hotkey(sc))
                } else {
                    Ok(Self::Unsupported(raw))
                }
            }
            "menuBar" => Ok(Self::MenuBar),
            "quickAccessAction" => Ok(Self::QuickAccessAction),
            "historyAction" => Ok(Self::HistoryAction),
            "fileManagerQuickAction" | "finderQuickAction" => Ok(Self::FileManagerQuickAction),
            "captureToolbar" => Ok(Self::CaptureToolbar),
            "clipboardChange" => Ok(Self::ClipboardChange),
            "captureSaved" => {
                let kinds = if let Some(cfg) = obj.get("config").and_then(|v| v.as_object()) {
                    if let Some(arr) = cfg.get("kinds").and_then(|v| v.as_array()) {
                        arr.iter()
                            .filter_map(|v| v.as_str())
                            .filter_map(AutomationCaptureEventKind::from_raw)
                            .collect()
                    } else {
                        BTreeSet::from([AutomationCaptureEventKind::Screenshot])
                    }
                } else {
                    BTreeSet::from([AutomationCaptureEventKind::Screenshot])
                };
                Ok(Self::CaptureSaved { kinds })
            }
            "folderWatch" => {
                let (folder_id, folder_path) =
                    if let Some(cfg) = obj.get("config").and_then(|v| v.as_object()) {
                        let f = cfg
                            .get("folder")
                            .or_else(|| cfg.get("folder_id"))
                            .and_then(|v| v.as_str())
                            .and_then(AutomationFolderRef::parse);
                        let p = cfg
                            .get("folderPath")
                            .or_else(|| cfg.get("folder_path"))
                            .and_then(|v| v.as_str())
                            .map(ToString::to_string);
                        (f, p)
                    } else {
                        (None, None)
                    };
                Ok(Self::FolderWatch {
                    folder_id,
                    folder_path,
                })
            }
            _ => Ok(Self::Unsupported(raw)),
        }
    }
}

// =============================================================================
// Step Configurations
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationLinkFormat {
    #[default]
    Url,
    Markdown,
}

impl AutomationLinkFormat {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Markdown => "markdown",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "url" => Some(Self::Url),
            "markdown" => Some(Self::Markdown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationFailurePolicy {
    #[default]
    Stop,
    Continue,
}

impl AutomationFailurePolicy {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Continue => "continue",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "stop" => Some(Self::Stop),
            "continue" => Some(Self::Continue),
            _ => None,
        }
    }
}

// --- Transform Configs ---

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationCanvasPresetConfig {
    #[serde(rename = "presetID", skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<Uuid>,
}

impl<'de> Deserialize<'de> for AutomationCanvasPresetConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let preset_id = opt_value(obj, "presetID").or_else(|| opt_value(obj, "preset_id"));
        Ok(Self { preset_id })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationResizeMode {
    #[default]
    MaxDimension,
    ScalePercent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationResizeConfig {
    pub mode: AutomationResizeMode,
    pub max_dimension: u32,
    pub scale_percent: u32,
}

impl Default for AutomationResizeConfig {
    fn default() -> Self {
        Self {
            mode: AutomationResizeMode::MaxDimension,
            max_dimension: 1600,
            scale_percent: 50,
        }
    }
}

impl AutomationResizeConfig {
    pub fn max_dimension(max_dimension: u32) -> Self {
        Self {
            mode: AutomationResizeMode::MaxDimension,
            max_dimension,
            scale_percent: 50,
        }
    }

    pub fn scale_percent(scale_percent: u32) -> Self {
        Self {
            mode: AutomationResizeMode::ScalePercent,
            max_dimension: 1600,
            scale_percent,
        }
    }

    pub fn clamped_max_dimension(&self) -> u32 {
        self.max_dimension.clamp(16, 16384)
    }

    pub fn clamped_scale_percent(&self) -> u32 {
        self.scale_percent.clamp(1, 100)
    }
}

impl<'de> Deserialize<'de> for AutomationResizeConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let mode = opt_value(obj, "mode").unwrap_or(defaults.mode);
        let max_dimension = opt_value(obj, "maxDimension")
            .or_else(|| opt_value(obj, "max_dimension"))
            .unwrap_or(defaults.max_dimension);
        let scale_percent = opt_value(obj, "scalePercent")
            .or_else(|| opt_value(obj, "scale_percent"))
            .unwrap_or(defaults.scale_percent);
        Ok(Self {
            mode,
            max_dimension,
            scale_percent,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OptimizeImageFormat {
    Original,
    Png,
    Jpeg,
    #[default]
    Webp,
    Heic,
    Avif,
}

impl OptimizeImageFormat {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Heic => "heic",
            Self::Avif => "avif",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "original" => Some(Self::Original),
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "heic" | "heif" => Some(Self::Heic),
            "avif" => Some(Self::Avif),
            _ => None,
        }
    }

    pub fn extension_for_original(self, original_ext: &str) -> &str {
        match self {
            Self::Original => {
                if original_ext.is_empty() {
                    "png"
                } else {
                    original_ext
                }
            }
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Heic => "heic",
            Self::Avif => "avif",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimizeSettings {
    pub scale_percent: u32,
    pub format: OptimizeImageFormat,
    pub quality_percent: u32,
    pub max_file_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationConvertConfig {
    pub format: OptimizeImageFormat,
    pub quality: u32,
    #[serde(rename = "maxFileSizeKB", skip_serializing_if = "Option::is_none")]
    pub max_file_size_kb: Option<u64>,
    /// Name of an optimize preset (`web`, `small-jpeg`, …) that replaces the format, quality and
    /// size limit above when set. See `snapshotty_media::OPTIMIZE_PRESETS`.
    #[serde(rename = "optimizePreset", skip_serializing_if = "Option::is_none")]
    pub optimize_preset: Option<String>,
}

impl Default for AutomationConvertConfig {
    fn default() -> Self {
        Self {
            format: OptimizeImageFormat::Webp,
            quality: 85,
            max_file_size_kb: None,
            optimize_preset: None,
        }
    }
}

impl OptimizeSettings {
    /// The settings a named optimize preset stands for.
    pub fn from_preset(preset: &snapshotty_media::OptimizePreset) -> Self {
        use snapshotty_media::QuickAccessOptimizeFormat as F;
        Self {
            scale_percent: 100,
            format: match preset.format {
                F::Original => OptimizeImageFormat::Original,
                F::Png => OptimizeImageFormat::Png,
                F::Jpeg => OptimizeImageFormat::Jpeg,
                F::Webp => OptimizeImageFormat::Webp,
                F::Heic => OptimizeImageFormat::Heic,
                F::Avif => OptimizeImageFormat::Avif,
            },
            quality_percent: preset.quality_percent,
            max_file_size_bytes: preset.max_file_kb.map(|kb| u64::from(kb) * 1024),
        }
    }
}

impl AutomationConvertConfig {
    pub fn optimize_settings(&self) -> OptimizeSettings {
        OptimizeSettings {
            scale_percent: 100,
            format: self.format,
            quality_percent: self.quality.clamp(1, 100),
            max_file_size_bytes: self.max_file_size_kb.map(|kb| kb.saturating_mul(1000)),
        }
    }
}

impl<'de> Deserialize<'de> for AutomationConvertConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let format = obj
            .get("format")
            .and_then(|v| v.as_str())
            .and_then(OptimizeImageFormat::from_raw)
            .unwrap_or(defaults.format);
        let quality = value_or_default(obj, "quality", defaults.quality);
        let max_file_size_kb =
            opt_value(obj, "maxFileSizeKB").or_else(|| opt_value(obj, "max_file_size_kb"));
        // Presets are named. A recipe from before that carries an `optimizePresetID` uuid, which
        // never pointed at anything this app has, is ignored.
        let optimize_preset = opt_value::<String>(obj, "optimizePreset")
            .or_else(|| opt_value(obj, "optimize_preset"))
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        Ok(Self {
            format,
            quality,
            max_file_size_kb,
            optimize_preset,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationOcrConfig {
    #[serde(rename = "languageIdentifier", skip_serializing_if = "Option::is_none")]
    pub language_identifier: Option<String>,
    #[serde(rename = "includeQR")]
    pub include_qr: bool,
}

impl<'de> Deserialize<'de> for AutomationOcrConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let language_identifier = opt_value(obj, "languageIdentifier")
            .or_else(|| opt_value(obj, "language_identifier"))
            .or_else(|| opt_value(obj, "language"));
        let include_qr = opt_value(obj, "includeQR")
            .or_else(|| opt_value(obj, "include_qr"))
            .unwrap_or(false);
        Ok(Self {
            language_identifier,
            include_qr,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationTranslateConfig {
    #[serde(rename = "targetLanguage", skip_serializing_if = "Option::is_none")]
    pub target_language: Option<String>,
}

impl<'de> Deserialize<'de> for AutomationTranslateConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let target_language = opt_value(obj, "targetLanguage")
            .or_else(|| opt_value(obj, "target_language"))
            .or_else(|| opt_value(obj, "target"));
        Ok(Self { target_language })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationGifConfig {
    pub fps: u32,
    pub max_width: u32,
}

impl Default for AutomationGifConfig {
    fn default() -> Self {
        Self {
            fps: 15,
            max_width: 960,
        }
    }
}

impl AutomationGifConfig {
    pub fn clamped_fps(&self) -> u32 {
        self.fps.clamp(1, 60)
    }

    pub fn clamped_max_width(&self) -> u32 {
        self.max_width.clamp(64, 4096)
    }
}

impl<'de> Deserialize<'de> for AutomationGifConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let fps = value_or_default(obj, "fps", defaults.fps);
        let max_width = opt_value(obj, "maxWidth")
            .or_else(|| opt_value(obj, "max_width"))
            .unwrap_or(defaults.max_width);
        Ok(Self { fps, max_width })
    }
}

// --- Deliver Configs ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationLinkStyle {
    #[default]
    Url,
    Markdown,
    Html,
    Bbcode,
    Custom,
}

impl AutomationLinkStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Markdown => "markdown",
            Self::Html => "html",
            Self::Bbcode => "bbcode",
            Self::Custom => "custom",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "url" => Some(Self::Url),
            "markdown" => Some(Self::Markdown),
            "html" => Some(Self::Html),
            "bbcode" => Some(Self::Bbcode),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationLinkTemplate {
    pub style: AutomationLinkStyle,
    pub custom: String,
}

impl AutomationLinkTemplate {
    pub fn new(style: AutomationLinkStyle, custom: impl Into<String>) -> Self {
        Self {
            style,
            custom: custom.into(),
        }
    }

    pub fn from_legacy(format: AutomationLinkFormat) -> Self {
        Self {
            style: match format {
                AutomationLinkFormat::Url => AutomationLinkStyle::Url,
                AutomationLinkFormat::Markdown => AutomationLinkStyle::Markdown,
            },
            custom: String::new(),
        }
    }

    pub fn template(&self) -> &str {
        match self.style {
            AutomationLinkStyle::Url => "{link}",
            AutomationLinkStyle::Markdown => "![{file.basename}]({link})",
            AutomationLinkStyle::Html => "<img src=\"{link}\" alt=\"{file.basename}\">",
            AutomationLinkStyle::Bbcode => "[img]{link}[/img]",
            AutomationLinkStyle::Custom => &self.custom,
        }
    }
}

impl<'de> Deserialize<'de> for AutomationLinkTemplate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let style = obj
            .get("style")
            .and_then(|v| v.as_str())
            .and_then(AutomationLinkStyle::from_raw)
            .unwrap_or(AutomationLinkStyle::Url);
        let custom = value_or_default(obj, "custom", String::new());
        Ok(Self { style, custom })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationTextTemplate {
    pub template: String,
}

impl AutomationTextTemplate {
    pub const DEFAULT_TEMPLATE: &'static str = "{text}";

    pub fn new(template: impl Into<String>) -> Self {
        Self {
            template: template.into(),
        }
    }

    pub fn uses_text(&self) -> bool {
        self.template.contains("{text}")
    }

    pub fn uses_link(&self) -> bool {
        self.template.contains("{link}")
    }
}

impl Default for AutomationTextTemplate {
    fn default() -> Self {
        Self {
            template: Self::DEFAULT_TEMPLATE.to_string(),
        }
    }
}

impl<'de> Deserialize<'de> for AutomationTextTemplate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let template = value_or_default(obj, "template", Self::DEFAULT_TEMPLATE.to_string());
        Ok(Self { template })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationConflictPolicy {
    #[default]
    Uniquify,
    Overwrite,
}

impl AutomationConflictPolicy {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Uniquify => "uniquify",
            Self::Overwrite => "overwrite",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "uniquify" => Some(Self::Uniquify),
            "overwrite" => Some(Self::Overwrite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationSaveToFolderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<AutomationFolderRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_path: Option<String>,
    pub name_template: String,
    pub conflict: AutomationConflictPolicy,
}

impl AutomationSaveToFolderConfig {
    pub const DEFAULT_NAME_TEMPLATE: &'static str = "{file.basename}";
}

impl Default for AutomationSaveToFolderConfig {
    fn default() -> Self {
        Self {
            folder: None,
            folder_path: None,
            name_template: Self::DEFAULT_NAME_TEMPLATE.to_string(),
            conflict: AutomationConflictPolicy::Uniquify,
        }
    }
}

impl<'de> Deserialize<'de> for AutomationSaveToFolderConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let folder = opt_value(obj, "folder");
        let folder_path = opt_value(obj, "folderPath").or_else(|| opt_value(obj, "folder_path"));
        let name_template = opt_value(obj, "nameTemplate")
            .or_else(|| opt_value(obj, "name_template"))
            .unwrap_or(defaults.name_template);
        let conflict = obj
            .get("conflict")
            .and_then(|v| v.as_str())
            .and_then(AutomationConflictPolicy::from_raw)
            .unwrap_or(AutomationConflictPolicy::Uniquify);
        Ok(Self {
            folder,
            folder_path,
            name_template,
            conflict,
        })
    }
}

// --- Integration Configs ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AutomationHttpMethod {
    #[serde(rename = "GET")]
    Get,
    #[serde(rename = "POST")]
    #[default]
    Post,
    #[serde(rename = "PUT")]
    Put,
    #[serde(rename = "PATCH")]
    Patch,
    #[serde(rename = "DELETE")]
    Delete,
}

impl AutomationHttpMethod {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "GET" => Some(Self::Get),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "DELETE" => Some(Self::Delete),
            _ => None,
        }
    }

    pub fn has_body(self) -> bool {
        !matches!(self, Self::Get | Self::Delete)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomationKeyValue {
    pub id: Uuid,
    pub name: String,
    pub value: String,
}

impl AutomationKeyValue {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            value: value.into(),
        }
    }
}

impl PartialEq for AutomationKeyValue {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.value == other.value
    }
}

impl Eq for AutomationKeyValue {}

impl Hash for AutomationKeyValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.value.hash(state);
    }
}

impl<'de> Deserialize<'de> for AutomationKeyValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::new("", ""));
        };
        let id = opt_value(obj, "id").unwrap_or_else(Uuid::new_v4);
        let name = value_or_default(obj, "name", String::new());
        let value = value_or_default(obj, "value", String::new());
        Ok(Self { id, name, value })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AutomationUploadDestination {
    #[default]
    Default,
    CustomUploader(Uuid),
}

impl AutomationUploadDestination {
    pub const DEFAULT_TOKEN: &'static str = "default";

    pub fn token(self) -> String {
        match self {
            Self::Default => Self::DEFAULT_TOKEN.to_string(),
            Self::CustomUploader(id) => id.hyphenated().to_string(),
        }
    }
}

impl Serialize for AutomationUploadDestination {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.token())
    }
}

impl<'de> Deserialize<'de> for AutomationUploadDestination {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer).unwrap_or_default();
        if let Ok(id) = Uuid::parse_str(raw.trim()) {
            Ok(Self::CustomUploader(id))
        } else {
            Ok(Self::Default)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationUploadConfig {
    pub destination: AutomationUploadDestination,
}

impl<'de> Deserialize<'de> for AutomationUploadConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let destination =
            value_or_default(obj, "destination", AutomationUploadDestination::Default);
        Ok(Self { destination })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationWebhookBodyKind {
    None,
    #[default]
    Json,
    Form,
    Multipart,
}

impl AutomationWebhookBodyKind {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Json => "json",
            Self::Form => "form",
            Self::Multipart => "multipart",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "json" => Some(Self::Json),
            "form" => Some(Self::Form),
            "multipart" => Some(Self::Multipart),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationWebhookConfig {
    pub method: AutomationHttpMethod,
    pub url: String,
    pub headers: Vec<AutomationKeyValue>,
    pub body_kind: AutomationWebhookBodyKind,
    pub json_template: String,
    pub fields: Vec<AutomationKeyValue>,
    pub file_field: String,
    pub timeout: f64,
    pub response_to_text: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_link_path: Option<String>,
}

impl Eq for AutomationWebhookConfig {}

impl AutomationWebhookConfig {
    pub const DEFAULT_JSON_TEMPLATE: &'static str = "{\"url\": \"{link}\"}";
    pub const MAX_RESPONSE_TEXT_BYTES: usize = 64 * 1024;

    pub fn clamped_timeout(&self) -> f64 {
        if self.timeout.is_finite() {
            self.timeout.clamp(1.0, 300.0)
        } else {
            30.0
        }
    }

    pub fn trimmed_response_link_path(&self) -> Option<&str> {
        self.response_link_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl Default for AutomationWebhookConfig {
    fn default() -> Self {
        Self {
            method: AutomationHttpMethod::Post,
            url: String::new(),
            headers: Vec::new(),
            body_kind: AutomationWebhookBodyKind::Json,
            json_template: Self::DEFAULT_JSON_TEMPLATE.to_string(),
            fields: Vec::new(),
            file_field: "file".to_string(),
            timeout: 30.0,
            response_to_text: false,
            response_link_path: None,
        }
    }
}

impl<'de> Deserialize<'de> for AutomationWebhookConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let method = obj
            .get("method")
            .and_then(|v| v.as_str())
            .and_then(AutomationHttpMethod::from_raw)
            .unwrap_or(defaults.method);
        let url = value_or_default(obj, "url", String::new());
        let headers = value_or_default(obj, "headers", Vec::new());
        let body_kind = obj
            .get("bodyKind")
            .or_else(|| obj.get("body_kind"))
            .and_then(|v| v.as_str())
            .and_then(AutomationWebhookBodyKind::from_raw)
            .unwrap_or(defaults.body_kind);
        let json_template = opt_value(obj, "jsonTemplate")
            .or_else(|| opt_value(obj, "json_template"))
            .unwrap_or(defaults.json_template);
        let fields = value_or_default(obj, "fields", Vec::new());
        let file_field = opt_value(obj, "fileField")
            .or_else(|| opt_value(obj, "file_field"))
            .unwrap_or(defaults.file_field);
        let timeout = value_or_default(obj, "timeout", defaults.timeout);
        let response_to_text = opt_value(obj, "responseToText")
            .or_else(|| opt_value(obj, "response_to_text"))
            .unwrap_or(false);
        let response_link_path =
            opt_value(obj, "responseLinkPath").or_else(|| opt_value(obj, "response_link_path"));
        Ok(Self {
            method,
            url,
            headers,
            body_kind,
            json_template,
            fields,
            file_field,
            timeout,
            response_to_text,
            response_link_path,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationScriptShell {
    #[default]
    Zsh,
    Bash,
    Sh,
}

impl AutomationScriptShell {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Sh => "sh",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "zsh" => Some(Self::Zsh),
            "bash" => Some(Self::Bash),
            "sh" => Some(Self::Sh),
            _ => None,
        }
    }

    pub fn executable_path(self) -> PathBuf {
        let candidates: &[&str] = match self {
            Self::Zsh => &["/bin/zsh", "/usr/bin/zsh"],
            Self::Bash => &["/bin/bash", "/usr/bin/bash"],
            Self::Sh => &["/bin/sh", "/usr/bin/sh"],
        };
        for c in candidates {
            let p = Path::new(c);
            if p.exists() {
                return p.to_path_buf();
            }
        }
        PathBuf::from(candidates[0])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationScriptOutput {
    #[default]
    Ignore,
    Text,
    Link,
    File,
}

impl AutomationScriptOutput {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Text => "text",
            Self::Link => "link",
            Self::File => "file",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ignore" => Some(Self::Ignore),
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRunScriptConfig {
    pub script: String,
    pub shell: AutomationScriptShell,
    pub use_login_shell: bool,
    pub timeout: f64,
    pub output: AutomationScriptOutput,
}

impl Eq for AutomationRunScriptConfig {}

impl AutomationRunScriptConfig {
    pub fn clamped_timeout(&self) -> f64 {
        if self.timeout.is_finite() {
            self.timeout.clamp(0.1, 600.0)
        } else {
            30.0
        }
    }
}

impl Default for AutomationRunScriptConfig {
    fn default() -> Self {
        Self {
            script: String::new(),
            shell: AutomationScriptShell::Sh,
            use_login_shell: false,
            timeout: 30.0,
            output: AutomationScriptOutput::Ignore,
        }
    }
}

impl<'de> Deserialize<'de> for AutomationRunScriptConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let script = value_or_default(obj, "script", String::new());
        let shell = obj
            .get("shell")
            .and_then(|v| v.as_str())
            .and_then(AutomationScriptShell::from_raw)
            .unwrap_or(AutomationScriptShell::Zsh);
        let use_login_shell = opt_value(obj, "useLoginShell")
            .or_else(|| opt_value(obj, "use_login_shell"))
            .unwrap_or(false);
        let timeout = value_or_default(obj, "timeout", defaults.timeout);
        let output = obj
            .get("output")
            .and_then(|v| v.as_str())
            .and_then(AutomationScriptOutput::from_raw)
            .unwrap_or(defaults.output);
        Ok(Self {
            script,
            shell,
            use_login_shell,
            timeout,
            output,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationShortcutInput {
    #[default]
    File,
    Text,
    Link,
    None,
}

impl AutomationShortcutInput {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Text => "text",
            Self::Link => "link",
            Self::None => "none",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "file" => Some(Self::File),
            "text" => Some(Self::Text),
            "link" => Some(Self::Link),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationShortcutOutput {
    #[default]
    Ignore,
    Text,
    File,
}

impl AutomationShortcutOutput {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Text => "text",
            Self::File => "file",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ignore" => Some(Self::Ignore),
            "text" => Some(Self::Text),
            "file" => Some(Self::File),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRunShortcutConfig {
    pub name: String,
    pub input: AutomationShortcutInput,
    pub output: AutomationShortcutOutput,
    pub timeout: f64,
}

pub type AutomationRunDesktopActionConfig = AutomationRunShortcutConfig;

impl Eq for AutomationRunShortcutConfig {}

impl AutomationRunShortcutConfig {
    pub fn clamped_timeout(&self) -> f64 {
        if self.timeout.is_finite() {
            self.timeout.clamp(1.0, 600.0)
        } else {
            60.0
        }
    }

    pub fn trimmed_name(&self) -> &str {
        self.name.trim()
    }
}

impl Default for AutomationRunShortcutConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            input: AutomationShortcutInput::File,
            output: AutomationShortcutOutput::Ignore,
            timeout: 60.0,
        }
    }
}

impl<'de> Deserialize<'de> for AutomationRunShortcutConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let defaults = Self::default();
        let Some(obj) = raw.as_object() else {
            return Ok(defaults);
        };
        let name = value_or_default(obj, "name", String::new());
        let input = obj
            .get("input")
            .and_then(|v| v.as_str())
            .and_then(AutomationShortcutInput::from_raw)
            .unwrap_or(defaults.input);
        let output = obj
            .get("output")
            .and_then(|v| v.as_str())
            .and_then(AutomationShortcutOutput::from_raw)
            .unwrap_or(defaults.output);
        let timeout = value_or_default(obj, "timeout", defaults.timeout);
        Ok(Self {
            name,
            input,
            output,
            timeout,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum AutomationShareService {
    #[default]
    Picker,
    AirDrop,
    Messages,
    Mail,
    Named(String),
}

impl AutomationShareService {
    pub fn token(&self) -> &str {
        match self {
            Self::Picker => "picker",
            Self::AirDrop => "airdrop",
            Self::Messages => "messages",
            Self::Mail => "mail",
            Self::Named(s) => s.as_str(),
        }
    }

    pub fn from_token(token: &str) -> Self {
        let trimmed = token.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "" | "picker" => Self::Picker,
            "airdrop" => Self::AirDrop,
            "messages" => Self::Messages,
            "mail" => Self::Mail,
            _ => Self::Named(trimmed.to_string()),
        }
    }
}

impl Serialize for AutomationShareService {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.token())
    }
}

impl<'de> Deserialize<'de> for AutomationShareService {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer).unwrap_or_default();
        Ok(Self::from_token(&s))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationShareSheetConfig {
    pub service: AutomationShareService,
}

impl<'de> Deserialize<'de> for AutomationShareSheetConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let service = value_or_default(obj, "service", AutomationShareService::Picker);
        Ok(Self { service })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationOpenInAppConfig {
    #[serde(rename = "appBundleID")]
    pub app_bundle_id: String,
    #[serde(rename = "appName")]
    pub app_name: String,
}

impl AutomationOpenInAppConfig {
    pub fn trimmed_bundle_id(&self) -> &str {
        self.app_bundle_id.trim()
    }
}

impl<'de> Deserialize<'de> for AutomationOpenInAppConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let app_bundle_id = opt_value(obj, "appBundleID")
            .or_else(|| opt_value(obj, "app_bundle_id"))
            .unwrap_or_default();
        let app_name = opt_value(obj, "appName")
            .or_else(|| opt_value(obj, "app_name"))
            .unwrap_or_default();
        Ok(Self {
            app_bundle_id,
            app_name,
        })
    }
}

// --- Control Configs (M5) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationConditionMatch {
    #[default]
    All,
    Any,
}

impl AutomationConditionMatch {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Any => "any",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "any" => Some(Self::Any),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AutomationConditionOtherwise {
    #[default]
    Stop,
    Skip(usize),
}

impl AutomationConditionOtherwise {
    pub const MAX_SKIP: usize = Automation::MAX_STEPS;

    pub fn token(self) -> String {
        match self {
            Self::Stop => "stop".to_string(),
            Self::Skip(n) => format!("skip:{n}"),
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        let raw = token.trim().to_ascii_lowercase();
        if raw == "stop" {
            Some(Self::Stop)
        } else if raw == "skip" {
            Some(Self::Skip(1))
        } else if let Some(rest) = raw.strip_prefix("skip:") {
            let count = rest.parse::<usize>().ok()?;
            if count >= 1 {
                Some(Self::Skip(count.min(Self::MAX_SKIP)))
            } else {
                None
            }
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AutomationComparison {
    #[serde(rename = "gt")]
    #[default]
    GreaterThan,
    #[serde(rename = "lt")]
    LessThan,
}

impl AutomationComparison {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::GreaterThan => "gt",
            Self::LessThan => "lt",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gt" => Some(Self::GreaterThan),
            "lt" => Some(Self::LessThan),
            _ => None,
        }
    }

    pub fn holds(self, lhs: u64, rhs: u64) -> bool {
        match self {
            Self::GreaterThan => lhs > rhs,
            Self::LessThan => lhs < rhs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationDimension {
    Width,
    Height,
    #[default]
    Longest,
}

impl AutomationDimension {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Width => "width",
            Self::Height => "height",
            Self::Longest => "longest",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "width" => Some(Self::Width),
            "height" => Some(Self::Height),
            "longest" => Some(Self::Longest),
            _ => None,
        }
    }
}

/// All 7 condition predicates (+ forward-compatible `Unsupported`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationPredicate {
    FrontmostApp {
        bundle_ids: Vec<String>,
        negate: bool,
    },
    CaptureMode(Vec<AutomationCaptureMode>),
    Invocation(Vec<AutomationInvocation>),
    FileKind(Vec<AutomationFileKind>),
    PixelSize {
        dimension: AutomationDimension,
        comparison: AutomationComparison,
        value: u32,
    },
    FileSize {
        comparison: AutomationComparison,
        bytes: u64,
    },
    HasText {
        contains: Option<String>,
    },
    Unsupported(serde_json::Value),
}

impl AutomationPredicate {
    pub const EDITABLE_TYPES: [&'static str; 7] = [
        "frontmost_app",
        "capture_mode",
        "file_kind",
        "pixel_size",
        "file_size",
        "has_text",
        "invocation",
    ];

    pub fn predicate_type(&self) -> &str {
        match self {
            Self::FrontmostApp { .. } => "frontmost_app",
            Self::CaptureMode(_) => "capture_mode",
            Self::Invocation(_) => "invocation",
            Self::FileKind(_) => "file_kind",
            Self::PixelSize { .. } => "pixel_size",
            Self::FileSize { .. } => "file_size",
            Self::HasText { .. } => "has_text",
            Self::Unsupported(raw) => raw
                .as_object()
                .and_then(|m| m.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown"),
        }
    }

    pub fn is_incomplete(&self) -> bool {
        match self {
            Self::FrontmostApp { bundle_ids, .. } => bundle_ids.is_empty(),
            Self::CaptureMode(modes) => modes.is_empty(),
            Self::Invocation(invocations) => invocations.is_empty(),
            Self::FileKind(kinds) => kinds.is_empty(),
            Self::PixelSize { .. }
            | Self::FileSize { .. }
            | Self::HasText { .. }
            | Self::Unsupported(_) => false,
        }
    }

    pub fn make_default(kind: &str) -> Option<Self> {
        match kind {
            "frontmost_app" => Some(Self::FrontmostApp {
                bundle_ids: Vec::new(),
                negate: false,
            }),
            "capture_mode" => Some(Self::CaptureMode(vec![AutomationCaptureMode::Area])),
            "invocation" => Some(Self::Invocation(vec![AutomationInvocation::Hotkey])),
            "file_kind" => Some(Self::FileKind(vec![AutomationFileKind::Image])),
            "pixel_size" => Some(Self::PixelSize {
                dimension: AutomationDimension::Longest,
                comparison: AutomationComparison::GreaterThan,
                value: 1600,
            }),
            "file_size" => Some(Self::FileSize {
                comparison: AutomationComparison::GreaterThan,
                bytes: 5_000_000,
            }),
            "has_text" => Some(Self::HasText { contains: None }),
            _ => None,
        }
    }
}

impl Serialize for AutomationPredicate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unsupported(raw) => raw.serialize(serializer),
            Self::FrontmostApp { bundle_ids, negate } => {
                let mut map = serde_json::Map::new();
                map.insert("type".into(), serde_json::json!("frontmost_app"));
                map.insert("bundleIDs".into(), serde_json::json!(bundle_ids));
                if *negate {
                    map.insert("negate".into(), serde_json::json!(true));
                }
                serde_json::Value::Object(map).serialize(serializer)
            }
            Self::CaptureMode(modes) => serde_json::json!({
                "type": "capture_mode",
                "modes": modes.iter().map(|m| m.raw_value()).collect::<Vec<_>>(),
            })
            .serialize(serializer),
            Self::Invocation(invocations) => serde_json::json!({
                "type": "invocation",
                "invocations": invocations.iter().map(|i| i.raw_value()).collect::<Vec<_>>(),
            })
            .serialize(serializer),
            Self::FileKind(kinds) => serde_json::json!({
                "type": "file_kind",
                "kinds": kinds.iter().map(|k| k.raw_value()).collect::<Vec<_>>(),
            })
            .serialize(serializer),
            Self::PixelSize {
                dimension,
                comparison,
                value,
            } => serde_json::json!({
                "type": "pixel_size",
                "dimension": dimension,
                "comparison": comparison,
                "value": value,
            })
            .serialize(serializer),
            Self::FileSize { comparison, bytes } => serde_json::json!({
                "type": "file_size",
                "comparison": comparison,
                "bytes": bytes,
            })
            .serialize(serializer),
            Self::HasText { contains } => {
                let mut map = serde_json::Map::new();
                map.insert("type".into(), serde_json::json!("has_text"));
                if let Some(c) = contains {
                    map.insert("contains".into(), serde_json::json!(c));
                }
                serde_json::Value::Object(map).serialize(serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for AutomationPredicate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::Unsupported(raw));
        };
        let pred_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match pred_type {
            "frontmost_app" => {
                let bundle_ids = opt_value(obj, "bundleIDs")
                    .or_else(|| opt_value(obj, "bundle_ids"))
                    .unwrap_or_default();
                let negate = value_or_default(obj, "negate", false);
                Ok(Self::FrontmostApp { bundle_ids, negate })
            }
            "capture_mode" => {
                let raw_list: Vec<String> = value_or_default(obj, "modes", Vec::new());
                let modes = raw_list
                    .iter()
                    .filter_map(|s| AutomationCaptureMode::from_raw(s))
                    .collect();
                Ok(Self::CaptureMode(modes))
            }
            "invocation" => {
                let raw_list: Vec<String> = value_or_default(obj, "invocations", Vec::new());
                let invocations = raw_list
                    .iter()
                    .filter_map(|s| AutomationInvocation::from_raw(s))
                    .collect();
                Ok(Self::Invocation(invocations))
            }
            "file_kind" => {
                let raw_list: Vec<String> = value_or_default(obj, "kinds", Vec::new());
                let kinds = raw_list
                    .iter()
                    .filter_map(|s| AutomationFileKind::from_raw(s))
                    .collect();
                Ok(Self::FileKind(kinds))
            }
            "pixel_size" => {
                let dimension = obj
                    .get("dimension")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationDimension::from_raw)
                    .unwrap_or(AutomationDimension::Longest);
                let comparison = obj
                    .get("comparison")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationComparison::from_raw)
                    .unwrap_or(AutomationComparison::GreaterThan);
                let value = value_or_default(obj, "value", 0);
                Ok(Self::PixelSize {
                    dimension,
                    comparison,
                    value,
                })
            }
            "file_size" => {
                let comparison = obj
                    .get("comparison")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationComparison::from_raw)
                    .unwrap_or(AutomationComparison::GreaterThan);
                let bytes = value_or_default(obj, "bytes", 0);
                Ok(Self::FileSize { comparison, bytes })
            }
            "has_text" => {
                let contains = opt_value::<String>(obj, "contains").filter(|s| !s.is_empty());
                Ok(Self::HasText { contains })
            }
            _ => Ok(Self::Unsupported(raw)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationConditionConfig {
    pub match_mode: AutomationConditionMatch,
    pub predicates: Vec<AutomationPredicate>,
    pub otherwise: AutomationConditionOtherwise,
}

impl AutomationConditionConfig {
    pub fn skip_count(&self) -> usize {
        match self.otherwise {
            AutomationConditionOtherwise::Skip(n) => n,
            AutomationConditionOtherwise::Stop => 0,
        }
    }
}

impl Serialize for AutomationConditionConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::json!({
            "match": self.match_mode,
            "predicates": self.predicates,
            "otherwise": self.otherwise.token(),
        })
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomationConditionConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let match_mode = obj
            .get("match")
            .and_then(|v| v.as_str())
            .and_then(AutomationConditionMatch::from_raw)
            .unwrap_or(AutomationConditionMatch::All);
        let predicates = value_or_default(obj, "predicates", Vec::new());
        let otherwise = obj
            .get("otherwise")
            .and_then(|v| v.as_str())
            .and_then(AutomationConditionOtherwise::from_token)
            .unwrap_or(AutomationConditionOtherwise::Stop);
        Ok(Self {
            match_mode,
            predicates,
            otherwise,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutomationRunAutomationConfig {
    #[serde(rename = "automationID", skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<Uuid>,
}

impl<'de> Deserialize<'de> for AutomationRunAutomationConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let automation_id =
            opt_value(obj, "automationID").or_else(|| opt_value(obj, "automation_id"));
        Ok(Self { automation_id })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutomationAskChoice {
    Automation(Uuid),
    ContinueRun,
    StopRun,
}

impl AutomationAskChoice {
    pub fn token(self) -> String {
        match self {
            Self::Automation(id) => id.hyphenated().to_string(),
            Self::ContinueRun => "continue".to_string(),
            Self::StopRun => "stop".to_string(),
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "continue" => Some(Self::ContinueRun),
            "stop" => Some(Self::StopRun),
            _ => Uuid::parse_str(trimmed).ok().map(Self::Automation),
        }
    }

    pub fn automation_id(self) -> Option<Uuid> {
        match self {
            Self::Automation(id) => Some(id),
            Self::ContinueRun | Self::StopRun => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationAskConfig {
    pub prompt: String,
    pub choices: Vec<AutomationAskChoice>,
}

impl AutomationAskConfig {
    pub const MAX_CHOICES: usize = 12;

    pub fn referenced_automation_ids(&self) -> Vec<Uuid> {
        self.choices
            .iter()
            .filter_map(|c| c.automation_id())
            .collect()
    }
}

impl Serialize for AutomationAskConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serde_json::Map::new();
        if !self.prompt.is_empty() {
            map.insert(
                "prompt".into(),
                serde_json::Value::String(self.prompt.clone()),
            );
        }
        let tokens: Vec<String> = self.choices.iter().map(|c| c.token()).collect();
        map.insert("choices".into(), serde_json::json!(tokens));
        serde_json::Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomationAskConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let prompt = value_or_default(obj, "prompt", String::new());
        let raw_choices: Vec<String> = value_or_default(obj, "choices", Vec::new());
        let choices = raw_choices
            .iter()
            .filter_map(|s| AutomationAskChoice::from_token(s))
            .collect();
        Ok(Self { prompt, choices })
    }
}

// --- AI Configs (M6) ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationRedactCategory {
    Emails,
    PhoneNumbers,
    Urls,
    PaymentCards,
    Credentials,
    Faces,
    People,
}

impl AutomationRedactCategory {
    pub const ALL: [Self; 7] = [
        Self::Emails,
        Self::PhoneNumbers,
        Self::Urls,
        Self::PaymentCards,
        Self::Credentials,
        Self::Faces,
        Self::People,
    ];

    pub const DEFAULTS: [Self; 4] = [
        Self::Emails,
        Self::PhoneNumbers,
        Self::PaymentCards,
        Self::Credentials,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Emails => "emails",
            Self::PhoneNumbers => "phoneNumbers",
            Self::Urls => "urls",
            Self::PaymentCards => "paymentCards",
            Self::Credentials => "credentials",
            Self::Faces => "faces",
            Self::People => "people",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "emails" => Some(Self::Emails),
            "phoneNumbers" | "phone_numbers" => Some(Self::PhoneNumbers),
            "urls" => Some(Self::Urls),
            "paymentCards" | "payment_cards" => Some(Self::PaymentCards),
            "credentials" => Some(Self::Credentials),
            "faces" => Some(Self::Faces),
            "people" => Some(Self::People),
            _ => None,
        }
    }

    pub fn is_text(self) -> bool {
        !matches!(self, Self::Faces | Self::People)
    }

    pub fn to_sensitive_category(self) -> SensitiveCategory {
        match self {
            Self::Emails => SensitiveCategory::Emails,
            Self::PhoneNumbers => SensitiveCategory::PhoneNumbers,
            Self::Urls => SensitiveCategory::Urls,
            Self::PaymentCards => SensitiveCategory::PaymentCards,
            Self::Credentials => SensitiveCategory::Credentials,
            Self::Faces => SensitiveCategory::Faces,
            Self::People => SensitiveCategory::People,
        }
    }

    pub fn from_sensitive_category(cat: SensitiveCategory) -> Self {
        match cat {
            SensitiveCategory::Emails => Self::Emails,
            SensitiveCategory::PhoneNumbers => Self::PhoneNumbers,
            SensitiveCategory::Urls => Self::Urls,
            SensitiveCategory::PaymentCards => Self::PaymentCards,
            SensitiveCategory::Credentials => Self::Credentials,
            SensitiveCategory::Faces => Self::Faces,
            SensitiveCategory::People => Self::People,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationRedactStyle {
    #[default]
    Pixelate,
    Blur,
    Solid,
}

impl AutomationRedactStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Pixelate => "pixelate",
            Self::Blur => "blur",
            Self::Solid => "solid",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pixelate" => Some(Self::Pixelate),
            "blur" => Some(Self::Blur),
            "solid" => Some(Self::Solid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutomationRedactConfig {
    pub categories: Vec<AutomationRedactCategory>,
    pub style: AutomationRedactStyle,
}

impl AutomationRedactConfig {
    pub fn new(categories: Vec<AutomationRedactCategory>, style: AutomationRedactStyle) -> Self {
        let deduped = AutomationRedactCategory::ALL
            .into_iter()
            .filter(|c| categories.contains(c))
            .collect();
        Self {
            categories: deduped,
            style,
        }
    }

    pub fn text_categories(&self) -> Vec<AutomationRedactCategory> {
        self.categories
            .iter()
            .copied()
            .filter(|c| c.is_text())
            .collect()
    }

    pub fn detects_faces(&self) -> bool {
        self.categories.contains(&AutomationRedactCategory::Faces)
    }

    pub fn detects_people(&self) -> bool {
        self.categories.contains(&AutomationRedactCategory::People)
    }
}

impl Default for AutomationRedactConfig {
    fn default() -> Self {
        Self::new(
            AutomationRedactCategory::DEFAULTS.to_vec(),
            AutomationRedactStyle::Pixelate,
        )
    }
}

impl<'de> Deserialize<'de> for AutomationRedactConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let cats = if let Some(arr) = obj.get("categories").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|v| v.as_str())
                .filter_map(AutomationRedactCategory::from_raw)
                .collect()
        } else {
            AutomationRedactCategory::DEFAULTS.to_vec()
        };
        let style = obj
            .get("style")
            .and_then(|v| v.as_str())
            .and_then(AutomationRedactStyle::from_raw)
            .unwrap_or(AutomationRedactStyle::Pixelate);
        Ok(Self::new(cats, style))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum AutomationAiProvider {
    #[default]
    Settings,
    Endpoint(Uuid),
    Cli(String),
}

impl AutomationAiProvider {
    pub fn persisted_value(&self) -> String {
        match self {
            Self::Settings => "settings".to_string(),
            Self::Endpoint(id) => format!("endpoint:{}", id.hyphenated()),
            Self::Cli(kind) => format!("cli:{kind}"),
        }
    }

    pub fn from_persisted(raw: Option<&str>) -> Self {
        let Some(val) = raw.map(str::trim) else {
            return Self::Settings;
        };
        if let Some(rest) = val.strip_prefix("endpoint:") {
            Uuid::parse_str(rest)
                .map(Self::Endpoint)
                .unwrap_or(Self::Settings)
        } else if let Some(rest) = val.strip_prefix("cli:") {
            if rest.is_empty() {
                Self::Settings
            } else {
                Self::Cli(rest.to_string())
            }
        } else {
            Self::Settings
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationAiAnnotateConfig {
    pub prompt: String,
    pub provider: AutomationAiProvider,
}

impl AutomationAiAnnotateConfig {
    pub const DEFAULT_PROMPT: &'static str = "Write concise alt text for this screenshot.";
    pub const MAX_PROMPT_LENGTH: usize = 2000;
    pub const TIMEOUT_SECONDS: u64 = 120;

    pub fn trimmed_prompt(&self) -> String {
        self.prompt
            .trim()
            .chars()
            .take(Self::MAX_PROMPT_LENGTH)
            .collect()
    }
}

impl Default for AutomationAiAnnotateConfig {
    fn default() -> Self {
        Self {
            prompt: Self::DEFAULT_PROMPT.to_string(),
            provider: AutomationAiProvider::Settings,
        }
    }
}

impl Serialize for AutomationAiAnnotateConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::json!({
            "prompt": self.prompt,
            "provider": self.provider.persisted_value(),
        })
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomationAiAnnotateConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let prompt = value_or_default(obj, "prompt", Self::DEFAULT_PROMPT.to_string());
        let provider =
            AutomationAiProvider::from_persisted(obj.get("provider").and_then(|v| v.as_str()));
        Ok(Self { prompt, provider })
    }
}

// =============================================================================
// Steps (All Step Kinds + Legacy + Unsupported)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutomationStepKind {
    // Transform
    ApplyCanvasPreset,
    Resize,
    Convert,
    StripMetadata,
    Ocr,
    Translate,
    ConvertToGif,
    // Deliver
    CopyImage,
    CopyFile,
    ShowQuickAccess,
    OpenAnnotate,
    Notify,
    Upload,
    CopyLink,
    CopyText,
    SaveToFolder,
    Reveal,
    Pin,
    // Integrations
    Webhook,
    RunScript,
    RunShortcut,
    ShareSheet,
    OpenInApp,
    // Control
    Condition,
    Stop,
    RunAutomation,
    Ask,
    // AI
    Redact,
    AiAnnotate,
    // Legacy M1
    UploadAndCopyLink,
}

impl AutomationStepKind {
    /// Alias matching Linux desktop action terminology.
    #[allow(non_upper_case_globals)]
    pub const RunDesktopAction: Self = Self::RunShortcut;

    pub const ALL: [Self; 30] = [
        Self::ApplyCanvasPreset,
        Self::Resize,
        Self::Convert,
        Self::StripMetadata,
        Self::Ocr,
        Self::Translate,
        Self::ConvertToGif,
        Self::CopyImage,
        Self::CopyFile,
        Self::ShowQuickAccess,
        Self::OpenAnnotate,
        Self::Notify,
        Self::Upload,
        Self::CopyLink,
        Self::CopyText,
        Self::SaveToFolder,
        Self::Reveal,
        Self::Pin,
        Self::Webhook,
        Self::RunScript,
        Self::RunShortcut,
        Self::ShareSheet,
        Self::OpenInApp,
        Self::Condition,
        Self::Stop,
        Self::RunAutomation,
        Self::Ask,
        Self::Redact,
        Self::AiAnnotate,
        Self::UploadAndCopyLink,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::CopyImage => "copyImage",
            Self::UploadAndCopyLink => "uploadAndCopyLink",
            Self::ShowQuickAccess => "showQuickAccess",
            Self::OpenAnnotate => "openAnnotate",
            Self::Notify => "notify",
            Self::ApplyCanvasPreset => "applyCanvasPreset",
            Self::Resize => "resize",
            Self::Convert => "convert",
            Self::StripMetadata => "stripMetadata",
            Self::Ocr => "ocr",
            Self::Translate => "translate",
            Self::ConvertToGif => "convertToGIF",
            Self::Upload => "upload",
            Self::CopyLink => "copyLink",
            Self::CopyText => "copyText",
            Self::CopyFile => "copyFile",
            Self::SaveToFolder => "saveToFolder",
            Self::Reveal => "reveal",
            Self::Pin => "pin",
            Self::Webhook => "webhook",
            Self::RunScript => "runScript",
            Self::RunShortcut => "runShortcut",
            Self::ShareSheet => "shareSheet",
            Self::OpenInApp => "openInApp",
            Self::Condition => "condition",
            Self::Stop => "stop",
            Self::RunAutomation => "runAutomation",
            Self::Ask => "ask",
            Self::Redact => "redact",
            Self::AiAnnotate => "aiAnnotate",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "copyImage" => Some(Self::CopyImage),
            "uploadAndCopyLink" => Some(Self::UploadAndCopyLink),
            "showQuickAccess" => Some(Self::ShowQuickAccess),
            "openAnnotate" => Some(Self::OpenAnnotate),
            "notify" => Some(Self::Notify),
            "applyCanvasPreset" => Some(Self::ApplyCanvasPreset),
            "resize" => Some(Self::Resize),
            "convert" => Some(Self::Convert),
            "stripMetadata" => Some(Self::StripMetadata),
            "ocr" => Some(Self::Ocr),
            "translate" => Some(Self::Translate),
            "convertToGIF" | "convertToGif" => Some(Self::ConvertToGif),
            "upload" => Some(Self::Upload),
            "copyLink" => Some(Self::CopyLink),
            "copyText" => Some(Self::CopyText),
            "copyFile" => Some(Self::CopyFile),
            "saveToFolder" => Some(Self::SaveToFolder),
            "reveal" => Some(Self::Reveal),
            "pin" => Some(Self::Pin),
            "webhook" => Some(Self::Webhook),
            "runScript" => Some(Self::RunScript),
            "runShortcut" | "runDesktopAction" => Some(Self::RunShortcut),
            "shareSheet" => Some(Self::ShareSheet),
            "openInApp" => Some(Self::OpenInApp),
            "condition" => Some(Self::Condition),
            "stop" => Some(Self::Stop),
            "runAutomation" => Some(Self::RunAutomation),
            "ask" => Some(Self::Ask),
            "redact" => Some(Self::Redact),
            "aiAnnotate" => Some(Self::AiAnnotate),
            _ => None,
        }
    }

    pub fn toml_token(self) -> &'static str {
        match self {
            Self::CopyImage => "copy_image",
            Self::UploadAndCopyLink => "upload_copy_link",
            Self::ShowQuickAccess => "show_quick_access",
            Self::OpenAnnotate => "open_annotate",
            Self::Notify => "notify",
            Self::ApplyCanvasPreset => "apply_canvas_preset",
            Self::Resize => "resize",
            Self::Convert => "convert",
            Self::StripMetadata => "strip_metadata",
            Self::Ocr => "ocr",
            Self::Translate => "translate",
            Self::ConvertToGif => "convert_to_gif",
            Self::Upload => "upload",
            Self::CopyLink => "copy_link",
            Self::CopyText => "copy_text",
            Self::CopyFile => "copy_file",
            Self::SaveToFolder => "save_to_folder",
            Self::Reveal => "reveal",
            Self::Pin => "pin",
            Self::Webhook => "webhook",
            Self::RunScript => "run_script",
            Self::RunShortcut => "run_shortcut",
            Self::ShareSheet => "share_sheet",
            Self::OpenInApp => "open_in_app",
            Self::Condition => "condition",
            Self::Stop => "stop",
            Self::RunAutomation => "run_automation",
            Self::Ask => "ask",
            Self::Redact => "redact",
            Self::AiAnnotate => "ai_annotate",
        }
    }

    pub fn from_toml_token(token: &str) -> Option<Self> {
        let lower = token.trim().to_ascii_lowercase();
        if lower == "run_desktop_action" {
            return Some(Self::RunShortcut);
        }
        Self::ALL.into_iter().find(|k| k.toml_token() == lower)
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::CopyImage => "Copy Image",
            Self::CopyFile => "Copy File",
            Self::UploadAndCopyLink => "Upload & Copy Link",
            Self::ShowQuickAccess => "Show Quick Access",
            Self::OpenAnnotate => "Open Annotate",
            Self::Notify => "Notify",
            Self::ApplyCanvasPreset => "Apply Canvas Preset",
            Self::Resize => "Resize",
            Self::Convert => "Convert",
            Self::StripMetadata => "Strip Metadata",
            Self::Ocr => "OCR",
            Self::Translate => "Translate",
            Self::ConvertToGif => "Convert to GIF",
            Self::Upload => "Upload",
            Self::CopyLink => "Copy Link",
            Self::CopyText => "Copy Text",
            Self::SaveToFolder => "Save to Folder",
            Self::Reveal => "Reveal",
            Self::Pin => "Pin",
            Self::Webhook => "Webhook",
            Self::RunScript => "Run Script",
            Self::RunShortcut => "Run Desktop Action",
            Self::ShareSheet => "Share Sheet",
            Self::OpenInApp => "Open in App",
            Self::Condition => "Condition",
            Self::Stop => "Stop",
            Self::RunAutomation => "Run Automation",
            Self::Ask => "Ask",
            Self::Redact => "Redact",
            Self::AiAnnotate => "AI Describe",
        }
    }

    pub fn is_control(self) -> bool {
        matches!(
            self,
            Self::Condition | Self::Stop | Self::RunAutomation | Self::Ask
        )
    }

    pub fn is_legacy(self) -> bool {
        self == Self::UploadAndCopyLink
    }

    pub fn default_action(self) -> AutomationStepAction {
        match self {
            Self::CopyImage => AutomationStepAction::CopyImage,
            Self::UploadAndCopyLink => {
                AutomationStepAction::UploadAndCopyLink(AutomationLinkFormat::Url)
            }
            Self::ShowQuickAccess => AutomationStepAction::ShowQuickAccess,
            Self::OpenAnnotate => AutomationStepAction::OpenAnnotate,
            Self::Notify => AutomationStepAction::Notify,
            Self::ApplyCanvasPreset => {
                AutomationStepAction::ApplyCanvasPreset(AutomationCanvasPresetConfig::default())
            }
            Self::Resize => AutomationStepAction::Resize(AutomationResizeConfig::default()),
            Self::Convert => AutomationStepAction::Convert(AutomationConvertConfig::default()),
            Self::StripMetadata => AutomationStepAction::StripMetadata,
            Self::Ocr => AutomationStepAction::Ocr(AutomationOcrConfig::default()),
            Self::Translate => {
                AutomationStepAction::Translate(AutomationTranslateConfig::default())
            }
            Self::ConvertToGif => {
                AutomationStepAction::ConvertToGif(AutomationGifConfig::default())
            }
            Self::Upload => AutomationStepAction::Upload(AutomationUploadConfig::default()),
            Self::CopyLink => AutomationStepAction::CopyLink(AutomationLinkTemplate::default()),
            Self::CopyText => AutomationStepAction::CopyText(AutomationTextTemplate::default()),
            Self::CopyFile => AutomationStepAction::CopyFile,
            Self::SaveToFolder => {
                AutomationStepAction::SaveToFolder(AutomationSaveToFolderConfig::default())
            }
            Self::Reveal => AutomationStepAction::Reveal,
            Self::Pin => AutomationStepAction::Pin,
            Self::Webhook => AutomationStepAction::Webhook(AutomationWebhookConfig::default()),
            Self::RunScript => {
                AutomationStepAction::RunScript(AutomationRunScriptConfig::default())
            }
            Self::RunShortcut => {
                AutomationStepAction::RunShortcut(AutomationRunShortcutConfig::default())
            }
            Self::ShareSheet => {
                AutomationStepAction::ShareSheet(AutomationShareSheetConfig::default())
            }
            Self::OpenInApp => {
                AutomationStepAction::OpenInApp(AutomationOpenInAppConfig::default())
            }
            Self::Condition => AutomationStepAction::Condition(AutomationConditionConfig {
                match_mode: AutomationConditionMatch::All,
                predicates: vec![AutomationPredicate::FrontmostApp {
                    bundle_ids: Vec::new(),
                    negate: false,
                }],
                otherwise: AutomationConditionOtherwise::Stop,
            }),
            Self::Stop => AutomationStepAction::Stop,
            Self::RunAutomation => {
                AutomationStepAction::RunAutomation(AutomationRunAutomationConfig::default())
            }
            Self::Ask => AutomationStepAction::Ask(AutomationAskConfig::default()),
            Self::Redact => AutomationStepAction::Redact(AutomationRedactConfig::default()),
            Self::AiAnnotate => {
                AutomationStepAction::AiAnnotate(AutomationAiAnnotateConfig::default())
            }
        }
    }
}

impl Serialize for AutomationStepKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.raw_value())
    }
}

impl<'de> Deserialize<'de> for AutomationStepKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_raw(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown step kind: {raw}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationStepAction {
    // Transform
    ApplyCanvasPreset(AutomationCanvasPresetConfig),
    Resize(AutomationResizeConfig),
    Convert(AutomationConvertConfig),
    StripMetadata,
    Ocr(AutomationOcrConfig),
    Translate(AutomationTranslateConfig),
    ConvertToGif(AutomationGifConfig),
    // Deliver
    CopyImage,
    CopyFile,
    ShowQuickAccess,
    OpenAnnotate,
    Notify,
    Upload(AutomationUploadConfig),
    CopyLink(AutomationLinkTemplate),
    CopyText(AutomationTextTemplate),
    SaveToFolder(AutomationSaveToFolderConfig),
    Reveal,
    Pin,
    // Integrations
    Webhook(AutomationWebhookConfig),
    RunScript(AutomationRunScriptConfig),
    RunShortcut(AutomationRunShortcutConfig),
    ShareSheet(AutomationShareSheetConfig),
    OpenInApp(AutomationOpenInAppConfig),
    // Control
    Condition(AutomationConditionConfig),
    Stop,
    RunAutomation(AutomationRunAutomationConfig),
    Ask(AutomationAskConfig),
    // AI
    Redact(AutomationRedactConfig),
    AiAnnotate(AutomationAiAnnotateConfig),
    // Legacy
    UploadAndCopyLink(AutomationLinkFormat),
}

impl AutomationStepAction {
    pub fn run_desktop_action(config: AutomationRunShortcutConfig) -> Self {
        Self::RunShortcut(config)
    }

    pub fn kind(&self) -> AutomationStepKind {
        match self {
            Self::ApplyCanvasPreset(_) => AutomationStepKind::ApplyCanvasPreset,
            Self::Resize(_) => AutomationStepKind::Resize,
            Self::Convert(_) => AutomationStepKind::Convert,
            Self::StripMetadata => AutomationStepKind::StripMetadata,
            Self::Ocr(_) => AutomationStepKind::Ocr,
            Self::Translate(_) => AutomationStepKind::Translate,
            Self::ConvertToGif(_) => AutomationStepKind::ConvertToGif,
            Self::CopyImage => AutomationStepKind::CopyImage,
            Self::CopyFile => AutomationStepKind::CopyFile,
            Self::ShowQuickAccess => AutomationStepKind::ShowQuickAccess,
            Self::OpenAnnotate => AutomationStepKind::OpenAnnotate,
            Self::Notify => AutomationStepKind::Notify,
            Self::Upload(_) => AutomationStepKind::Upload,
            Self::CopyLink(_) => AutomationStepKind::CopyLink,
            Self::CopyText(_) => AutomationStepKind::CopyText,
            Self::SaveToFolder(_) => AutomationStepKind::SaveToFolder,
            Self::Reveal => AutomationStepKind::Reveal,
            Self::Pin => AutomationStepKind::Pin,
            Self::Webhook(_) => AutomationStepKind::Webhook,
            Self::RunScript(_) => AutomationStepKind::RunScript,
            Self::RunShortcut(_) => AutomationStepKind::RunShortcut,
            Self::ShareSheet(_) => AutomationStepKind::ShareSheet,
            Self::OpenInApp(_) => AutomationStepKind::OpenInApp,
            Self::Condition(_) => AutomationStepKind::Condition,
            Self::Stop => AutomationStepKind::Stop,
            Self::RunAutomation(_) => AutomationStepKind::RunAutomation,
            Self::Ask(_) => AutomationStepKind::Ask,
            Self::Redact(_) => AutomationStepKind::Redact,
            Self::AiAnnotate(_) => AutomationStepKind::AiAnnotate,
            Self::UploadAndCopyLink(_) => AutomationStepKind::UploadAndCopyLink,
        }
    }

    pub fn referenced_automation_ids(&self) -> Vec<Uuid> {
        match self {
            Self::RunAutomation(cfg) => cfg.automation_id.into_iter().collect(),
            Self::Ask(cfg) => cfg.referenced_automation_ids(),
            _ => Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationStepContent {
    Action(AutomationStepAction),
    Unsupported(serde_json::Value),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationStep {
    pub id: Uuid,
    pub content: AutomationStepContent,
    pub enabled: bool,
    pub on_failure: AutomationFailurePolicy,
}

impl AutomationStep {
    pub fn new(action: AutomationStepAction) -> Self {
        Self {
            id: Uuid::new_v4(),
            content: AutomationStepContent::Action(action),
            enabled: true,
            on_failure: AutomationFailurePolicy::Stop,
        }
    }

    pub fn with_id(id: Uuid, action: AutomationStepAction) -> Self {
        Self {
            id,
            content: AutomationStepContent::Action(action),
            enabled: true,
            on_failure: AutomationFailurePolicy::Stop,
        }
    }

    pub fn unsupported(raw: serde_json::Value) -> Self {
        Self {
            id: Uuid::new_v4(),
            content: AutomationStepContent::Unsupported(raw),
            enabled: true,
            on_failure: AutomationFailurePolicy::Stop,
        }
    }

    pub fn action(&self) -> Option<&AutomationStepAction> {
        match &self.content {
            AutomationStepContent::Action(a) => Some(a),
            AutomationStepContent::Unsupported(_) => None,
        }
    }

    pub fn action_mut(&mut self) -> Option<&mut AutomationStepAction> {
        match &mut self.content {
            AutomationStepContent::Action(a) => Some(a),
            AutomationStepContent::Unsupported(_) => None,
        }
    }

    pub fn kind_label(&self) -> String {
        match &self.content {
            AutomationStepContent::Action(a) => a.kind().raw_value().to_string(),
            AutomationStepContent::Unsupported(raw) => raw
                .as_object()
                .and_then(|m| m.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
        }
    }

    /// Splits legacy `uploadAndCopyLink` into `upload` (same step ID) + `copyLink` (deterministic derived ID).
    pub fn migrated(&self) -> Vec<AutomationStep> {
        if let Some(AutomationStepAction::UploadAndCopyLink(format)) = self.action() {
            let upload = AutomationStep {
                id: self.id,
                content: AutomationStepContent::Action(AutomationStepAction::Upload(
                    AutomationUploadConfig::default(),
                )),
                enabled: self.enabled,
                on_failure: self.on_failure,
            };
            let copy = AutomationStep {
                id: Self::derived_id(self.id),
                content: AutomationStepContent::Action(AutomationStepAction::CopyLink(
                    AutomationLinkTemplate::from_legacy(*format),
                )),
                enabled: self.enabled,
                on_failure: self.on_failure,
            };
            vec![upload, copy]
        } else {
            vec![self.clone()]
        }
    }

    pub fn derived_id(id: Uuid) -> Uuid {
        let mut bytes = *id.as_bytes();
        bytes[15] ^= 0x5A;
        bytes[14] ^= 0xC3;
        Uuid::from_bytes(bytes)
    }
}

impl Serialize for AutomationStep {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let action = match &self.content {
            AutomationStepContent::Unsupported(raw) => return raw.serialize(serializer),
            AutomationStepContent::Action(a) => a,
        };
        let mut map = serde_json::Map::new();
        map.insert("id".into(), serde_json::json!(self.id));
        map.insert("kind".into(), serde_json::json!(action.kind()));

        match action {
            AutomationStepAction::UploadAndCopyLink(fmt) => {
                map.insert("format".into(), serde_json::json!(fmt));
            }
            AutomationStepAction::ApplyCanvasPreset(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Resize(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Convert(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Ocr(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Translate(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::ConvertToGif(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Upload(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::CopyLink(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::CopyText(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::SaveToFolder(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Webhook(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::RunScript(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::RunShortcut(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::ShareSheet(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::OpenInApp(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Condition(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::RunAutomation(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Ask(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::Redact(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::AiAnnotate(cfg) => {
                map.insert("config".into(), serde_json::json!(cfg));
            }
            AutomationStepAction::CopyImage
            | AutomationStepAction::CopyFile
            | AutomationStepAction::ShowQuickAccess
            | AutomationStepAction::OpenAnnotate
            | AutomationStepAction::Notify
            | AutomationStepAction::StripMetadata
            | AutomationStepAction::Reveal
            | AutomationStepAction::Pin
            | AutomationStepAction::Stop => {}
        }

        map.insert("isEnabled".into(), serde_json::json!(self.enabled));
        map.insert("onFailure".into(), serde_json::json!(self.on_failure));
        serde_json::Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomationStep {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::unsupported(raw));
        };
        let id = opt_value(obj, "id").unwrap_or_else(Uuid::new_v4);
        let enabled = opt_value(obj, "isEnabled")
            .or_else(|| opt_value(obj, "enabled"))
            .unwrap_or(true);
        let on_failure = obj
            .get("onFailure")
            .or_else(|| obj.get("on_failure"))
            .and_then(|v| v.as_str())
            .and_then(AutomationFailurePolicy::from_raw)
            .unwrap_or(AutomationFailurePolicy::Stop);

        let Some(kind_raw) = obj.get("kind").and_then(|v| v.as_str()) else {
            return Ok(Self {
                id,
                content: AutomationStepContent::Unsupported(raw),
                enabled,
                on_failure,
            });
        };
        let Some(kind) = AutomationStepKind::from_raw(kind_raw) else {
            return Ok(Self {
                id,
                content: AutomationStepContent::Unsupported(raw),
                enabled,
                on_failure,
            });
        };

        fn cfg_or_default<T: DeserializeOwned + Default>(
            obj: &serde_json::Map<String, serde_json::Value>,
        ) -> T {
            obj.get("config")
                .and_then(|v| serde_json::from_value::<T>(v.clone()).ok())
                .unwrap_or_default()
        }

        let action = match kind {
            AutomationStepKind::CopyImage => AutomationStepAction::CopyImage,
            AutomationStepKind::CopyFile => AutomationStepAction::CopyFile,
            AutomationStepKind::ShowQuickAccess => AutomationStepAction::ShowQuickAccess,
            AutomationStepKind::OpenAnnotate => AutomationStepAction::OpenAnnotate,
            AutomationStepKind::Notify => AutomationStepAction::Notify,
            AutomationStepKind::UploadAndCopyLink => {
                let fmt = obj
                    .get("format")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationLinkFormat::from_raw)
                    .unwrap_or(AutomationLinkFormat::Url);
                AutomationStepAction::UploadAndCopyLink(fmt)
            }
            AutomationStepKind::ApplyCanvasPreset => {
                AutomationStepAction::ApplyCanvasPreset(cfg_or_default(obj))
            }
            AutomationStepKind::Resize => AutomationStepAction::Resize(cfg_or_default(obj)),
            AutomationStepKind::Convert => AutomationStepAction::Convert(cfg_or_default(obj)),
            AutomationStepKind::StripMetadata => AutomationStepAction::StripMetadata,
            AutomationStepKind::Ocr => AutomationStepAction::Ocr(cfg_or_default(obj)),
            AutomationStepKind::Translate => AutomationStepAction::Translate(cfg_or_default(obj)),
            AutomationStepKind::ConvertToGif => {
                AutomationStepAction::ConvertToGif(cfg_or_default(obj))
            }
            AutomationStepKind::Upload => AutomationStepAction::Upload(cfg_or_default(obj)),
            AutomationStepKind::CopyLink => AutomationStepAction::CopyLink(cfg_or_default(obj)),
            AutomationStepKind::CopyText => AutomationStepAction::CopyText(cfg_or_default(obj)),
            AutomationStepKind::SaveToFolder => {
                AutomationStepAction::SaveToFolder(cfg_or_default(obj))
            }
            AutomationStepKind::Reveal => AutomationStepAction::Reveal,
            AutomationStepKind::Pin => AutomationStepAction::Pin,
            AutomationStepKind::Webhook => AutomationStepAction::Webhook(cfg_or_default(obj)),
            AutomationStepKind::RunScript => AutomationStepAction::RunScript(cfg_or_default(obj)),
            AutomationStepKind::RunShortcut => {
                AutomationStepAction::RunShortcut(cfg_or_default(obj))
            }
            AutomationStepKind::ShareSheet => AutomationStepAction::ShareSheet(cfg_or_default(obj)),
            AutomationStepKind::OpenInApp => AutomationStepAction::OpenInApp(cfg_or_default(obj)),
            AutomationStepKind::Condition => AutomationStepAction::Condition(cfg_or_default(obj)),
            AutomationStepKind::Stop => AutomationStepAction::Stop,
            AutomationStepKind::RunAutomation => {
                AutomationStepAction::RunAutomation(cfg_or_default(obj))
            }
            AutomationStepKind::Ask => AutomationStepAction::Ask(cfg_or_default(obj)),
            AutomationStepKind::Redact => AutomationStepAction::Redact(cfg_or_default(obj)),
            AutomationStepKind::AiAnnotate => AutomationStepAction::AiAnnotate(cfg_or_default(obj)),
        };

        Ok(Self {
            id,
            content: AutomationStepContent::Action(action),
            enabled,
            on_failure,
        })
    }
}

// =============================================================================
// Canvas Layout
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AutomationCanvasPoint {
    pub x: f64,
    pub y: f64,
}

impl Eq for AutomationCanvasPoint {}

impl AutomationCanvasPoint {
    pub const ZERO: Self = Self { x: 0.0, y: 0.0 };

    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    pub fn to_point(self) -> Point {
        Point::new(self.x, self.y)
    }
}

impl From<Point> for AutomationCanvasPoint {
    fn from(p: Point) -> Self {
        Self::new(p.x, p.y)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationCanvasLayout {
    pub positions: BTreeMap<String, AutomationCanvasPoint>,
    pub detached: Vec<Vec<AutomationStep>>,
}

impl AutomationCanvasLayout {
    pub const TRIGGER_KEY: &'static str = "trigger";
    pub const SOURCE_KEY: &'static str = "source";

    pub fn new(
        positions: BTreeMap<String, AutomationCanvasPoint>,
        detached: Vec<Vec<AutomationStep>>,
    ) -> Self {
        Self {
            positions,
            detached: detached.into_iter().filter(|c| !c.is_empty()).collect(),
        }
    }

    pub fn detached_step_count(&self) -> usize {
        self.detached.iter().map(Vec::len).sum()
    }

    pub fn normalized(&self, keeping_step_ids: &BTreeSet<Uuid>, room: usize) -> Self {
        let mut remaining = room;
        let mut chains = Vec::new();
        for chain in &self.detached {
            if remaining == 0 {
                break;
            }
            let kept: Vec<AutomationStep> = chain.iter().take(remaining).cloned().collect();
            if !kept.is_empty() {
                remaining -= kept.len();
                chains.push(kept);
            }
        }
        let mut valid_keys: BTreeSet<String> = keeping_step_ids
            .iter()
            .chain(chains.iter().flat_map(|c| c.iter().map(|s| &s.id)))
            .map(|id| id.hyphenated().to_string())
            .collect();
        // Accept both lowercase and uppercase UUID position keys on normalize
        let valid_lower: BTreeSet<String> =
            valid_keys.iter().map(|s| s.to_ascii_lowercase()).collect();
        valid_keys.insert(Self::TRIGGER_KEY.to_string());
        valid_keys.insert(Self::SOURCE_KEY.to_string());

        let positions = self
            .positions
            .iter()
            .filter(|(k, _)| {
                valid_keys.contains(*k) || valid_lower.contains(&k.to_ascii_lowercase())
            })
            .map(|(k, v)| (k.clone(), *v))
            .collect();

        Self::new(positions, chains)
    }

    pub fn remapped(&self, id_map: &BTreeMap<Uuid, Uuid>) -> Self {
        let mut moved = BTreeMap::new();
        for (key, point) in &self.positions {
            if let Ok(old_id) = Uuid::parse_str(key)
                && let Some(new_id) = id_map.get(&old_id)
            {
                moved.insert(new_id.hyphenated().to_string(), *point);
            } else {
                moved.insert(key.clone(), *point);
            }
        }
        let chains = self
            .detached
            .iter()
            .map(|chain| {
                chain
                    .iter()
                    .map(|step| {
                        let mut copy = step.clone();
                        if let Some(new_id) = id_map.get(&step.id) {
                            copy.id = *new_id;
                        }
                        copy
                    })
                    .collect()
            })
            .collect();
        Self::new(moved, chains)
    }
}

impl Serialize for AutomationCanvasLayout {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serde_json::Map::new();
        map.insert("positions".into(), serde_json::json!(self.positions));
        if !self.detached.is_empty() {
            map.insert("detached".into(), serde_json::json!(self.detached));
        }
        serde_json::Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AutomationCanvasLayout {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let Some(obj) = raw.as_object() else {
            return Ok(Self::default());
        };
        let positions = value_or_default(obj, "positions", BTreeMap::new());
        let raw_chains: Vec<Vec<AutomationStep>> = value_or_default(obj, "detached", Vec::new());
        let detached = raw_chains
            .into_iter()
            .map(|chain| {
                chain
                    .into_iter()
                    .flat_map(|s| s.migrated())
                    .collect::<Vec<_>>()
            })
            .filter(|c| !c.is_empty())
            .collect();
        Ok(Self {
            positions,
            detached,
        })
    }
}

// =============================================================================
// Automation (Schema v2)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Automation {
    pub id: Uuid,
    pub name: String,
    pub symbol: Option<String>,
    pub preset_id: Option<String>,
    pub enabled: bool,
    pub triggers: Vec<AutomationTrigger>,
    pub source: AutomationSource,
    pub steps: Vec<AutomationStep>,
    pub external_invocation: bool,
    pub allow_external_code: bool,
    pub needs_review: bool,
    pub schema_version: u32,
    pub canvas: Option<AutomationCanvasLayout>,
}

impl Automation {
    pub const CURRENT_SCHEMA_VERSION: u32 = 2;
    pub const MAX_NAME_LENGTH: usize = 60;
    pub const MAX_STEPS: usize = 20;
    pub const DEFAULT_NAME: &'static str = "Automation";

    pub fn new(
        name: impl Into<String>,
        source: AutomationSource,
        steps: Vec<AutomationStep>,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            symbol: None,
            preset_id: None,
            enabled: true,
            triggers: Vec::new(),
            source,
            steps,
            external_invocation: false,
            allow_external_code: false,
            needs_review: false,
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            canvas: None,
        }
    }

    pub fn hotkey(&self) -> Option<&ShortcutConfig> {
        for t in &self.triggers {
            if let AutomationTrigger::Hotkey(sc) = t {
                return Some(sc);
            }
        }
        None
    }

    pub fn set_hotkey(&mut self, shortcut: Option<ShortcutConfig>) {
        self.triggers
            .retain(|t| !matches!(t, AutomationTrigger::Hotkey(_)));
        if let Some(sc) = shortcut {
            self.triggers.insert(0, AutomationTrigger::Hotkey(sc));
        }
    }

    pub fn shows_in_menu_bar(&self) -> bool {
        self.triggers.contains(&AutomationTrigger::MenuBar)
    }

    pub fn set_shows_in_menu_bar(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::MenuBar, on);
    }

    pub fn shows_in_quick_access(&self) -> bool {
        self.triggers
            .contains(&AutomationTrigger::QuickAccessAction)
    }

    pub fn set_shows_in_quick_access(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::QuickAccessAction, on);
    }

    pub fn shows_in_history(&self) -> bool {
        self.triggers.contains(&AutomationTrigger::HistoryAction)
    }

    pub fn set_shows_in_history(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::HistoryAction, on);
    }

    pub fn shows_in_file_manager(&self) -> bool {
        self.triggers
            .contains(&AutomationTrigger::FileManagerQuickAction)
    }

    pub fn set_shows_in_file_manager(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::FileManagerQuickAction, on);
    }

    pub fn shows_in_capture_toolbar(&self) -> bool {
        self.triggers.contains(&AutomationTrigger::CaptureToolbar)
    }

    pub fn set_shows_in_capture_toolbar(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::CaptureToolbar, on);
    }

    pub fn capture_event(&self) -> Option<&BTreeSet<AutomationCaptureEventKind>> {
        for t in &self.triggers {
            if let AutomationTrigger::CaptureSaved { kinds } = t {
                return Some(kinds);
            }
        }
        None
    }

    pub fn set_capture_event(&mut self, kinds: Option<BTreeSet<AutomationCaptureEventKind>>) {
        let replacement = kinds
            .filter(|k| !k.is_empty())
            .map(|kinds| AutomationTrigger::CaptureSaved { kinds });
        self.replace_event("captureSaved", replacement);
    }

    pub fn runs_on_clipboard_change(&self) -> bool {
        self.triggers.contains(&AutomationTrigger::ClipboardChange)
    }

    pub fn set_runs_on_clipboard_change(&mut self, on: bool) {
        self.set_simple_trigger(AutomationTrigger::ClipboardChange, on);
    }

    pub fn folder_watch(&self) -> Option<(Option<AutomationFolderRef>, Option<&str>)> {
        for t in &self.triggers {
            if let AutomationTrigger::FolderWatch {
                folder_id,
                folder_path,
            } = t
            {
                return Some((*folder_id, folder_path.as_deref()));
            }
        }
        None
    }

    pub fn set_folder_watch(
        &mut self,
        folder: Option<(Option<AutomationFolderRef>, Option<String>)>,
    ) {
        let replacement = folder.map(|(folder_id, folder_path)| AutomationTrigger::FolderWatch {
            folder_id,
            folder_path,
        });
        self.replace_event("folderWatch", replacement);
    }

    pub fn has_event_triggers(&self) -> bool {
        self.triggers.iter().any(AutomationTrigger::is_event)
    }

    fn set_simple_trigger(&mut self, trigger: AutomationTrigger, on: bool) {
        if on {
            if !self.triggers.contains(&trigger) {
                self.triggers.push(trigger);
            }
        } else {
            self.triggers.retain(|t| t != &trigger);
        }
    }

    fn replace_event(&mut self, kind: &str, replacement: Option<AutomationTrigger>) {
        if let Some(idx) = self
            .triggers
            .iter()
            .position(|t| t.event_kind() == Some(kind))
        {
            if let Some(rep) = replacement {
                self.triggers[idx] = rep;
            } else {
                self.triggers.remove(idx);
            }
        } else if let Some(rep) = replacement {
            self.triggers.push(rep);
        }
    }

    pub fn capture_spec(&self) -> Option<AutomationCaptureSpec> {
        self.source.capture_spec()
    }

    pub fn starts_capture(&self) -> bool {
        self.capture_spec().is_some()
    }

    pub fn runs_without_input(&self) -> bool {
        self.starts_capture() || self.source == AutomationSource::ClipboardImage
    }

    pub fn has_unsupported_source(&self) -> bool {
        self.source.is_unsupported()
    }

    pub fn active_actions(&self) -> Vec<&AutomationStepAction> {
        self.steps
            .iter()
            .filter(|s| s.enabled)
            .filter_map(|s| s.action())
            .collect()
    }

    pub fn contains_step(&self, kind: AutomationStepKind) -> bool {
        self.active_actions().iter().any(|a| a.kind() == kind)
    }

    pub fn is_system_default(&self) -> bool {
        self.system_capture_type().is_some()
    }

    pub fn system_capture_type(&self) -> Option<AfterCaptureType> {
        AutomationSystemDefault::capture_type(self.preset_id.as_deref())
    }

    pub fn is_customized_system_default(&self) -> bool {
        let Some(t) = self.system_capture_type() else {
            return false;
        };
        AutomationSystemDefault::project(self, t).is_none()
    }

    pub fn display_name(&self) -> &str {
        if let Some(t) = self.system_capture_type()
            && self.name == AutomationSystemDefault::stored_name(t)
        {
            return AutomationSystemDefault::stored_name(t);
        }
        if let Some(pid) = &self.preset_id
            && let Some(preset) = AutomationPreset::from_id(pid)
            && self.name == preset.stored_name()
        {
            return preset.stored_name();
        }
        &self.name
    }

    /// Converts legacy `uploadAndCopyLink` steps into `upload` + `copyLink` and bumps schema to 2.
    pub fn migrated(&self) -> Self {
        let mut copy = self.clone();
        copy.steps = self.steps.iter().flat_map(|s| s.migrated()).collect();
        copy.schema_version = copy.schema_version.max(Self::CURRENT_SCHEMA_VERSION);
        copy
    }

    /// Sanitizes name, step cap, canvas layout, system-default invariants, and valid triggers.
    pub fn normalized(&self) -> Self {
        let mut copy = self.migrated();
        let trimmed = copy.name.trim();
        copy.name = if trimmed.is_empty() {
            Self::DEFAULT_NAME.to_string()
        } else {
            trimmed.chars().take(Self::MAX_NAME_LENGTH).collect()
        };

        if copy.steps.len() > Self::MAX_STEPS {
            copy.steps.truncate(Self::MAX_STEPS);
        }

        if let Some(canvas) = &copy.canvas {
            let kept_ids: BTreeSet<Uuid> = copy.steps.iter().map(|s| s.id).collect();
            let room = Self::MAX_STEPS.saturating_sub(copy.steps.len());
            let layout = canvas.normalized(&kept_ids, room);
            copy.canvas = if layout.positions.is_empty() && layout.detached.is_empty() {
                None
            } else {
                Some(layout)
            };
        }

        if !copy.is_system_default() && !copy.steps.iter().any(|s| s.action().is_some()) {
            copy.steps
                .insert(0, AutomationStep::new(AutomationStepAction::CopyImage));
        }

        if copy.is_system_default() {
            copy.triggers.clear();
            copy.enabled = true;
            copy.external_invocation = false;
            copy.allow_external_code = false;
            return copy;
        }

        if !copy.external_invocation {
            copy.allow_external_code = false;
        }

        let mut kept_hotkey = false;
        let mut seen_simple = BTreeSet::new();
        let needs_input = !copy.runs_without_input() && !copy.has_unsupported_source();
        let old_triggers = std::mem::take(&mut copy.triggers);
        copy.triggers = old_triggers
            .into_iter()
            .filter(|trigger| match trigger {
                AutomationTrigger::Hotkey(_) => {
                    if needs_input || kept_hotkey {
                        false
                    } else {
                        kept_hotkey = true;
                        true
                    }
                }
                AutomationTrigger::MenuBar if needs_input => false,
                AutomationTrigger::MenuBar
                | AutomationTrigger::QuickAccessAction
                | AutomationTrigger::HistoryAction
                | AutomationTrigger::FileManagerQuickAction
                | AutomationTrigger::CaptureToolbar
                | AutomationTrigger::ClipboardChange => {
                    seen_simple.insert(trigger.simple_kind().unwrap_or("").to_string())
                }
                AutomationTrigger::CaptureSaved { kinds } => {
                    !kinds.is_empty()
                        && seen_simple.insert(trigger.event_kind().unwrap_or("").to_string())
                }
                AutomationTrigger::FolderWatch { .. } => {
                    seen_simple.insert(trigger.event_kind().unwrap_or("").to_string())
                }
                AutomationTrigger::Unsupported(_) => true,
            })
            .collect();

        copy
    }

    /// Removes a step and shrinks any enclosing `Condition` `skip(n)` range.
    pub fn remove_step(&mut self, index: usize) {
        if index >= self.steps.len() {
            return;
        }
        for (cond_idx, step) in self.steps.iter_mut().enumerate().take(index) {
            if let Some(AutomationStepAction::Condition(cfg)) = step.action_mut()
                && let AutomationConditionOtherwise::Skip(count) = cfg.otherwise
                && index <= cond_idx + count
                && count > 1
            {
                cfg.otherwise = AutomationConditionOtherwise::Skip(count - 1);
            }
        }
        self.steps.remove(index);
    }

    /// Inserts a step and expands any enclosing `Condition` `skip(n)` range.
    pub fn insert_step(&mut self, step: AutomationStep, index: usize) {
        let idx = index.min(self.steps.len());
        for (cond_idx, existing) in self.steps.iter_mut().enumerate().take(idx) {
            if let Some(AutomationStepAction::Condition(cfg)) = existing.action_mut()
                && let AutomationConditionOtherwise::Skip(count) = cfg.otherwise
                && idx <= cond_idx + count
            {
                cfg.otherwise = AutomationConditionOtherwise::Skip(
                    (count + 1).min(AutomationConditionOtherwise::MAX_SKIP),
                );
            }
        }
        self.steps.insert(idx, step);
    }
}

impl Serialize for Automation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serde_json::Map::new();
        map.insert("id".into(), serde_json::json!(self.id));
        map.insert("name".into(), serde_json::json!(self.name));
        if let Some(sym) = &self.symbol {
            map.insert("symbol".into(), serde_json::json!(sym));
        }
        map.insert("isEnabled".into(), serde_json::json!(self.enabled));
        map.insert("triggers".into(), serde_json::json!(self.triggers));
        map.insert("source".into(), serde_json::json!(self.source));
        let migrated_steps: Vec<AutomationStep> =
            self.steps.iter().flat_map(|s| s.migrated()).collect();
        map.insert("steps".into(), serde_json::json!(migrated_steps));
        map.insert(
            "externalInvocation".into(),
            serde_json::json!(self.external_invocation),
        );
        if let Some(pid) = &self.preset_id {
            map.insert("presetID".into(), serde_json::json!(pid));
        }
        map.insert(
            "schemaVersion".into(),
            serde_json::json!(self.schema_version.max(Self::CURRENT_SCHEMA_VERSION)),
        );
        if self.needs_review {
            map.insert("needsReview".into(), serde_json::json!(true));
        }
        if self.allow_external_code {
            map.insert("allowExternalCode".into(), serde_json::json!(true));
        }
        if let Some(canvas) = &self.canvas {
            map.insert("canvas".into(), serde_json::json!(canvas));
        }
        serde_json::Value::Object(map).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Automation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        let obj = raw
            .as_object()
            .ok_or_else(|| serde::de::Error::custom("Automation must be a JSON object"))?;
        let id: Uuid = obj
            .get("id")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .ok_or_else(|| serde::de::Error::custom("Automation missing valid id"))?;
        let source_val = obj
            .get("source")
            .cloned()
            .ok_or_else(|| serde::de::Error::custom("Automation missing source"))?;
        let source: AutomationSource =
            serde_json::from_value(source_val).map_err(serde::de::Error::custom)?;

        let name = value_or_default(obj, "name", String::new());
        let symbol = opt_value(obj, "symbol");
        let enabled = opt_value(obj, "isEnabled")
            .or_else(|| opt_value(obj, "enabled"))
            .unwrap_or(true);
        let triggers = value_or_default(obj, "triggers", Vec::new());
        let steps: Vec<AutomationStep> = value_or_default(obj, "steps", Vec::new());
        let external_invocation = opt_value(obj, "externalInvocation")
            .or_else(|| opt_value(obj, "external_invocation"))
            .unwrap_or(false);
        let preset_id = opt_value(obj, "presetID").or_else(|| opt_value(obj, "preset_id"));
        let schema_version = opt_value(obj, "schemaVersion")
            .or_else(|| opt_value(obj, "schema_version"))
            .unwrap_or(1);
        let needs_review = opt_value(obj, "needsReview")
            .or_else(|| opt_value(obj, "needs_review"))
            .unwrap_or(false);
        let allow_external_code = opt_value(obj, "allowExternalCode")
            .or_else(|| opt_value(obj, "allow_external_code"))
            .unwrap_or(false);
        let canvas = opt_value(obj, "canvas");

        let mut auto = Self {
            id,
            name,
            symbol,
            preset_id,
            enabled,
            triggers,
            source,
            steps,
            external_invocation,
            allow_external_code,
            needs_review,
            schema_version,
            canvas,
        };

        if auto.schema_version < Self::CURRENT_SCHEMA_VERSION
            || auto.steps.iter().any(|s| {
                s.action()
                    .is_some_and(|a| a.kind() == AutomationStepKind::UploadAndCopyLink)
            })
        {
            auto = auto.migrated();
        }
        Ok(auto)
    }
}

// =============================================================================
// Built-in User Presets (All 8) & Gallery Personas
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AutomationPreset {
    #[serde(rename = "quick-copy")]
    QuickCopy,
    #[serde(rename = "cloud-share")]
    CloudShare,
    #[serde(rename = "docs-shot")]
    DocsShot,
    #[serde(rename = "gif-share")]
    GifShare,
    #[serde(rename = "translate-snip")]
    TranslateSnip,
    #[serde(rename = "share-menu")]
    ShareMenu,
    #[serde(rename = "design-router")]
    DesignRouter,
    #[serde(rename = "safe-share")]
    SafeShare,
}

impl AutomationPreset {
    pub const ALL: [Self; 8] = [
        Self::QuickCopy,
        Self::CloudShare,
        Self::DocsShot,
        Self::GifShare,
        Self::TranslateSnip,
        Self::ShareMenu,
        Self::DesignRouter,
        Self::SafeShare,
    ];

    pub const DESIGN_APP_BUNDLE_IDS: [&'static str; 2] =
        ["com.figma.Desktop", "com.bohemiancoding.sketch3"];
    pub const DOCS_SHOT_MARKDOWN: &'static str = "![{file.basename}]({saved.relativeURL})";

    pub fn id(self) -> &'static str {
        match self {
            Self::QuickCopy => "quick-copy",
            Self::CloudShare => "cloud-share",
            Self::DocsShot => "docs-shot",
            Self::GifShare => "gif-share",
            Self::TranslateSnip => "translate-snip",
            Self::ShareMenu => "share-menu",
            Self::DesignRouter => "design-router",
            Self::SafeShare => "safe-share",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id.trim())
    }

    pub fn stored_name(self) -> &'static str {
        match self {
            Self::QuickCopy => "Quick Copy",
            Self::CloudShare => "Cloud Share",
            Self::DocsShot => "Docs Shot",
            Self::GifShare => "GIF Share",
            Self::TranslateSnip => "Translate Snip",
            Self::ShareMenu => "Share Menu",
            Self::DesignRouter => "Design Router",
            Self::SafeShare => "Safe Share",
        }
    }

    pub fn symbol(self) -> &'static str {
        match self {
            Self::QuickCopy => "doc.on.clipboard",
            Self::CloudShare => "link",
            Self::DocsShot => "doc.richtext",
            Self::GifShare => "photo.stack",
            Self::TranslateSnip => "character.bubble",
            Self::ShareMenu => "list.bullet.rectangle",
            Self::DesignRouter => "arrow.triangle.branch",
            Self::SafeShare => "eye.slash.circle",
        }
    }

    pub fn persona(self) -> AutomationRecipePersona {
        match self {
            Self::QuickCopy | Self::CloudShare | Self::ShareMenu => {
                AutomationRecipePersona::Sharing
            }
            Self::DocsShot | Self::DesignRouter => AutomationRecipePersona::DocsAndDesign,
            Self::GifShare => AutomationRecipePersona::Support,
            Self::TranslateSnip => AutomationRecipePersona::Reading,
            Self::SafeShare => AutomationRecipePersona::Privacy,
        }
    }

    pub fn gallery_description(self) -> &'static str {
        match self {
            Self::QuickCopy => "Capture an area, copy the image, and notify.",
            Self::CloudShare => {
                "Capture an area, copy the image, upload, copy the link, and notify."
            }
            Self::DocsShot => {
                "Capture active window with canvas preset, resize to 1600px WebP, save to docs folder, and copy Markdown."
            }
            Self::GifShare => "Record an area as GIF, upload, copy the link, and notify.",
            Self::TranslateSnip => "Capture an area, run OCR, translate text, copy it, and notify.",
            Self::ShareMenu => "Capture an area and choose Quick Copy, Cloud Share, or Docs Shot.",
            Self::DesignRouter => {
                "Route Figma/Sketch captures to a design folder and others to Export."
            }
            Self::SafeShare => {
                "Redact sensitive info locally before uploading and copying the link."
            }
        }
    }

    /// Order used when seeding so `ShareMenu`'s Ask choices resolve to already-created presets.
    pub fn creation_order() -> Vec<Self> {
        let mut order: Vec<Self> = Self::ALL
            .into_iter()
            .filter(|p| *p != Self::ShareMenu)
            .collect();
        order.push(Self::ShareMenu);
        order
    }

    pub fn make_automation<F>(&self, resolve_preset: F) -> Automation
    where
        F: Fn(AutomationPreset) -> Option<Uuid>,
    {
        let mut enabled = true;
        let (source, steps) = match self {
            Self::QuickCopy => (
                AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
                vec![
                    AutomationStep::new(AutomationStepAction::CopyImage),
                    AutomationStep::new(AutomationStepAction::Notify),
                ],
            ),
            Self::CloudShare => (
                AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
                vec![
                    AutomationStep::new(AutomationStepAction::CopyImage),
                    AutomationStep::new(AutomationStepAction::Upload(
                        AutomationUploadConfig::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::CopyLink(
                        AutomationLinkTemplate::new(AutomationLinkStyle::Url, ""),
                    )),
                    AutomationStep::new(AutomationStepAction::Notify),
                ],
            ),
            Self::DocsShot => {
                enabled = false;
                (
                    AutomationSource::capture_mode(AutomationCaptureMode::ActiveWindow, false),
                    vec![
                        AutomationStep::new(AutomationStepAction::ApplyCanvasPreset(
                            AutomationCanvasPresetConfig::default(),
                        )),
                        AutomationStep::new(AutomationStepAction::Resize(
                            AutomationResizeConfig::max_dimension(1600),
                        )),
                        AutomationStep::new(AutomationStepAction::Convert(
                            AutomationConvertConfig {
                                format: OptimizeImageFormat::Webp,
                                quality: 85,
                                max_file_size_kb: None,
                                optimize_preset: None,
                            },
                        )),
                        AutomationStep::new(AutomationStepAction::SaveToFolder(
                            AutomationSaveToFolderConfig {
                                folder: None,
                                folder_path: None,
                                name_template: "{date}-{appName}".to_string(),
                                conflict: AutomationConflictPolicy::Uniquify,
                            },
                        )),
                        AutomationStep::new(AutomationStepAction::CopyText(
                            AutomationTextTemplate::new(Self::DOCS_SHOT_MARKDOWN),
                        )),
                        AutomationStep::new(AutomationStepAction::Notify),
                    ],
                )
            }
            Self::GifShare => (
                AutomationSource::Capture {
                    mode: AutomationCaptureMode::RecordingArea,
                    save_to_export_directory: false,
                    recording_output: AutomationRecordingOutput::Gif,
                },
                vec![
                    AutomationStep::new(AutomationStepAction::Upload(
                        AutomationUploadConfig::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::CopyLink(
                        AutomationLinkTemplate::new(AutomationLinkStyle::Url, ""),
                    )),
                    AutomationStep::new(AutomationStepAction::Notify),
                ],
            ),
            Self::TranslateSnip => (
                AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
                vec![
                    AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
                    AutomationStep::new(AutomationStepAction::Translate(
                        AutomationTranslateConfig::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::CopyText(
                        AutomationTextTemplate::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::Notify),
                ],
            ),
            Self::ShareMenu => {
                let choices = [Self::QuickCopy, Self::CloudShare, Self::DocsShot]
                    .into_iter()
                    .filter_map(&resolve_preset)
                    .map(AutomationAskChoice::Automation)
                    .collect();
                (
                    AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
                    vec![AutomationStep::new(AutomationStepAction::Ask(
                        AutomationAskConfig {
                            prompt: String::new(),
                            choices,
                        },
                    ))],
                )
            }
            Self::DesignRouter => {
                enabled = false;
                (
                    AutomationSource::capture_mode(AutomationCaptureMode::ActiveWindow, false),
                    vec![
                        AutomationStep::new(AutomationStepAction::Condition(
                            AutomationConditionConfig {
                                match_mode: AutomationConditionMatch::All,
                                predicates: vec![AutomationPredicate::FrontmostApp {
                                    bundle_ids: Self::DESIGN_APP_BUNDLE_IDS
                                        .iter()
                                        .map(|s| (*s).to_string())
                                        .collect(),
                                    negate: false,
                                }],
                                otherwise: AutomationConditionOtherwise::Skip(3),
                            },
                        )),
                        AutomationStep::new(AutomationStepAction::SaveToFolder(
                            AutomationSaveToFolderConfig {
                                folder: None,
                                folder_path: None,
                                name_template: "{appName}/{datetime}".to_string(),
                                conflict: AutomationConflictPolicy::Uniquify,
                            },
                        )),
                        AutomationStep::new(AutomationStepAction::Notify),
                        AutomationStep::new(AutomationStepAction::Stop),
                        AutomationStep::new(AutomationStepAction::SaveToFolder(
                            AutomationSaveToFolderConfig {
                                folder: Some(AutomationFolderRef::ExportDirectory),
                                folder_path: None,
                                name_template: AutomationSaveToFolderConfig::DEFAULT_NAME_TEMPLATE
                                    .to_string(),
                                conflict: AutomationConflictPolicy::Uniquify,
                            },
                        )),
                        AutomationStep::new(AutomationStepAction::Notify),
                    ],
                )
            }
            Self::SafeShare => (
                AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
                vec![
                    AutomationStep::new(AutomationStepAction::Redact(
                        AutomationRedactConfig::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::Upload(
                        AutomationUploadConfig::default(),
                    )),
                    AutomationStep::new(AutomationStepAction::CopyLink(
                        AutomationLinkTemplate::new(AutomationLinkStyle::Url, ""),
                    )),
                    AutomationStep::new(AutomationStepAction::Notify),
                ],
            ),
        };

        Automation {
            id: Uuid::new_v4(),
            name: self.stored_name().to_string(),
            symbol: Some(self.symbol().to_string()),
            preset_id: Some(self.id().to_string()),
            enabled,
            triggers: vec![
                AutomationTrigger::QuickAccessAction,
                AutomationTrigger::HistoryAction,
            ],
            source,
            steps,
            external_invocation: false,
            allow_external_code: false,
            needs_review: false,
            schema_version: Automation::CURRENT_SCHEMA_VERSION,
            canvas: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutomationRecipePersona {
    Sharing,
    DocsAndDesign,
    Support,
    Reading,
    Privacy,
}

impl AutomationRecipePersona {
    pub const ALL: [Self; 5] = [
        Self::Sharing,
        Self::DocsAndDesign,
        Self::Support,
        Self::Reading,
        Self::Privacy,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Sharing => "Sharing",
            Self::DocsAndDesign => "Docs & Design",
            Self::Support => "Support",
            Self::Reading => "Reading",
            Self::Privacy => "Privacy",
        }
    }

    pub fn presets(self) -> Vec<AutomationPreset> {
        AutomationPreset::ALL
            .into_iter()
            .filter(|p| p.persona() == self)
            .collect()
    }
}

// =============================================================================
// M6 System Default Automations & Bidirectional Matrix Projection
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AfterCaptureAction {
    Save,
    CopyFile,
    ShowQuickAccess,
    OpenAnnotate,
}

impl AfterCaptureAction {
    pub const ALL: [Self; 4] = [
        Self::Save,
        Self::CopyFile,
        Self::ShowQuickAccess,
        Self::OpenAnnotate,
    ];
}

pub struct AutomationSystemDefault;

impl AutomationSystemDefault {
    pub const PRESET_PREFIX: &'static str = "system-default-";
    pub const SCREENSHOT_ID: Uuid = Uuid::from_u128(0x5A1D0000_0000_4000_8000_000000000001);
    pub const RECORDING_ID: Uuid = Uuid::from_u128(0x5A1D0000_0000_4000_8000_000000000002);

    pub fn id(capture_type: AfterCaptureType) -> Uuid {
        match capture_type {
            AfterCaptureType::Screenshot => Self::SCREENSHOT_ID,
            AfterCaptureType::Recording => Self::RECORDING_ID,
        }
    }

    pub fn preset_id(capture_type: AfterCaptureType) -> &'static str {
        match capture_type {
            AfterCaptureType::Screenshot => "system-default-screenshot",
            AfterCaptureType::Recording => "system-default-recording",
        }
    }

    pub fn capture_type(preset_id: Option<&str>) -> Option<AfterCaptureType> {
        match preset_id? {
            "system-default-screenshot" => Some(AfterCaptureType::Screenshot),
            "system-default-recording" => Some(AfterCaptureType::Recording),
            _ => None,
        }
    }

    pub fn stored_name(capture_type: AfterCaptureType) -> &'static str {
        match capture_type {
            AfterCaptureType::Screenshot => "Default after screenshot",
            AfterCaptureType::Recording => "Default after recording",
        }
    }

    pub fn actions_for_type(capture_type: AfterCaptureType) -> &'static [AfterCaptureAction] {
        match capture_type {
            AfterCaptureType::Screenshot => &[
                AfterCaptureAction::Save,
                AfterCaptureAction::CopyFile,
                AfterCaptureAction::ShowQuickAccess,
                AfterCaptureAction::OpenAnnotate,
            ],
            AfterCaptureType::Recording => &[
                AfterCaptureAction::Save,
                AfterCaptureAction::CopyFile,
                AfterCaptureAction::ShowQuickAccess,
            ],
        }
    }

    pub fn default_matrix(capture_type: AfterCaptureType) -> AfterCaptureActions {
        let mut actions = AfterCaptureActions::default();
        if capture_type == AfterCaptureType::Recording {
            actions.open_annotate = false;
        }
        actions
    }

    pub fn matrix_from_config(
        matrix: &AfterCaptureMatrix,
        capture_type: AfterCaptureType,
    ) -> AfterCaptureActions {
        match capture_type {
            AfterCaptureType::Screenshot => matrix.screenshot.clone(),
            AfterCaptureType::Recording => {
                let mut rec = matrix.recording.clone();
                rec.open_annotate = false;
                rec
            }
        }
    }

    /// Step kinds in exact legacy post-capture execution order: `copyFile` -> `showQuickAccess` -> `openAnnotate`.
    pub fn step_kinds(
        capture_type: AfterCaptureType,
        matrix: &AfterCaptureActions,
    ) -> Vec<AutomationStepKind> {
        let mut kinds = Vec::new();
        if matrix.copy_file {
            kinds.push(AutomationStepKind::CopyFile);
        }
        if matrix.quick_access {
            kinds.push(AutomationStepKind::ShowQuickAccess);
        }
        if capture_type == AfterCaptureType::Screenshot && matrix.open_annotate {
            kinds.push(AutomationStepKind::OpenAnnotate);
        }
        kinds
    }

    pub fn source(capture_type: AfterCaptureType, save: bool) -> AutomationSource {
        match capture_type {
            AfterCaptureType::Screenshot => {
                AutomationSource::capture_mode(AutomationCaptureMode::Area, save)
            }
            AfterCaptureType::Recording => {
                AutomationSource::capture_mode(AutomationCaptureMode::RecordingArea, save)
            }
        }
    }

    /// Builds a system default automation from `matrix`, reusing step IDs by kind if `previous` is provided.
    pub fn make(
        capture_type: AfterCaptureType,
        matrix: &AfterCaptureActions,
        reusing: Option<&Automation>,
    ) -> Automation {
        let mut previous_ids = BTreeMap::new();
        if let Some(prev) = reusing {
            for step in &prev.steps {
                if let Some(action) = step.action() {
                    previous_ids.entry(action.kind()).or_insert(step.id);
                }
            }
        }

        let steps = Self::step_kinds(capture_type, matrix)
            .into_iter()
            .map(|kind| {
                let id = previous_ids
                    .get(&kind)
                    .copied()
                    .unwrap_or_else(Uuid::new_v4);
                AutomationStep::with_id(id, kind.default_action())
            })
            .collect();

        Automation {
            id: Self::id(capture_type),
            name: reusing
                .map(|p| p.name.clone())
                .unwrap_or_else(|| Self::stored_name(capture_type).to_string()),
            symbol: Some(
                match capture_type {
                    AfterCaptureType::Screenshot => "camera.viewfinder",
                    AfterCaptureType::Recording => "record.circle",
                }
                .to_string(),
            ),
            preset_id: Some(Self::preset_id(capture_type).to_string()),
            enabled: true,
            triggers: Vec::new(),
            source: Self::source(capture_type, matrix.save),
            steps,
            external_invocation: false,
            allow_external_code: false,
            needs_review: false,
            schema_version: Automation::CURRENT_SCHEMA_VERSION,
            canvas: reusing.and_then(|p| p.canvas.clone()),
        }
    }

    /// Exact simple-mode projection: returns `Some(matrix)` iff `automation.steps` strictly match
    /// the matrix-generated steps (exact order, all enabled, no duplicates or extra step kinds).
    pub fn project(
        automation: &Automation,
        capture_type: AfterCaptureType,
    ) -> Option<AfterCaptureActions> {
        let spec = automation.capture_spec()?;
        let mut matrix = Self::lenient_matrix(automation, capture_type);
        matrix.save = spec.save_to_export_directory;
        let expected = Self::step_kinds(capture_type, &matrix);
        if automation.steps.len() != expected.len() {
            return None;
        }
        for (step, exp_kind) in automation.steps.iter().zip(expected.iter()) {
            if !step.enabled {
                return None;
            }
            if step.action().map(AutomationStepAction::kind) != Some(*exp_kind) {
                return None;
            }
        }
        Some(matrix)
    }

    /// Best-effort matrix view for any default automation (including custom pipelines).
    pub fn lenient_matrix(
        automation: &Automation,
        capture_type: AfterCaptureType,
    ) -> AfterCaptureActions {
        let kinds: BTreeSet<AutomationStepKind> = automation
            .active_actions()
            .into_iter()
            .map(AutomationStepAction::kind)
            .collect();
        AfterCaptureActions {
            save: automation
                .capture_spec()
                .map(|s| s.save_to_export_directory)
                .unwrap_or(true),
            copy_file: kinds.contains(&AutomationStepKind::CopyFile)
                || kinds.contains(&AutomationStepKind::CopyImage),
            quick_access: kinds.contains(&AutomationStepKind::ShowQuickAccess),
            open_annotate: capture_type == AfterCaptureType::Screenshot
                && kinds.contains(&AutomationStepKind::OpenAnnotate),
        }
    }

    /// Flips a single matrix cell on `automation`. Simple pipelines rebuild in canonical matrix order;
    /// custom pipelines only add/enable or remove steps of that kind.
    pub fn setting_matrix_cell(
        action: AfterCaptureAction,
        enabled: bool,
        automation: &Automation,
        capture_type: AfterCaptureType,
    ) -> Automation {
        if let Some(mut matrix) = Self::project(automation, capture_type) {
            match action {
                AfterCaptureAction::Save => matrix.save = enabled,
                AfterCaptureAction::CopyFile => matrix.copy_file = enabled,
                AfterCaptureAction::ShowQuickAccess => matrix.quick_access = enabled,
                AfterCaptureAction::OpenAnnotate => {
                    if capture_type == AfterCaptureType::Screenshot {
                        matrix.open_annotate = enabled;
                    }
                }
            }
            return Self::make(capture_type, &matrix, Some(automation));
        }

        let mut copy = automation.clone();
        match action {
            AfterCaptureAction::Save => {
                if let Some(mut spec) = copy.capture_spec() {
                    spec.save_to_export_directory = enabled;
                    copy.source = AutomationSource::capture(spec);
                }
            }
            AfterCaptureAction::CopyFile
            | AfterCaptureAction::ShowQuickAccess
            | AfterCaptureAction::OpenAnnotate => {
                if action == AfterCaptureAction::OpenAnnotate
                    && capture_type != AfterCaptureType::Screenshot
                {
                    return copy;
                }
                let kind = match action {
                    AfterCaptureAction::CopyFile => AutomationStepKind::CopyFile,
                    AfterCaptureAction::ShowQuickAccess => AutomationStepKind::ShowQuickAccess,
                    AfterCaptureAction::OpenAnnotate => AutomationStepKind::OpenAnnotate,
                    AfterCaptureAction::Save => unreachable!(),
                };
                let matches = |step: &AutomationStep| -> bool {
                    let Some(k) = step.action().map(AutomationStepAction::kind) else {
                        return false;
                    };
                    k == kind
                        || (kind == AutomationStepKind::CopyFile
                            && k == AutomationStepKind::CopyImage)
                };
                if enabled {
                    if let Some(idx) = copy.steps.iter().position(&matches) {
                        copy.steps[idx].enabled = true;
                    } else {
                        let pos = match kind {
                            AutomationStepKind::CopyFile => 0,
                            AutomationStepKind::ShowQuickAccess => copy
                                .steps
                                .iter()
                                .position(|s| {
                                    s.action().map(AutomationStepAction::kind)
                                        == Some(AutomationStepKind::OpenAnnotate)
                                })
                                .unwrap_or(copy.steps.len()),
                            _ => copy.steps.len(),
                        };
                        copy.steps
                            .insert(pos, AutomationStep::new(kind.default_action()));
                    }
                } else {
                    copy.steps.retain(|s| !matches(s));
                }
            }
        }
        copy
    }

    /// Applies runtime capture flags (`skip_quick_access` drops `ShowQuickAccess`,
    /// `pin_to_screen` inserts `Pin` right before `OpenAnnotate` for screenshots).
    pub fn runtime_steps(
        steps: &[AutomationStep],
        capture_type: AfterCaptureType,
        pin_to_screen: bool,
        skip_quick_access: bool,
    ) -> Vec<AutomationStep> {
        let mut result = steps.to_vec();
        if skip_quick_access {
            result.retain(|s| {
                s.action().map(AutomationStepAction::kind)
                    != Some(AutomationStepKind::ShowQuickAccess)
            });
        }
        if pin_to_screen && capture_type == AfterCaptureType::Screenshot {
            let idx = result
                .iter()
                .position(|s| {
                    s.enabled
                        && s.action().map(AutomationStepAction::kind)
                            == Some(AutomationStepKind::OpenAnnotate)
                })
                .unwrap_or(result.len());
            result.insert(idx, AutomationStep::new(AutomationStepAction::Pin));
        }
        result
    }

    /// Reference legacy matrix execution effects in order, for dual-run parity verification.
    pub fn legacy_effects(
        capture_type: AfterCaptureType,
        matrix: &AfterCaptureActions,
        pin_to_screen: bool,
        skip_quick_access: bool,
    ) -> Vec<AutomationStepKind> {
        let mut effects = Vec::new();
        if matrix.copy_file {
            effects.push(AutomationStepKind::CopyFile);
        }
        if !skip_quick_access && matrix.quick_access {
            effects.push(AutomationStepKind::ShowQuickAccess);
        }
        if capture_type == AfterCaptureType::Screenshot && pin_to_screen {
            effects.push(AutomationStepKind::Pin);
        }
        if capture_type == AfterCaptureType::Screenshot && matrix.open_annotate {
            effects.push(AutomationStepKind::OpenAnnotate);
        }
        effects
    }

    /// Effective enabled step kinds of `steps` (`CopyImage` normalized to `CopyFile`).
    pub fn effects(steps: &[AutomationStep]) -> Vec<AutomationStepKind> {
        steps
            .iter()
            .filter(|s| s.enabled)
            .filter_map(|s| {
                let kind = s.action()?.kind();
                Some(if kind == AutomationStepKind::CopyImage {
                    AutomationStepKind::CopyFile
                } else {
                    kind
                })
            })
            .collect()
    }
}

impl fmt::Display for AutomationStepKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.raw_value())
    }
}
