use crate::shortcuts::{
    AnnotationToolType, ModifierMask, QuickAccessActionKind, ShortcutConfig, ShortcutPreferences,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use snapshotty_core::{
    AppLanguage, CaptureOutputNaming, Color, ColorPickerFormat, Point, Rect, SnapshottyPaths,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use uuid::Uuid;

pub const MAX_CUSTOM_UPLOADERS: usize = 20;

// =============================================================================
// Enums & Auxiliary Models
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MenuBarIconStyle {
    #[default]
    Default,
    CameraViewfinder,
    CameraFill,
    Scissors,
    PhotoOnRectangle,
    Custom,
}

impl MenuBarIconStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::CameraViewfinder => "cameraViewfinder",
            Self::CameraFill => "cameraFill",
            Self::Scissors => "scissors",
            Self::PhotoOnRectangle => "photoOnRectangle",
            Self::Custom => "custom",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "default" => Some(Self::Default),
            "cameraViewfinder" => Some(Self::CameraViewfinder),
            "cameraFill" => Some(Self::CameraFill),
            "scissors" => Some(Self::Scissors),
            "photoOnRectangle" => Some(Self::PhotoOnRectangle),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MenuBarItemKind {
    CaptureArea,
    CaptureAreaAnnotate,
    CaptureApplication,
    CaptureFullscreen,
    CaptureActiveWindow,
    ScrollingCapture,
    #[serde(rename = "captureOCR")]
    CaptureOcr,
    CaptureTranslate,
    CaptureSmartElement,
    CaptureObjectCutout,
    CaptureDelayed,
    CaptureDelayedFullscreen,
    Automations,
    RecordArea,
    RecordScreen,
    RecordApplication,
    OpenAnnotate,
    CombineImages,
    PickColor,
    MeasureScreen,
    EditVideo,
    CloudUploads,
    OpenHistory,
    ShortcutList,
    CheckForUpdates,
}

impl MenuBarItemKind {
    pub const ALL: [Self; 25] = [
        Self::CaptureArea,
        Self::CaptureAreaAnnotate,
        Self::CaptureApplication,
        Self::CaptureFullscreen,
        Self::CaptureActiveWindow,
        Self::ScrollingCapture,
        Self::CaptureOcr,
        Self::CaptureTranslate,
        Self::CaptureSmartElement,
        Self::CaptureObjectCutout,
        Self::CaptureDelayed,
        Self::CaptureDelayedFullscreen,
        Self::Automations,
        Self::RecordArea,
        Self::RecordScreen,
        Self::RecordApplication,
        Self::OpenAnnotate,
        Self::CombineImages,
        Self::PickColor,
        Self::MeasureScreen,
        Self::EditVideo,
        Self::CloudUploads,
        Self::OpenHistory,
        Self::ShortcutList,
        Self::CheckForUpdates,
    ];

    pub fn is_customizable(self) -> bool {
        self != Self::CheckForUpdates
    }

    pub fn default_order() -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|k| k.is_customizable())
            .collect()
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::CaptureArea => "captureArea",
            Self::CaptureAreaAnnotate => "captureAreaAnnotate",
            Self::CaptureApplication => "captureApplication",
            Self::CaptureFullscreen => "captureFullscreen",
            Self::CaptureActiveWindow => "captureActiveWindow",
            Self::ScrollingCapture => "scrollingCapture",
            Self::CaptureOcr => "captureOCR",
            Self::CaptureTranslate => "captureTranslate",
            Self::CaptureSmartElement => "captureSmartElement",
            Self::CaptureObjectCutout => "captureObjectCutout",
            Self::CaptureDelayed => "captureDelayed",
            Self::CaptureDelayedFullscreen => "captureDelayedFullscreen",
            Self::Automations => "automations",
            Self::RecordArea => "recordArea",
            Self::RecordScreen => "recordScreen",
            Self::RecordApplication => "recordApplication",
            Self::OpenAnnotate => "openAnnotate",
            Self::CombineImages => "combineImages",
            Self::PickColor => "pickColor",
            Self::MeasureScreen => "measureScreen",
            Self::EditVideo => "editVideo",
            Self::CloudUploads => "cloudUploads",
            Self::OpenHistory => "openHistory",
            Self::ShortcutList => "shortcutList",
            Self::CheckForUpdates => "checkForUpdates",
        }
    }

    pub fn from_raw(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.raw_value() == s.trim())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ImageFormatOption {
    #[default]
    Png,
    Jpeg,
    Webp,
    Heic,
    Avif,
}

impl ImageFormatOption {
    pub const ALL: [Self; 5] = [Self::Png, Self::Jpeg, Self::Webp, Self::Heic, Self::Avif];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Heic => "heic",
            Self::Avif => "avif",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpeg" | "jpg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "heic" => Some(Self::Heic),
            "avif" => Some(Self::Avif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardImageContentOption {
    #[default]
    ImageAndFile,
    ImageOnly,
}

impl ClipboardImageContentOption {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::ImageAndFile => "image_and_file",
            Self::ImageOnly => "image_only",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "image_and_file" => Some(Self::ImageAndFile),
            "image_only" => Some(Self::ImageOnly),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MagnifierSizeOption {
    Small,
    #[default]
    Medium,
    Large,
}

impl MagnifierSizeOption {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" => Some(Self::Large),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MeasureUnit {
    #[default]
    Points,
    Pixels,
}

impl MeasureUnit {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Points => "points",
            Self::Pixels => "pixels",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "points" => Some(Self::Points),
            "pixels" => Some(Self::Pixels),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MeasureAxis {
    #[default]
    Both,
    Horizontal,
    Vertical,
}

impl MeasureAxis {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "both" => Some(Self::Both),
            "horizontal" => Some(Self::Horizontal),
            "vertical" => Some(Self::Vertical),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AfterCaptureType {
    #[default]
    Screenshot,
    Recording,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AfterCaptureActions {
    pub save: bool,
    pub quick_access: bool,
    pub copy_file: bool,
    pub open_annotate: bool,
}

impl Default for AfterCaptureActions {
    fn default() -> Self {
        Self {
            save: true,
            quick_access: true,
            copy_file: true,
            open_annotate: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AfterCaptureMatrix {
    pub screenshot: AfterCaptureActions,
    pub recording: AfterCaptureActions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureToolbarBuiltin {
    Screenshot,
    Copy,
    Save,
    Upload,
    Pin,
    Annotate,
    Ocr,
    Record,
    Gif,
    Scroll,
}

impl CaptureToolbarBuiltin {
    pub const ALL: [Self; 10] = [
        Self::Screenshot,
        Self::Copy,
        Self::Save,
        Self::Upload,
        Self::Pin,
        Self::Annotate,
        Self::Ocr,
        Self::Record,
        Self::Gif,
        Self::Scroll,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Copy => "copy",
            Self::Save => "save",
            Self::Upload => "upload",
            Self::Pin => "pin",
            Self::Annotate => "annotate",
            Self::Ocr => "ocr",
            Self::Record => "record",
            Self::Gif => "gif",
            Self::Scroll => "scroll",
        }
    }

    pub fn from_raw(s: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|b| b.raw_value() == s.trim().to_ascii_lowercase())
    }

    pub fn default_accelerator(self) -> Option<&'static str> {
        match self {
            Self::Screenshot => None,
            Self::Copy => Some("C"),
            Self::Save => Some("S"),
            Self::Upload => Some("U"),
            Self::Pin => Some("P"),
            Self::Annotate => Some("A"),
            Self::Ocr => Some("T"),
            Self::Record => Some("R"),
            Self::Gif => Some("G"),
            Self::Scroll => Some("L"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "camelCase")]
pub enum CaptureToolbarItem {
    Builtin(CaptureToolbarBuiltin),
    Automation(Uuid),
}

impl CaptureToolbarItem {
    pub fn token(&self) -> String {
        match self {
            Self::Builtin(b) => b.raw_value().to_string(),
            Self::Automation(id) => format!("automation:{}", id.hyphenated()),
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        let trimmed = token.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("automation:") {
            let uuid = Uuid::parse_str(rest).ok()?;
            Some(Self::Automation(uuid))
        } else {
            CaptureToolbarBuiltin::from_raw(&lower).map(Self::Builtin)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureToolbarEntry {
    pub item: CaptureToolbarItem,
    pub is_visible: bool,
    pub accelerator: Option<String>,
}

impl CaptureToolbarEntry {
    pub fn new(item: CaptureToolbarItem, is_visible: bool, accelerator: Option<&str>) -> Self {
        Self {
            item,
            is_visible,
            accelerator: Self::normalize_accelerator(accelerator),
        }
    }

    pub fn normalize_accelerator(raw: Option<&str>) -> Option<String> {
        let trimmed = raw?.trim().to_ascii_uppercase();
        if trimmed.len() == 1 {
            let ch = trimmed.chars().next()?;
            if ch.is_ascii_alphanumeric() {
                return Some(trimmed);
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureToolbarConfig {
    pub show_for_area: bool,
    pub double_click: Option<CaptureToolbarItem>,
    pub buttons: Vec<CaptureToolbarEntry>,
    pub automation_buttons: Vec<CaptureToolbarEntry>,
    pub hidden: Vec<String>,
}

impl Default for CaptureToolbarConfig {
    fn default() -> Self {
        let buttons = CaptureToolbarBuiltin::ALL
            .into_iter()
            .map(|b| {
                CaptureToolbarEntry::new(
                    CaptureToolbarItem::Builtin(b),
                    true,
                    b.default_accelerator(),
                )
            })
            .collect();
        Self {
            show_for_area: false,
            double_click: Some(CaptureToolbarItem::Builtin(CaptureToolbarBuiltin::Copy)),
            buttons,
            automation_buttons: Vec::new(),
            hidden: Vec::new(),
        }
    }
}

impl CaptureToolbarConfig {
    pub fn normalized(mut self) -> Self {
        let mut seen_builtins = BTreeSet::new();
        let mut cleaned_builtins = Vec::new();
        for entry in self.buttons {
            if let CaptureToolbarItem::Builtin(b) = entry.item
                && seen_builtins.insert(b.raw_value())
            {
                cleaned_builtins.push(entry);
            }
        }
        for b in CaptureToolbarBuiltin::ALL {
            if !seen_builtins.contains(b.raw_value()) {
                cleaned_builtins.push(CaptureToolbarEntry::new(
                    CaptureToolbarItem::Builtin(b),
                    true,
                    b.default_accelerator(),
                ));
            }
        }

        let mut seen_autos = BTreeSet::new();
        let mut cleaned_autos = Vec::new();
        for entry in self.automation_buttons {
            if let CaptureToolbarItem::Automation(id) = entry.item
                && seen_autos.insert(id)
            {
                cleaned_autos.push(entry);
            }
        }

        let mut used_keys = BTreeSet::new();
        for entry in cleaned_builtins.iter_mut().chain(cleaned_autos.iter_mut()) {
            if let Some(key) = entry.accelerator.clone()
                && !used_keys.insert(key)
            {
                entry.accelerator = None;
            }
        }

        self.buttons = cleaned_builtins;
        self.automation_buttons = cleaned_autos;
        self.hidden = self
            .buttons
            .iter()
            .chain(self.automation_buttons.iter())
            .filter(|e| !e.is_visible)
            .map(|e| e.item.token())
            .collect();
        self
    }

    pub fn toml_buttons(&self) -> Vec<String> {
        self.buttons
            .iter()
            .chain(self.automation_buttons.iter())
            .map(|e| match &e.accelerator {
                Some(acc) => format!("{}:{acc}", e.item.token()),
                None => e.item.token(),
            })
            .collect()
    }

    pub fn toml_hidden(&self) -> Vec<String> {
        self.buttons
            .iter()
            .chain(self.automation_buttons.iter())
            .filter(|e| !e.is_visible)
            .map(|e| e.item.token())
            .collect()
    }

    pub fn from_toml(
        buttons: Option<&[String]>,
        hidden: Option<&[String]>,
        double_click: Option<&str>,
        show_for_area: Option<bool>,
        base: &Self,
        warnings: &mut Vec<String>,
    ) -> Self {
        let mut copy = base.clone();
        if let Some(raw_buttons) = buttons {
            let hidden_set: BTreeSet<String> = hidden
                .unwrap_or(&[])
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect();
            let mut builtins = Vec::new();
            let mut autos = Vec::new();
            for raw in raw_buttons {
                let mut token = raw.trim().to_string();
                let mut key: Option<String> = None;
                if let Some(pos) = token.rfind(':') {
                    let suffix = &token[pos + 1..];
                    if suffix.len() == 1 {
                        key = Some(suffix.to_string());
                        token.truncate(pos);
                    }
                }
                let Some(item) = CaptureToolbarItem::from_token(&token) else {
                    warnings.push(format!(
                        "capture.toolbar.buttons: unknown button \"{raw}\" ignored"
                    ));
                    continue;
                };
                let is_visible = !hidden_set.contains(&item.token());
                let entry = CaptureToolbarEntry::new(item.clone(), is_visible, key.as_deref());
                match item {
                    CaptureToolbarItem::Automation(_) => autos.push(entry),
                    CaptureToolbarItem::Builtin(_) => builtins.push(entry),
                }
            }
            copy.buttons = builtins;
            copy.automation_buttons = autos;
        }
        if let Some(dc) = double_click {
            if dc.eq_ignore_ascii_case("none") {
                copy.double_click = None;
            } else if let Some(item) = CaptureToolbarItem::from_token(dc) {
                copy.double_click = Some(item);
            } else {
                warnings.push(format!(
                    "capture.toolbar.double_click: unknown action \"{dc}\"; kept the current one"
                ));
            }
        }
        if let Some(show) = show_for_area {
            copy.show_for_area = show;
        }
        copy.normalized()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomOcrModel {
    pub id: Uuid,
    pub name: String,
    #[serde(rename = "baseURL", alias = "base_url")]
    pub base_url: String,
    #[serde(rename = "modelIdentifier", alias = "model_identifier")]
    pub model_identifier: String,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(rename = "hasAPIKey", alias = "has_api_key", default)]
    pub has_api_key: bool,
    #[serde(rename = "createdAt", alias = "created_at", default = "Utc::now")]
    pub created_at: DateTime<Utc>,
    #[serde(rename = "updatedAt", alias = "updated_at", default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum VideoFormat {
    #[default]
    Mov,
    Mp4,
}

impl VideoFormat {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Mov => "mov",
            Self::Mp4 => "mp4",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mov" => Some(Self::Mov),
            "mp4" => Some(Self::Mp4),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum VideoQuality {
    #[default]
    High,
    Medium,
    Low,
}

impl VideoQuality {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RecordingMaxResolution {
    #[default]
    Auto,
    Native,
    Uhd4k,
    Qhd1440,
    Fhd1080,
    Hd720,
    Sd480,
}

impl RecordingMaxResolution {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::Uhd4k => "uhd4k",
            Self::Qhd1440 => "qhd1440",
            Self::Fhd1080 => "fhd1080",
            Self::Hd720 => "hd720",
            Self::Sd480 => "sd480",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "auto" => Some(Self::Auto),
            "native" => Some(Self::Native),
            "uhd4k" => Some(Self::Uhd4k),
            "qhd1440" => Some(Self::Qhd1440),
            "fhd1080" => Some(Self::Fhd1080),
            "hd720" => Some(Self::Hd720),
            "sd480" => Some(Self::Sd480),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum RecordingOutputMode {
    #[default]
    Video,
    Gif,
}

impl RecordingOutputMode {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "video" => Some(Self::Video),
            "gif" => Some(Self::Gif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum VideoEditorAiLayout {
    #[default]
    Sidebar,
    Dock,
}

impl VideoEditorAiLayout {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Sidebar => "sidebar",
            Self::Dock => "dock",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sidebar" => Some(Self::Sidebar),
            "dock" => Some(Self::Dock),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum KeystrokeOverlayPosition {
    #[default]
    BottomCenter,
    BottomLeft,
    BottomRight,
    TopCenter,
    TopLeft,
    TopRight,
}

impl KeystrokeOverlayPosition {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::BottomCenter => "bottomCenter",
            Self::BottomLeft => "bottomLeft",
            Self::BottomRight => "bottomRight",
            Self::TopCenter => "topCenter",
            Self::TopLeft => "topLeft",
            Self::TopRight => "topRight",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "bottomCenter" => Some(Self::BottomCenter),
            "bottomLeft" => Some(Self::BottomLeft),
            "bottomRight" => Some(Self::BottomRight),
            "topCenter" => Some(Self::TopCenter),
            "topLeft" => Some(Self::TopLeft),
            "topRight" => Some(Self::TopRight),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AnnotationShortcutModifier {
    #[default]
    Shift,
    Control,
    Option,
}

impl AnnotationShortcutModifier {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Shift => "shift",
            Self::Control => "control",
            Self::Option => "option",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "shift" => Some(Self::Shift),
            "control" | "ctrl" => Some(Self::Control),
            "option" | "alt" => Some(Self::Option),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MouseHighlightConfig {
    pub size: f64,
    pub animation_duration: f64,
    pub color: String,
    pub opacity: f64,
    pub ripple_count: u32,
}

impl Default for MouseHighlightConfig {
    fn default() -> Self {
        Self {
            size: 50.0,
            animation_duration: 0.7,
            color: Color::rgba(0.068, 0.222, 1.0, 1.0).to_hex(),
            opacity: 0.5,
            ripple_count: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeystrokeOverlayConfig {
    pub font_size: f64,
    pub position: KeystrokeOverlayPosition,
    pub display_duration: f64,
}

impl Default for KeystrokeOverlayConfig {
    fn default() -> Self {
        Self {
            font_size: 16.0,
            position: KeystrokeOverlayPosition::BottomCenter,
            display_duration: 1.5,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessPosition {
    #[serde(alias = "topLeft")]
    TopLeading,
    #[serde(alias = "topRight")]
    TopTrailing,
    #[serde(alias = "bottomLeft")]
    BottomLeading,
    #[default]
    #[serde(alias = "bottomRight")]
    BottomTrailing,
}

impl QuickAccessPosition {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::TopLeading => "topLeading",
            Self::TopTrailing => "topTrailing",
            Self::BottomLeading => "bottomLeading",
            Self::BottomTrailing => "bottomTrailing",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "topLeading" | "topLeft" => Some(Self::TopLeading),
            "topTrailing" | "topRight" => Some(Self::TopTrailing),
            "bottomLeading" | "bottomLeft" => Some(Self::BottomLeading),
            "bottomTrailing" | "bottomRight" => Some(Self::BottomTrailing),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessTrackpadSwipeMode {
    Natural,
    #[default]
    Inverted,
}

impl QuickAccessTrackpadSwipeMode {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Natural => "natural",
            Self::Inverted => "inverted",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "natural" => Some(Self::Natural),
            "inverted" => Some(Self::Inverted),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessPinZoomMode {
    #[default]
    FixedViewport,
    WindowFollowsImage,
}

impl QuickAccessPinZoomMode {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::FixedViewport => "fixedViewport",
            Self::WindowFollowsImage => "windowFollowsImage",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "fixedViewport" => Some(Self::FixedViewport),
            "windowFollowsImage" => Some(Self::WindowFollowsImage),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessAnimationStyle {
    #[default]
    Slide,
    Scale,
}

impl QuickAccessAnimationStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Slide => "slide",
            Self::Scale => "scale",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "slide" => Some(Self::Slide),
            "scale" => Some(Self::Scale),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessActionSlot {
    CenterTop,
    CenterBottom,
    TopTrailing,
    TopLeading,
    BottomLeading,
    BottomTrailing,
}

impl QuickAccessActionSlot {
    pub const ALL: [Self; 6] = [
        Self::CenterTop,
        Self::CenterBottom,
        Self::TopTrailing,
        Self::TopLeading,
        Self::BottomLeading,
        Self::BottomTrailing,
    ];

    pub fn config_key(self) -> &'static str {
        match self {
            Self::CenterTop => "center_top",
            Self::CenterBottom => "center_bottom",
            Self::TopTrailing => "top_trailing",
            Self::TopLeading => "top_leading",
            Self::BottomLeading => "bottom_leading",
            Self::BottomTrailing => "bottom_trailing",
        }
    }

    pub fn default_assignments() -> BTreeMap<Self, QuickAccessActionKind> {
        let mut map = BTreeMap::new();
        map.insert(Self::CenterTop, QuickAccessActionKind::Copy);
        map.insert(Self::CenterBottom, QuickAccessActionKind::SaveOrOpen);
        map.insert(Self::TopTrailing, QuickAccessActionKind::Dismiss);
        map.insert(Self::TopLeading, QuickAccessActionKind::Delete);
        map.insert(Self::BottomLeading, QuickAccessActionKind::Edit);
        map.insert(Self::BottomTrailing, QuickAccessActionKind::UploadToCloud);
        map
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum HistoryPanelPosition {
    #[default]
    TopCenter,
    BottomCenter,
    Center,
}

impl HistoryPanelPosition {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::TopCenter => "topCenter",
            Self::BottomCenter => "bottomCenter",
            Self::Center => "center",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "topCenter" => Some(Self::TopCenter),
            "bottomCenter" => Some(Self::BottomCenter),
            "center" => Some(Self::Center),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum HistoryBackgroundStyle {
    #[default]
    Hud,
    Solid,
}

impl HistoryBackgroundStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Hud => "hud",
            Self::Solid => "solid",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "hud" => Some(Self::Hud),
            "solid" => Some(Self::Solid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureHistoryType {
    Screenshot,
    Video,
    Gif,
}

impl CaptureHistoryType {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Screenshot => "screenshot",
            Self::Video => "video",
            Self::Gif => "gif",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "screenshot" => Some(Self::Screenshot),
            "video" => Some(Self::Video),
            "gif" => Some(Self::Gif),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum AnnotateClipboardImageBehavior {
    #[default]
    Ask,
    LoadAutomatically,
    DoNothing,
}

impl AnnotateClipboardImageBehavior {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::LoadAutomatically => "loadAutomatically",
            Self::DoNothing => "doNothing",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "ask" => Some(Self::Ask),
            "loadAutomatically" => Some(Self::LoadAutomatically),
            "doNothing" => Some(Self::DoNothing),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum MagnifierShape {
    #[default]
    Circle,
    RoundedRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MagnifierStyle {
    pub zoom: f64,
    pub shape: MagnifierShape,
    pub shows_connector: bool,
    pub shows_shadow: bool,
}

impl Default for MagnifierStyle {
    fn default() -> Self {
        Self {
            zoom: 2.0,
            shape: MagnifierShape::Circle,
            shows_connector: true,
            shows_shadow: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StampPreferences {
    pub current: String,
    pub recents: Vec<String>,
    pub size: f64,
    pub opacity: f64,
    pub is_sticker_style: bool,
}

impl Default for StampPreferences {
    fn default() -> Self {
        Self {
            current: "sticker:approved".to_string(),
            recents: Vec::new(),
            size: 120.0,
            opacity: 1.0,
            is_sticker_style: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloudProviderType {
    #[default]
    AwsS3,
    CloudflareR2,
    GoogleDrive,
    Imgbb,
    CustomHttp,
}

impl CloudProviderType {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::AwsS3 => "aws_s3",
            Self::CloudflareR2 => "cloudflare_r2",
            Self::GoogleDrive => "google_drive",
            Self::Imgbb => "imgbb",
            Self::CustomHttp => "custom_http",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "aws_s3" => Some(Self::AwsS3),
            "cloudflare_r2" => Some(Self::CloudflareR2),
            "google_drive" => Some(Self::GoogleDrive),
            "imgbb" => Some(Self::Imgbb),
            "custom_http" => Some(Self::CustomHttp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CloudExpireTime {
    #[serde(rename = "1d")]
    Day1,
    #[serde(rename = "3d")]
    Day3,
    #[default]
    #[serde(rename = "7d")]
    Day7,
    #[serde(rename = "14d")]
    Day14,
    #[serde(rename = "30d")]
    Day30,
    #[serde(rename = "60d")]
    Day60,
    #[serde(rename = "90d")]
    Day90,
    #[serde(rename = "permanent")]
    Permanent,
}

impl CloudExpireTime {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Day1 => "1d",
            Self::Day3 => "3d",
            Self::Day7 => "7d",
            Self::Day14 => "14d",
            Self::Day30 => "30d",
            Self::Day60 => "60d",
            Self::Day90 => "90d",
            Self::Permanent => "permanent",
        }
    }

    pub fn days(self) -> Option<u32> {
        match self {
            Self::Day1 => Some(1),
            Self::Day3 => Some(3),
            Self::Day7 => Some(7),
            Self::Day14 => Some(14),
            Self::Day30 => Some(30),
            Self::Day60 => Some(60),
            Self::Day90 => Some(90),
            Self::Permanent => None,
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "1d" => Some(Self::Day1),
            "3d" => Some(Self::Day3),
            "7d" => Some(Self::Day7),
            "14d" => Some(Self::Day14),
            "30d" => Some(Self::Day30),
            "60d" => Some(Self::Day60),
            "90d" => Some(Self::Day90),
            "permanent" => Some(Self::Permanent),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CloudShareLinkStyle {
    #[default]
    Descriptive,
    Short,
}

impl CloudShareLinkStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Descriptive => "descriptive",
            Self::Short => "short",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "descriptive" => Some(Self::Descriptive),
            "short" => Some(Self::Short),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CloudUploadFloatingPosition {
    Top,
    #[default]
    Center,
    Bottom,
}

impl CloudUploadFloatingPosition {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Center => "center",
            Self::Bottom => "bottom",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "top" => Some(Self::Top),
            "center" => Some(Self::Center),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum CustomHttpMethod {
    #[default]
    #[serde(rename = "POST")]
    Post,
    #[serde(rename = "PUT")]
    Put,
    #[serde(rename = "PATCH")]
    Patch,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CustomUploaderKeyValue {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CustomUploaderBody {
    Multipart {
        #[serde(rename = "fileField", default = "default_file_field")]
        file_field: String,
        #[serde(default)]
        fields: Vec<CustomUploaderKeyValue>,
    },
    Binary,
    FormURLEncoded {
        #[serde(default)]
        fields: Vec<CustomUploaderKeyValue>,
    },
}

fn default_file_field() -> String {
    "file".to_string()
}

impl Default for CustomUploaderBody {
    fn default() -> Self {
        Self::Multipart {
            file_field: default_file_field(),
            fields: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum CustomUploaderResponseExtractor {
    #[default]
    PlainText,
    JsonPath(String),
    Regex(String),
    Template(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomUploaderDefinition {
    pub id: Uuid,
    pub name: String,
    pub method: CustomHttpMethod,
    pub url: String,
    pub headers: Vec<CustomUploaderKeyValue>,
    pub query: Vec<CustomUploaderKeyValue>,
    pub body: CustomUploaderBody,
    #[serde(rename = "responseURL")]
    pub response_url: CustomUploaderResponseExtractor,
    #[serde(rename = "thumbnailURL")]
    pub thumbnail_url: Option<CustomUploaderResponseExtractor>,
    #[serde(rename = "deletionURL")]
    pub deletion_url: Option<CustomUploaderResponseExtractor>,
    #[serde(rename = "errorMessage")]
    pub error_message: Option<CustomUploaderResponseExtractor>,
    pub timeout: f64,
}

impl Default for CustomUploaderDefinition {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            method: CustomHttpMethod::Post,
            url: String::new(),
            headers: Vec::new(),
            query: Vec::new(),
            body: CustomUploaderBody::default(),
            response_url: CustomUploaderResponseExtractor::PlainText,
            thumbnail_url: None,
            deletion_url: None,
            error_message: None,
            timeout: 60.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CliCallerDecision {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliApprovedCaller {
    pub key: String,
    pub display_name: String,
    pub app_id: Option<String>,
    pub path: String,
    pub decision: CliCallerDecision,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
}

// =============================================================================
// Grouped Preference Sections
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralPreferences {
    pub language: AppLanguage,
    pub appearance: AppearanceMode,
    pub use_liquid_glass: bool,
    pub play_sounds: bool,
    pub url_scheme_enabled: bool,
    pub cli_enabled: bool,
    pub show_menu_bar_icon: bool,
    pub start_at_login: bool,
    pub export_location: String,
    pub onboarding_completed: bool,
    pub sponsor_prompt_seen: bool,
    pub diagnostics_enabled: bool,
    pub diagnostics_retention_days: u32,
    /// Explicit local-only opt-in to run shell/code automation steps (never imported from config.toml).
    pub allow_code_steps: bool,
    pub seen_feature_intros: Vec<String>,
}

impl Default for GeneralPreferences {
    fn default() -> Self {
        Self {
            language: AppLanguage::System,
            appearance: AppearanceMode::System,
            use_liquid_glass: true,
            play_sounds: true,
            url_scheme_enabled: true,
            cli_enabled: true,
            show_menu_bar_icon: true,
            start_at_login: false,
            export_location: SnapshottyPaths::resolve()
                .default_export_dir()
                .to_string_lossy()
                .into_owned(),
            onboarding_completed: false,
            sponsor_prompt_seen: false,
            diagnostics_enabled: true,
            diagnostics_retention_days: 3,
            allow_code_steps: false,
            seen_feature_intros: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdatesPreferences {
    pub check_automatically: bool,
    pub download_automatically: bool,
    pub channel: UpdateChannel,
}

impl Default for UpdatesPreferences {
    fn default() -> Self {
        Self {
            check_automatically: true,
            download_automatically: false,
            channel: UpdateChannel::Stable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuBarPreferences {
    pub icon_style: MenuBarIconStyle,
    pub show_item_icons: bool,
    pub item_order: Vec<MenuBarItemKind>,
    pub hidden_items: BTreeSet<MenuBarItemKind>,
}

impl Default for MenuBarPreferences {
    fn default() -> Self {
        Self {
            icon_style: MenuBarIconStyle::Default,
            show_item_icons: false,
            item_order: MenuBarItemKind::default_order(),
            hidden_items: BTreeSet::new(),
        }
    }
}

impl MenuBarPreferences {
    pub fn normalized_order(order: &[MenuBarItemKind]) -> Vec<MenuBarItemKind> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for &item in order {
            if item.is_customizable() && seen.insert(item) {
                out.push(item);
            }
        }
        let defaults = MenuBarItemKind::default_order();
        for (idx, &item) in defaults.iter().enumerate() {
            if seen.insert(item) {
                // Insert newly introduced items next to their natural neighbor in default_order
                // so existing user configs get e.g. `RecordArea` right above `RecordScreen`.
                let insert_at = defaults[idx + 1..]
                    .iter()
                    .find_map(|next| out.iter().position(|existing| existing == next));
                match insert_at {
                    Some(pos) => out.insert(pos, item),
                    None => out.push(item),
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CapturePreferences {
    pub hide_desktop_icons: bool,
    pub hide_desktop_widgets: bool,
    pub screenshot_template: String,
    pub recording_template: String,
    pub screenshot_format: ImageFormatOption,
    pub clipboard_content: ClipboardImageContentOption,
    pub screenshot_include_own_app: bool,
    pub screenshot_show_cursor: bool,
    pub freeze_area: bool,
    pub live_passthrough: bool,
    pub delayed_capture_seconds: u32,
    pub show_selection_area_overlay: bool,
    pub reverse_magnifier_zoom_direction: bool,
    pub show_magnifier_by_default: bool,
    pub show_magnifier_color_panel: bool,
    pub magnifier_size: MagnifierSizeOption,
    pub include_window_shadow: bool,
    pub scrolling_show_hints: bool,
    pub background_cutout_auto_crop: bool,
    pub screen_ruler_edge_tolerance: u8,
    pub screen_ruler_unit: MeasureUnit,
    pub color_picker_copy_format: ColorPickerFormat,
    pub color_picker_recent_colors: Vec<String>,
    pub color_picker_loupe_cell_size_idx: usize,
    pub color_picker_loupe_diameter_idx: usize,
    pub screenshot_last_area_rect: Option<Rect>,
    pub screenshot_default_canvas_preset_id: Option<String>,
    pub after_capture: AfterCaptureMatrix,
    pub toolbar: CaptureToolbarConfig,
}

impl Default for CapturePreferences {
    fn default() -> Self {
        Self {
            hide_desktop_icons: false,
            hide_desktop_widgets: false,
            screenshot_template: CaptureOutputNaming::DEFAULT_SCREENSHOT_TEMPLATE.to_string(),
            recording_template: CaptureOutputNaming::DEFAULT_RECORDING_TEMPLATE.to_string(),
            screenshot_format: ImageFormatOption::Png,
            clipboard_content: ClipboardImageContentOption::ImageAndFile,
            screenshot_include_own_app: false,
            screenshot_show_cursor: false,
            freeze_area: false,
            live_passthrough: false,
            delayed_capture_seconds: 3,
            show_selection_area_overlay: true,
            reverse_magnifier_zoom_direction: false,
            show_magnifier_by_default: false,
            show_magnifier_color_panel: true,
            magnifier_size: MagnifierSizeOption::Medium,
            include_window_shadow: true,
            scrolling_show_hints: true,
            background_cutout_auto_crop: true,
            screen_ruler_edge_tolerance: 3,
            screen_ruler_unit: MeasureUnit::Points,
            color_picker_copy_format: ColorPickerFormat::Hex,
            color_picker_recent_colors: Vec::new(),
            color_picker_loupe_cell_size_idx: 0,
            color_picker_loupe_diameter_idx: 0,
            screenshot_last_area_rect: None,
            screenshot_default_canvas_preset_id: None,
            after_capture: AfterCaptureMatrix::default(),
            toolbar: CaptureToolbarConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OcrTranslatePreferences {
    pub ocr_success_notification: bool,
    pub ocr_link_detection: bool,
    /// Language of the text to recognize (`ja`, `zh-Hans`, …). `None` reads English.
    pub ocr_language: Option<String>,
    pub ocr_selected_model: String,
    pub ocr_custom_models: Vec<CustomOcrModel>,
    pub translate_target_language: Option<String>,
    pub translate_selected_engine: String,
}

impl Default for OcrTranslatePreferences {
    fn default() -> Self {
        Self {
            ocr_success_notification: true,
            ocr_link_detection: true,
            ocr_language: None,
            ocr_selected_model: "builtin".to_string(),
            ocr_custom_models: Vec::new(),
            translate_target_language: None,
            translate_selected_engine: "builtin".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingPreferences {
    pub recording_format: VideoFormat,
    pub recording_quality: VideoQuality,
    pub recording_max_resolution: RecordingMaxResolution,
    pub recording_fps: u32,
    pub recording_capture_audio: bool,
    pub recording_capture_microphone: bool,
    pub recording_microphone_device_id: String,
    pub recording_include_own_app: bool,
    pub recording_show_cursor: bool,
    pub recording_studio_mode: bool,
    pub recording_dim_non_selected_area: bool,
    pub recording_show_area_border: bool,
    pub recording_remember_last_area: bool,
    pub recording_last_area_rect: Option<Rect>,
    pub recording_hover_bar_visible: bool,
    pub recording_hover_bar_origin: Option<Point>,
    pub recording_show_time_on_menu_bar: bool,
    pub recording_highlight_clicks: bool,
    pub mouse_highlight: MouseHighlightConfig,
    pub recording_show_keystrokes: bool,
    pub keystroke_overlay: KeystrokeOverlayConfig,
    pub recording_annotation_modifier: AnnotationShortcutModifier,
    pub recording_annotation_hold_duration: f64,
    pub recording_output_mode: RecordingOutputMode,
    pub video_editor_zoom_transition_duration: f64,
    pub video_editor_caption_language: Option<String>,
    pub video_editor_ai_layout: VideoEditorAiLayout,
    pub record_camera: bool,
    pub camera_device_id: String,
    pub camera_shape: String,
    pub camera_mirror: bool,
    pub camera_size: f64,
    pub camera_corner_radius: f64,
}

impl Default for RecordingPreferences {
    fn default() -> Self {
        Self {
            recording_format: VideoFormat::Mov,
            recording_quality: VideoQuality::High,
            recording_max_resolution: RecordingMaxResolution::Auto,
            recording_fps: 30,
            recording_capture_audio: true,
            recording_capture_microphone: false,
            recording_microphone_device_id: String::new(),
            recording_include_own_app: false,
            recording_show_cursor: true,
            recording_studio_mode: false,
            recording_dim_non_selected_area: true,
            recording_show_area_border: true,
            recording_remember_last_area: true,
            recording_last_area_rect: None,
            recording_hover_bar_visible: true,
            recording_hover_bar_origin: None,
            recording_show_time_on_menu_bar: true,
            recording_highlight_clicks: false,
            mouse_highlight: MouseHighlightConfig::default(),
            recording_show_keystrokes: false,
            keystroke_overlay: KeystrokeOverlayConfig::default(),
            recording_annotation_modifier: AnnotationShortcutModifier::Shift,
            recording_annotation_hold_duration: 0.3,
            recording_output_mode: RecordingOutputMode::Video,
            video_editor_zoom_transition_duration: 0.4,
            video_editor_caption_language: None,
            video_editor_ai_layout: VideoEditorAiLayout::Sidebar,
            record_camera: false,
            camera_device_id: String::new(),
            camera_shape: "circle".to_string(),
            camera_mirror: true,
            camera_size: 0.22,
            camera_corner_radius: 16.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuickAccessPreferences {
    pub enabled: bool,
    pub play_sounds: bool,
    pub open_in_finder_after_save: bool,
    pub position: QuickAccessPosition,
    pub auto_dismiss: bool,
    pub auto_dismiss_delay: f64,
    pub pause_countdown_on_hover: bool,
    pub overlay_scale: f64,
    pub drag_drop: bool,
    pub two_finger_swipe_to_dismiss: bool,
    pub swipe_toward_edge_collapses: bool,
    pub swipe_sensitivity: f64,
    pub trackpad_swipe_mode: QuickAccessTrackpadSwipeMode,
    pub pin_zoom_mode: QuickAccessPinZoomMode,
    pub swipe_left_action: Option<QuickAccessActionKind>,
    pub swipe_right_action: Option<QuickAccessActionKind>,
    pub hide_card_when_window_open: bool,
    pub animation_style: QuickAccessAnimationStyle,
    pub actions_order: Vec<QuickAccessActionKind>,
    pub enabled_actions: BTreeSet<QuickAccessActionKind>,
    pub slot_assignments: BTreeMap<QuickAccessActionSlot, QuickAccessActionKind>,
    pub open_editor_shortcut: Option<ShortcutConfig>,
    pub open_editor_shortcut_enabled: bool,
    pub optimize_presets: Vec<String>,
}

impl Default for QuickAccessPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            play_sounds: true,
            open_in_finder_after_save: true,
            position: QuickAccessPosition::BottomTrailing,
            auto_dismiss: true,
            auto_dismiss_delay: 10.0,
            pause_countdown_on_hover: true,
            overlay_scale: 1.0,
            drag_drop: true,
            two_finger_swipe_to_dismiss: true,
            swipe_toward_edge_collapses: false,
            swipe_sensitivity: 1.0,
            trackpad_swipe_mode: QuickAccessTrackpadSwipeMode::Inverted,
            pin_zoom_mode: QuickAccessPinZoomMode::FixedViewport,
            swipe_left_action: Some(QuickAccessActionKind::Dismiss),
            swipe_right_action: Some(QuickAccessActionKind::Dismiss),
            hide_card_when_window_open: true,
            animation_style: QuickAccessAnimationStyle::Slide,
            actions_order: QuickAccessActionKind::ALL.to_vec(),
            enabled_actions: QuickAccessActionKind::ALL.into_iter().collect(),
            slot_assignments: QuickAccessActionSlot::default_assignments(),
            open_editor_shortcut: Some(ShortcutConfig::new("Return", ModifierMask::CONTROL)),
            open_editor_shortcut_enabled: false,
            optimize_presets: ["web", "small-jpeg", "under-500kb", "under-1mb", "lossless"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryPreferences {
    pub enabled: bool,
    pub retention_days: u32,
    pub max_count: u32,
    pub floating_enabled: bool,
    pub floating_position: HistoryPanelPosition,
    pub floating_scale: f64,
    pub floating_max_displayed_items: u32,
    pub floating_auto_clear_days: u32,
    pub background_style: HistoryBackgroundStyle,
    pub default_filter: Option<CaptureHistoryType>,
    pub open_on_launch: bool,
}

impl Default for HistoryPreferences {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: 30,
            max_count: 500,
            floating_enabled: true,
            floating_position: HistoryPanelPosition::TopCenter,
            floating_scale: 1.0,
            floating_max_displayed_items: 10,
            floating_auto_clear_days: 0,
            background_style: HistoryBackgroundStyle::Hud,
            default_filter: None,
            open_on_launch: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnnotatePreferences {
    pub clipboard_image_open_behavior: AnnotateClipboardImageBehavior,
    pub default_tool: AnnotationToolType,
    pub remember_last_tool: bool,
    pub last_used_tool: Option<AnnotationToolType>,
    pub close_after_drag: bool,
    pub bring_forward_after_drag: bool,
    pub quick_properties_sync: bool,
    pub combine_save_as_edit: bool,
    pub auto_expand_canvas: bool,
    pub crop_snap_to_edges: bool,
    pub highlighter_text_snapping: bool,
    pub measure_unit: MeasureUnit,
    pub measure_axis: MeasureAxis,
    pub magnifier_style: MagnifierStyle,
    pub stamp_preferences: StampPreferences,
    pub favorite_colors: Vec<String>,
    pub favorite_colors_by_role: BTreeMap<String, Vec<String>>,
    pub custom_colors: Vec<String>,
    pub ai_provider: String,
    pub ai_send_image: bool,
    pub ai_cli_timeout: f64,
    pub ai_cli_models: BTreeMap<String, String>,
    pub ai_cli_efforts: BTreeMap<String, String>,
    pub ai_cli_paths: BTreeMap<String, String>,
    pub ai_consented_providers: Vec<String>,
}

impl Default for AnnotatePreferences {
    fn default() -> Self {
        Self {
            clipboard_image_open_behavior: AnnotateClipboardImageBehavior::Ask,
            default_tool: AnnotationToolType::Selection,
            remember_last_tool: false,
            last_used_tool: None,
            close_after_drag: true,
            bring_forward_after_drag: false,
            quick_properties_sync: true,
            combine_save_as_edit: true,
            auto_expand_canvas: true,
            crop_snap_to_edges: true,
            highlighter_text_snapping: true,
            measure_unit: MeasureUnit::Points,
            measure_axis: MeasureAxis::Both,
            magnifier_style: MagnifierStyle::default(),
            stamp_preferences: StampPreferences::default(),
            favorite_colors: Vec::new(),
            favorite_colors_by_role: BTreeMap::new(),
            custom_colors: Vec::new(),
            ai_provider: "automatic".to_string(),
            ai_send_image: true,
            ai_cli_timeout: 180.0,
            ai_cli_models: BTreeMap::new(),
            ai_cli_efforts: BTreeMap::new(),
            ai_cli_paths: BTreeMap::new(),
            ai_consented_providers: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudPreferences {
    pub provider: CloudProviderType,
    pub bucket: String,
    pub region: String,
    pub endpoint: String,
    pub custom_domain: String,
    pub expire_time: CloudExpireTime,
    pub share_link_style: CloudShareLinkStyle,
    pub uploads_floating_position: CloudUploadFloatingPosition,
    pub google_drive_folder: String,
    pub custom_uploader_id: Option<Uuid>,
    pub custom_uploaders: Vec<CustomUploaderDefinition>,
}

impl Default for CloudPreferences {
    fn default() -> Self {
        Self {
            provider: CloudProviderType::AwsS3,
            bucket: String::new(),
            region: "us-east-1".to_string(),
            endpoint: String::new(),
            custom_domain: String::new(),
            expire_time: CloudExpireTime::Day7,
            share_link_style: CloudShareLinkStyle::Descriptive,
            uploads_floating_position: CloudUploadFloatingPosition::Center,
            google_drive_folder: "Snapshotty".to_string(),
            custom_uploader_id: None,
            custom_uploaders: Vec::new(),
        }
    }
}

impl CloudPreferences {
    pub fn add_custom_uploader(&mut self, uploader: CustomUploaderDefinition) -> Result<()> {
        if self.custom_uploaders.len() >= MAX_CUSTOM_UPLOADERS {
            anyhow::bail!("Maximum of {MAX_CUSTOM_UPLOADERS} custom uploaders reached");
        }
        self.custom_uploaders.push(uploader);
        Ok(())
    }
}

// =============================================================================
// Root Preferences & PreferencesStore
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Preferences {
    pub general: GeneralPreferences,
    pub updates: UpdatesPreferences,
    pub menu_bar: MenuBarPreferences,
    pub capture: CapturePreferences,
    pub ocr_translate: OcrTranslatePreferences,
    pub recording: RecordingPreferences,
    pub quick_access: QuickAccessPreferences,
    pub history: HistoryPreferences,
    pub annotate: AnnotatePreferences,
    pub cloud: CloudPreferences,
    pub shortcuts: ShortcutPreferences,
    /// Machine-specific approved CLI callers; never exported to config.toml.
    pub cli_approved_callers: Vec<CliApprovedCaller>,
    /// Last applied SHA-256 signature of `config.toml` for safe two-way sync.
    pub config_last_applied_signature: Option<String>,
}

impl Preferences {
    pub fn with_paths(paths: &SnapshottyPaths) -> Self {
        let mut prefs = Self::default();
        prefs.general.export_location = paths.default_export_dir().to_string_lossy().into_owned();
        prefs
    }
}

/// Atomic JSON persistence store at `paths.preferences_json()`.
pub struct PreferencesStore {
    path: PathBuf,
    state: RwLock<Preferences>,
}

impl PreferencesStore {
    pub fn new(paths: &SnapshottyPaths) -> Result<Self> {
        let path = paths.preferences_json();
        let prefs = if path.exists() {
            Self::load(&path)?
        } else {
            Preferences::with_paths(paths)
        };
        Ok(Self {
            path,
            state: RwLock::new(prefs),
        })
    }

    pub fn from_path(path: PathBuf) -> Result<Self> {
        let prefs = if path.exists() {
            Self::load(&path)?
        } else {
            Preferences::default()
        };
        Ok(Self {
            path,
            state: RwLock::new(prefs),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(path: &Path) -> Result<Preferences> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read preferences from {}", path.display()))?;
        let prefs: Preferences = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse preferences JSON at {}", path.display()))?;
        Ok(prefs)
    }

    pub fn get(&self) -> Preferences {
        self.state
            .read()
            .expect("PreferencesStore lock poisoned")
            .clone()
    }

    pub fn replace(&self, prefs: Preferences) -> Result<()> {
        {
            let mut guard = self
                .state
                .write()
                .map_err(|_| anyhow::anyhow!("PreferencesStore lock poisoned"))?;
            *guard = prefs;
        }
        self.save()
    }

    pub fn update<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Preferences) -> R,
    {
        let out = {
            let mut guard = self
                .state
                .write()
                .map_err(|_| anyhow::anyhow!("PreferencesStore lock poisoned"))?;
            f(&mut guard)
        };
        self.save()?;
        Ok(out)
    }

    pub fn reset_to_defaults(&self) -> Result<()> {
        self.replace(Preferences::default())
    }

    pub fn save(&self) -> Result<()> {
        let snapshot = self
            .state
            .read()
            .map_err(|_| anyhow::anyhow!("PreferencesStore lock poisoned"))?
            .clone();
        Self::write_atomic(&self.path, &snapshot)
    }

    fn write_atomic(path: &Path, prefs: &Preferences) -> Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("Preferences path has no parent"))?;
        fs::create_dir_all(parent)?;

        let json = serde_json::to_string_pretty(prefs)?;
        let tmp_path = parent.join(format!(".preferences.json.tmp.{}", Uuid::new_v4()));
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_paths(dir: &Path) -> SnapshottyPaths {
        SnapshottyPaths::from_roots(dir.join("config"), dir.join("data"), dir.join("state"))
    }

    #[test]
    fn preferences_round_trip_preserves_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let store = PreferencesStore::new(&paths).unwrap();

        store
            .update(|p| {
                p.general.language = AppLanguage::Ja;
                p.general.appearance = AppearanceMode::Dark;
                p.general.diagnostics_retention_days = 14;
                p.updates.channel = UpdateChannel::Beta;
                p.capture.screenshot_format = ImageFormatOption::Webp;
                p.capture.delayed_capture_seconds = 10;
                p.capture.screen_ruler_unit = MeasureUnit::Pixels;
                p.capture.color_picker_copy_format = ColorPickerFormat::Oklch;
                p.capture.screenshot_last_area_rect = Some(Rect::new(10.0, 20.0, 300.0, 200.0));
                p.recording.recording_format = VideoFormat::Mp4;
                p.recording.recording_fps = 60;
                p.quick_access.position = QuickAccessPosition::TopLeading;
                p.history.retention_days = 60;
                p.annotate.default_tool = AnnotationToolType::Arrow;
                p.annotate.ai_cli_timeout = 300.0;
                p.cloud.provider = CloudProviderType::CloudflareR2;
                p.cloud.bucket = "screenshots".to_string();
                p.cloud.share_link_style = CloudShareLinkStyle::Short;
                p.cli_approved_callers.push(CliApprovedCaller {
                    key: "app:1".to_string(),
                    display_name: "Terminal".to_string(),
                    app_id: Some("org.gnome.Terminal".to_string()),
                    path: "/usr/bin/gnome-terminal".to_string(),
                    decision: CliCallerDecision::Allow,
                    created_at: Utc::now(),
                    last_used_at: Utc::now(),
                });
            })
            .unwrap();

        let reloaded = PreferencesStore::new(&paths).unwrap();
        let got = reloaded.get();
        assert_eq!(got.general.language, AppLanguage::Ja);
        assert_eq!(got.general.appearance, AppearanceMode::Dark);
        assert_eq!(got.general.diagnostics_retention_days, 14);
        assert_eq!(got.updates.channel, UpdateChannel::Beta);
        assert_eq!(got.capture.screenshot_format, ImageFormatOption::Webp);
        assert_eq!(got.capture.delayed_capture_seconds, 10);
        assert_eq!(got.capture.screen_ruler_unit, MeasureUnit::Pixels);
        assert_eq!(
            got.capture.color_picker_copy_format,
            ColorPickerFormat::Oklch
        );
        assert_eq!(
            got.capture.screenshot_last_area_rect,
            Some(Rect::new(10.0, 20.0, 300.0, 200.0))
        );
        assert_eq!(got.recording.recording_format, VideoFormat::Mp4);
        assert_eq!(got.recording.recording_fps, 60);
        assert_eq!(got.quick_access.position, QuickAccessPosition::TopLeading);
        assert_eq!(got.history.retention_days, 60);
        assert_eq!(got.annotate.default_tool, AnnotationToolType::Arrow);
        assert_eq!(got.annotate.ai_cli_timeout, 300.0);
        assert_eq!(got.cloud.provider, CloudProviderType::CloudflareR2);
        assert_eq!(got.cloud.bucket, "screenshots");
        assert_eq!(got.cloud.share_link_style, CloudShareLinkStyle::Short);
        assert_eq!(got.cli_approved_callers.len(), 1);
    }

    #[test]
    fn custom_uploaders_enforces_cap_of_20() {
        let mut cloud = CloudPreferences::default();
        for i in 0..MAX_CUSTOM_UPLOADERS {
            cloud
                .add_custom_uploader(CustomUploaderDefinition {
                    name: format!("Uploader {i}"),
                    url: format!("https://example.com/upload/{i}"),
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(
            cloud
                .add_custom_uploader(CustomUploaderDefinition::default())
                .is_err()
        );
    }
}
