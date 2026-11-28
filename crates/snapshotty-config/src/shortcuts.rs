use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{BitAnd, BitOr, BitOrAssign};

/// Platform-neutral keyboard modifier bitmask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModifierMask(pub u32);

impl ModifierMask {
    pub const NONE: Self = Self(0);
    pub const SUPER: Self = Self(1 << 0);
    pub const CONTROL: Self = Self(1 << 1);
    pub const ALT: Self = Self(1 << 2);
    pub const SHIFT: Self = Self(1 << 3);
    pub const FN: Self = Self(1 << 4);

    /// Matchable modifiers (excludes lock/numpad bits if ever masked externally).
    pub const MATCHABLE: Self =
        Self(Self::SUPER.0 | Self::CONTROL.0 | Self::ALT.0 | Self::SHIFT.0 | Self::FN.0);

    pub const fn empty() -> Self {
        Self::NONE
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn has_primary_modifier(self) -> bool {
        self.intersects(Self(Self::SUPER.0 | Self::ALT.0 | Self::CONTROL.0))
    }

    pub fn to_toml_strings(self) -> Vec<String> {
        let mut out = Vec::new();
        if self.contains(Self::SUPER) {
            out.push("super".to_string());
        }
        if self.contains(Self::CONTROL) {
            out.push("control".to_string());
        }
        if self.contains(Self::ALT) {
            out.push("alt".to_string());
        }
        if self.contains(Self::SHIFT) {
            out.push("shift".to_string());
        }
        if self.contains(Self::FN) {
            out.push("fn".to_string());
        }
        out
    }

    pub fn from_toml_strings(modifiers: &[String]) -> Result<Self, String> {
        parse_toml_modifiers(modifiers)
    }
}

impl BitOr for ModifierMask {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ModifierMask {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for ModifierMask {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Parses TOML modifier arrays (e.g. `["super", "shift"]`, `["command", "ctrl"]`, `["option"]`).
pub fn parse_toml_modifiers(modifiers: &[String]) -> Result<ModifierMask, String> {
    let mut mask = ModifierMask::NONE;
    for raw in modifiers {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "super" | "command" | "cmd" | "meta" => mask |= ModifierMask::SUPER,
            "control" | "ctrl" => mask |= ModifierMask::CONTROL,
            "alt" | "option" => mask |= ModifierMask::ALT,
            "shift" => mask |= ModifierMask::SHIFT,
            "fn" | "function" => mask |= ModifierMask::FN,
            other => return Err(format!("Unknown shortcut modifier: '{other}'")),
        }
    }
    Ok(mask)
}

/// Normalizes a key name or symbol to canonical key representation.
pub fn normalize_shortcut_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    match upper.as_str() {
        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => Some(upper),
        "A" | "B" | "C" | "D" | "E" | "F" | "G" | "H" | "I" | "J" | "K" | "L" | "M" | "N" | "O"
        | "P" | "Q" | "R" | "S" | "T" | "U" | "V" | "W" | "X" | "Y" | "Z" => Some(upper),
        "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10" | "F11" | "F12"
        | "F13" | "F14" | "F15" | "F16" | "F17" | "F18" | "F19" | "F20" => Some(upper),
        "SPACE" => Some("Space".to_string()),
        "⌫" | "DELETE" | "BACKSPACE" => Some("Backspace".to_string()),
        "↩" | "RETURN" | "ENTER" => Some("Return".to_string()),
        "⎋" | "ESC" | "ESCAPE" => Some("Escape".to_string()),
        "⇥" | "TAB" => Some("Tab".to_string()),
        "←" | "LEFT" => Some("Left".to_string()),
        "→" | "RIGHT" => Some("Right".to_string()),
        "↑" | "UP" => Some("Up".to_string()),
        "↓" | "DOWN" => Some("Down".to_string()),
        ";" | "'" | "," | "." | "/" | "\\" | "[" | "]" | "-" | "=" | "`" => Some(upper),
        _ => None,
    }
}

/// Represents a keyboard shortcut binding (`key` + `modifiers`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ShortcutConfig {
    pub key: String,
    pub modifiers: ModifierMask,
}

impl ShortcutConfig {
    pub fn new(key: impl Into<String>, modifiers: ModifierMask) -> Self {
        let raw = key.into();
        let normalized = normalize_shortcut_key(&raw).unwrap_or_else(|| raw.trim().to_string());
        Self {
            key: normalized,
            modifiers,
        }
    }

    pub fn from_toml(
        key: &str,
        modifiers: &[String],
        require_modifier: bool,
    ) -> Result<Self, String> {
        let norm_key = normalize_shortcut_key(key)
            .ok_or_else(|| format!("Unsupported shortcut key: '{key}'"))?;
        let mask = parse_toml_modifiers(modifiers)?;
        if require_modifier && mask.is_empty() {
            return Err("Shortcut requires at least one modifier".to_string());
        }
        Ok(Self {
            key: norm_key,
            modifiers: mask,
        })
    }

    pub fn matches(&self, key: &str, modifiers: ModifierMask) -> bool {
        let expected_mods = self.modifiers & ModifierMask::MATCHABLE;
        let actual_mods = modifiers & ModifierMask::MATCHABLE;
        if expected_mods != actual_mods {
            return false;
        }
        match (
            normalize_shortcut_key(key),
            normalize_shortcut_key(&self.key),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => self.key.eq_ignore_ascii_case(key.trim()),
        }
    }

    pub fn display_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.modifiers.contains(ModifierMask::CONTROL) {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.contains(ModifierMask::SUPER) {
            parts.push("Super".to_string());
        }
        if self.modifiers.contains(ModifierMask::ALT) {
            parts.push("Alt".to_string());
        }
        if self.modifiers.contains(ModifierMask::SHIFT) {
            parts.push("Shift".to_string());
        }
        if self.modifiers.contains(ModifierMask::FN) {
            parts.push("Fn".to_string());
        }
        parts.push(self.key.clone());
        parts
    }

    pub fn format_display(&self) -> String {
        self.display_parts().join("+")
    }
}

/// All 25 global shortcut actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GlobalShortcutKind {
    Fullscreen,
    Area,
    RepeatArea,
    AreaAnnotate,
    ActiveWindow,
    ScrollingCapture,
    Recording,
    PauseResumeRecording,
    TogglePenRecording,
    RestartRecording,
    DeleteRecording,
    DelayedCapture,
    DelayedFullscreen,
    Annotate,
    VideoEditor,
    CloudUploads,
    ShortcutList,
    Ocr,
    Translate,
    SmartElement,
    ObjectCutout,
    History,
    PickColor,
    MeasureScreen,
    UnifiedCapture,
}

impl GlobalShortcutKind {
    pub const ALL: [Self; 25] = [
        Self::Fullscreen,
        Self::Area,
        Self::RepeatArea,
        Self::AreaAnnotate,
        Self::ActiveWindow,
        Self::ScrollingCapture,
        Self::Recording,
        Self::PauseResumeRecording,
        Self::TogglePenRecording,
        Self::RestartRecording,
        Self::DeleteRecording,
        Self::DelayedCapture,
        Self::DelayedFullscreen,
        Self::Annotate,
        Self::VideoEditor,
        Self::CloudUploads,
        Self::ShortcutList,
        Self::Ocr,
        Self::Translate,
        Self::SmartElement,
        Self::ObjectCutout,
        Self::History,
        Self::PickColor,
        Self::MeasureScreen,
        Self::UnifiedCapture,
    ];

    pub fn config_key(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Area => "area",
            Self::RepeatArea => "repeat_area",
            Self::AreaAnnotate => "area_annotate",
            Self::ActiveWindow => "active_window",
            Self::ScrollingCapture => "scrolling_capture",
            Self::Recording => "recording",
            Self::PauseResumeRecording => "pause_resume_recording",
            Self::TogglePenRecording => "toggle_pen_recording",
            Self::RestartRecording => "restart_recording",
            Self::DeleteRecording => "delete_recording",
            Self::DelayedCapture => "delayed_capture",
            Self::DelayedFullscreen => "delayed_fullscreen",
            Self::Annotate => "annotate",
            Self::VideoEditor => "video_editor",
            Self::CloudUploads => "cloud_uploads",
            Self::ShortcutList => "shortcut_list",
            Self::Ocr => "ocr",
            Self::Translate => "translate",
            Self::SmartElement => "smart_element",
            Self::ObjectCutout => "object_cutout",
            Self::History => "history",
            Self::PickColor => "pick_color",
            Self::MeasureScreen => "measure_screen",
            Self::UnifiedCapture => "capture_toolbar",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Fullscreen => "Capture Fullscreen",
            Self::Area => "Capture Area",
            Self::RepeatArea => "Repeat Area Screenshot",
            Self::AreaAnnotate => "Capture Area & Annotate",
            Self::ActiveWindow => "Capture Active Window",
            Self::ScrollingCapture => "Scrolling Capture",
            Self::Recording => "Record Screen",
            Self::PauseResumeRecording => "Pause/Resume Recording",
            Self::TogglePenRecording => "Toggle Pen While Recording",
            Self::RestartRecording => "Restart Recording",
            Self::DeleteRecording => "Delete Recording",
            Self::DelayedCapture => "Delayed Capture",
            Self::DelayedFullscreen => "Delayed Fullscreen",
            Self::Annotate => "Open Annotate",
            Self::VideoEditor => "Open Video Editor",
            Self::CloudUploads => "Cloud Uploads",
            Self::ShortcutList => "Keyboard Shortcuts",
            Self::Ocr => "Capture Text (OCR)",
            Self::Translate => "Snip to Translate",
            Self::SmartElement => "Capture Smart Element",
            Self::ObjectCutout => "Object Cutout",
            Self::History => "Capture History",
            Self::PickColor => "Pick Color",
            Self::MeasureScreen => "Measure Screen",
            Self::UnifiedCapture => "Capture with Toolbar",
        }
    }

    pub fn is_system_conflict_relevant(self) -> bool {
        matches!(
            self,
            Self::Fullscreen | Self::Area | Self::RepeatArea | Self::Recording
        )
    }

    pub fn is_recording_session_scoped(self) -> bool {
        matches!(
            self,
            Self::PauseResumeRecording
                | Self::TogglePenRecording
                | Self::RestartRecording
                | Self::DeleteRecording
        )
    }

    pub fn recommended_shortcut(self) -> Option<ShortcutConfig> {
        match self {
            Self::PauseResumeRecording => Some(ShortcutConfig::new(
                "Space",
                ModifierMask::SUPER | ModifierMask::SHIFT,
            )),
            _ => self.default_shortcut(),
        }
    }

    pub fn default_shortcut(self) -> Option<ShortcutConfig> {
        let super_shift = ModifierMask::SUPER | ModifierMask::SHIFT;
        let alt_shift = ModifierMask::ALT | ModifierMask::SHIFT;
        match self {
            Self::Fullscreen => Some(ShortcutConfig::new("3", super_shift)),
            Self::Area => Some(ShortcutConfig::new("4", super_shift)),
            Self::RepeatArea => Some(ShortcutConfig::new(
                "4",
                ModifierMask::CONTROL | ModifierMask::SUPER | ModifierMask::SHIFT,
            )),
            Self::AreaAnnotate => Some(ShortcutConfig::new("7", super_shift)),
            Self::ActiveWindow => Some(ShortcutConfig::new("9", super_shift)),
            Self::ScrollingCapture => Some(ShortcutConfig::new("6", super_shift)),
            Self::Recording => Some(ShortcutConfig::new("5", super_shift)),
            Self::Ocr => Some(ShortcutConfig::new("2", super_shift)),
            Self::Translate => Some(ShortcutConfig::new("2", alt_shift)),
            Self::ObjectCutout => Some(ShortcutConfig::new("1", super_shift)),
            Self::Annotate => Some(ShortcutConfig::new("A", super_shift)),
            Self::VideoEditor => Some(ShortcutConfig::new("E", super_shift)),
            Self::CloudUploads => Some(ShortcutConfig::new("L", super_shift)),
            Self::ShortcutList => Some(ShortcutConfig::new("K", super_shift)),
            Self::History => Some(ShortcutConfig::new("H", super_shift)),
            Self::MeasureScreen => Some(ShortcutConfig::new("M", alt_shift)),
            // 9 unbound-by-default kinds
            Self::SmartElement
            | Self::PauseResumeRecording
            | Self::TogglePenRecording
            | Self::RestartRecording
            | Self::DeleteRecording
            | Self::DelayedCapture
            | Self::DelayedFullscreen
            | Self::PickColor
            | Self::UnifiedCapture => None,
        }
    }
}

/// Overlay-scoped capture shortcuts (`ApplicationCapture`, `ApplicationRecording`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OverlayShortcutKind {
    ApplicationCapture,
    ApplicationRecording,
}

impl OverlayShortcutKind {
    pub const ALL: [Self; 2] = [Self::ApplicationCapture, Self::ApplicationRecording];

    pub fn config_section(self) -> &'static str {
        match self {
            Self::ApplicationCapture => "shortcuts.overlay.area_application_capture",
            Self::ApplicationRecording => "shortcuts.overlay.recording_application_capture",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ApplicationCapture => "Capture Window",
            Self::ApplicationRecording => "Record Window",
        }
    }

    pub fn default_shortcut(self) -> ShortcutConfig {
        ShortcutConfig::new("A", ModifierMask::NONE)
    }
}

/// Hover-scoped Quick Access card action shortcuts (all 9 actions).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuickAccessActionKind {
    Copy,
    SaveOrOpen,
    Dismiss,
    Delete,
    Edit,
    UploadToCloud,
    PinToScreen,
    Optimize,
    CollapseToEdge,
}

impl QuickAccessActionKind {
    pub const ALL: [Self; 9] = [
        Self::Copy,
        Self::SaveOrOpen,
        Self::Dismiss,
        Self::Delete,
        Self::Edit,
        Self::UploadToCloud,
        Self::PinToScreen,
        Self::Optimize,
        Self::CollapseToEdge,
    ];

    pub fn config_key(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::SaveOrOpen => "save_or_open",
            Self::Dismiss => "dismiss",
            Self::Delete => "delete",
            Self::Edit => "edit",
            Self::UploadToCloud => "upload_to_cloud",
            Self::PinToScreen => "pin_to_screen",
            Self::Optimize => "optimize",
            Self::CollapseToEdge => "collapse_to_edge",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::SaveOrOpen => "Save / Show in Folder",
            Self::Dismiss => "Close",
            Self::Delete => "Delete",
            Self::Edit => "Edit",
            Self::UploadToCloud => "Upload to Cloud",
            Self::PinToScreen => "Pin to Screen",
            Self::Optimize => "Optimize",
            Self::CollapseToEdge => "Collapse to Edge",
        }
    }

    pub fn from_toml(s: &str) -> Option<Self> {
        match s.trim() {
            "copy" => Some(Self::Copy),
            "saveOrOpen" | "save_or_open" => Some(Self::SaveOrOpen),
            "dismiss" => Some(Self::Dismiss),
            "delete" => Some(Self::Delete),
            "edit" => Some(Self::Edit),
            "uploadToCloud" | "upload_to_cloud" => Some(Self::UploadToCloud),
            "pinToScreen" | "pin_to_screen" => Some(Self::PinToScreen),
            "optimize" => Some(Self::Optimize),
            "collapseToEdge" | "collapse_to_edge" => Some(Self::CollapseToEdge),
            _ => None,
        }
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::SaveOrOpen => "saveOrOpen",
            Self::Dismiss => "dismiss",
            Self::Delete => "delete",
            Self::Edit => "edit",
            Self::UploadToCloud => "uploadToCloud",
            Self::PinToScreen => "pinToScreen",
            Self::Optimize => "optimize",
            Self::CollapseToEdge => "collapseToEdge",
        }
    }

    pub fn default_shortcut(self) -> ShortcutConfig {
        match self {
            Self::Copy => ShortcutConfig::new("C", ModifierMask::CONTROL),
            Self::SaveOrOpen => ShortcutConfig::new("S", ModifierMask::CONTROL),
            Self::Edit => ShortcutConfig::new("E", ModifierMask::CONTROL),
            Self::UploadToCloud => ShortcutConfig::new("U", ModifierMask::CONTROL),
            Self::PinToScreen => ShortcutConfig::new("P", ModifierMask::CONTROL),
            Self::Delete => ShortcutConfig::new("Backspace", ModifierMask::CONTROL),
            Self::Dismiss => ShortcutConfig::new("W", ModifierMask::CONTROL),
            Self::Optimize => ShortcutConfig::new("O", ModifierMask::CONTROL),
            Self::CollapseToEdge => ShortcutConfig::new("H", ModifierMask::ALT),
        }
    }
}

/// Annotation editor tool types (18 user-configurable tools + internal `Mockup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnnotationToolType {
    Selection,
    Crop,
    CutOut,
    Rectangle,
    FilledRectangle,
    Oval,
    Arrow,
    Line,
    Text,
    Highlighter,
    Blur,
    Spotlight,
    Counter,
    Watermark,
    Pencil,
    Measure,
    Magnifier,
    Stamp,
    Mockup,
}

impl AnnotationToolType {
    /// Configurable tools in UI/TOML order (`Mockup` excluded — internal only).
    pub const CONFIGURABLE_TOOLS: [Self; 18] = [
        Self::Crop,
        Self::CutOut,
        Self::Selection,
        Self::Rectangle,
        Self::FilledRectangle,
        Self::Oval,
        Self::Arrow,
        Self::Line,
        Self::Text,
        Self::Highlighter,
        Self::Blur,
        Self::Spotlight,
        Self::Counter,
        Self::Measure,
        Self::Magnifier,
        Self::Stamp,
        Self::Watermark,
        Self::Pencil,
    ];

    pub const INLINE_ANNOTATE_TOOLS: [Self; 16] = [
        Self::Selection,
        Self::Rectangle,
        Self::FilledRectangle,
        Self::Oval,
        Self::Arrow,
        Self::Line,
        Self::Text,
        Self::Highlighter,
        Self::Blur,
        Self::Spotlight,
        Self::Counter,
        Self::Stamp,
        Self::Measure,
        Self::Magnifier,
        Self::Watermark,
        Self::Pencil,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Crop => "crop",
            Self::CutOut => "cutOut",
            Self::Rectangle => "rectangle",
            Self::FilledRectangle => "filledRectangle",
            Self::Oval => "oval",
            Self::Arrow => "arrow",
            Self::Line => "line",
            Self::Text => "text",
            Self::Highlighter => "highlighter",
            Self::Blur => "blur",
            Self::Spotlight => "spotlight",
            Self::Counter => "counter",
            Self::Watermark => "watermark",
            Self::Pencil => "pencil",
            Self::Measure => "measure",
            Self::Magnifier => "magnifier",
            Self::Stamp => "stamp",
            Self::Mockup => "mockup",
        }
    }

    pub fn from_raw(s: &str) -> Option<Self> {
        match s.trim() {
            "selection" => Some(Self::Selection),
            "crop" => Some(Self::Crop),
            "cutOut" => Some(Self::CutOut),
            "rectangle" => Some(Self::Rectangle),
            "filledRectangle" => Some(Self::FilledRectangle),
            "oval" => Some(Self::Oval),
            "arrow" => Some(Self::Arrow),
            "line" => Some(Self::Line),
            "text" => Some(Self::Text),
            "highlighter" => Some(Self::Highlighter),
            "blur" => Some(Self::Blur),
            "spotlight" => Some(Self::Spotlight),
            "counter" => Some(Self::Counter),
            "watermark" => Some(Self::Watermark),
            "pencil" => Some(Self::Pencil),
            "measure" => Some(Self::Measure),
            "magnifier" => Some(Self::Magnifier),
            "stamp" => Some(Self::Stamp),
            "mockup" => Some(Self::Mockup),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Selection => "Selection",
            Self::Crop => "Crop",
            Self::CutOut => "Cut Out",
            Self::Rectangle => "Rectangle",
            Self::FilledRectangle => "Filled Rectangle",
            Self::Oval => "Oval",
            Self::Arrow => "Arrow",
            Self::Line => "Line",
            Self::Text => "Text",
            Self::Highlighter => "Highlighter",
            Self::Blur => "Blur",
            Self::Spotlight => "Spotlight",
            Self::Counter => "Counter",
            Self::Watermark => "Watermark",
            Self::Pencil => "Pencil",
            Self::Measure => "Measure",
            Self::Magnifier => "Magnifier",
            Self::Stamp => "Stamp",
            Self::Mockup => "Mockup",
        }
    }

    pub fn default_shortcut(self) -> char {
        match self {
            Self::Selection => 'v',
            Self::Crop => 'c',
            Self::CutOut => 'x',
            Self::Rectangle => 'r',
            Self::FilledRectangle => 'f',
            Self::Oval => 'o',
            Self::Arrow => 'a',
            Self::Line => 'l',
            Self::Text => 't',
            Self::Highlighter => 'h',
            Self::Pencil => 'p',
            Self::Blur => 'b',
            Self::Spotlight => 's',
            Self::Counter => 'n',
            Self::Watermark => 'w',
            Self::Measure => 'u',
            Self::Stamp => 'g',
            Self::Magnifier => 'z',
            Self::Mockup => 'm',
        }
    }

    pub fn is_configurable(self) -> bool {
        self != Self::Mockup
    }

    pub fn is_inline_annotate_tool(self) -> bool {
        Self::INLINE_ANNOTATE_TOOLS.contains(&self)
    }
}

/// Annotate editor modifier+key action shortcuts (8 kinds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnnotateActionShortcutKind {
    CopyAndClose,
    ToggleSidebar,
    TogglePin,
    CloudUpload,
    AutoRedactSensitiveData,
    AutoTranslate,
    TranslateArea,
    AiPrompt,
}

impl AnnotateActionShortcutKind {
    pub const ALL: [Self; 8] = [
        Self::CopyAndClose,
        Self::ToggleSidebar,
        Self::TogglePin,
        Self::CloudUpload,
        Self::AutoRedactSensitiveData,
        Self::AutoTranslate,
        Self::TranslateArea,
        Self::AiPrompt,
    ];

    pub fn config_key(self) -> &'static str {
        match self {
            Self::CopyAndClose => "copy_and_close",
            Self::ToggleSidebar => "toggle_sidebar",
            Self::TogglePin => "toggle_pin",
            Self::CloudUpload => "cloud_upload",
            Self::AutoRedactSensitiveData => "auto_redact_sensitive_data",
            Self::AutoTranslate => "auto_translate",
            Self::TranslateArea => "translate_area",
            Self::AiPrompt => "ai_prompt",
        }
    }

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::CopyAndClose => "copyAndClose",
            Self::ToggleSidebar => "toggleSidebar",
            Self::TogglePin => "togglePin",
            Self::CloudUpload => "cloudUpload",
            Self::AutoRedactSensitiveData => "autoRedactSensitiveData",
            Self::AutoTranslate => "autoTranslate",
            Self::TranslateArea => "translateArea",
            Self::AiPrompt => "aiPrompt",
        }
    }

    pub fn from_raw(s: &str) -> Option<Self> {
        match s.trim() {
            "copyAndClose" | "copy_and_close" => Some(Self::CopyAndClose),
            "toggleSidebar" | "toggle_sidebar" => Some(Self::ToggleSidebar),
            "togglePin" | "toggle_pin" => Some(Self::TogglePin),
            "cloudUpload" | "cloud_upload" => Some(Self::CloudUpload),
            "autoRedactSensitiveData" | "auto_redact_sensitive_data" => {
                Some(Self::AutoRedactSensitiveData)
            }
            "autoTranslate" | "auto_translate" => Some(Self::AutoTranslate),
            "translateArea" | "translate_area" => Some(Self::TranslateArea),
            "aiPrompt" | "ai_prompt" => Some(Self::AiPrompt),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::CopyAndClose => "Copy & Close",
            Self::ToggleSidebar => "Toggle Sidebar",
            Self::TogglePin => "Toggle Pin",
            Self::CloudUpload => "Cloud Upload",
            Self::AutoRedactSensitiveData => "Auto Redact Sensitive Data",
            Self::AutoTranslate => "Auto Translate",
            Self::TranslateArea => "Translate Area",
            Self::AiPrompt => "Ask AI",
        }
    }

    pub fn default_shortcut(self) -> Option<ShortcutConfig> {
        match self {
            Self::CopyAndClose => Some(ShortcutConfig::new(
                "C",
                ModifierMask::CONTROL | ModifierMask::SHIFT,
            )),
            Self::ToggleSidebar => Some(ShortcutConfig::new("B", ModifierMask::CONTROL)),
            Self::TogglePin => Some(ShortcutConfig::new(
                "P",
                ModifierMask::CONTROL | ModifierMask::ALT,
            )),
            Self::CloudUpload => Some(ShortcutConfig::new("U", ModifierMask::CONTROL)),
            Self::AutoRedactSensitiveData => None,
            Self::AutoTranslate => Some(ShortcutConfig::new(
                "T",
                ModifierMask::CONTROL | ModifierMask::SHIFT,
            )),
            Self::TranslateArea => Some(ShortcutConfig::new(
                "T",
                ModifierMask::CONTROL | ModifierMask::ALT,
            )),
            Self::AiPrompt => Some(ShortcutConfig::new("K", ModifierMask::CONTROL)),
        }
    }
}

/// Video Editor action shortcut kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VideoEditorActionShortcutKind {
    AiPrompt,
}

impl VideoEditorActionShortcutKind {
    pub const ALL: [Self; 1] = [Self::AiPrompt];

    pub fn config_key(self) -> &'static str {
        match self {
            Self::AiPrompt => "ai_prompt",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::AiPrompt => "Ask AI",
        }
    }

    pub fn default_shortcut(self) -> Option<ShortcutConfig> {
        match self {
            Self::AiPrompt => Some(ShortcutConfig::new("K", ModifierMask::CONTROL)),
        }
    }
}

/// Fixed combos reserved by the Video Editor (cannot be bound to configurable Video Editor actions).
pub const RESERVED_VIDEO_EDITOR_COMBOS: &[(&str, ModifierMask)] = &[
    ("Z", ModifierMask::CONTROL),
    (
        "Z",
        ModifierMask(ModifierMask::CONTROL.0 | ModifierMask::SHIFT.0),
    ),
    ("S", ModifierMask::CONTROL),
    ("U", ModifierMask::CONTROL),
    ("B", ModifierMask::CONTROL),
    ("=", ModifierMask::CONTROL),
    ("-", ModifierMask::CONTROL),
    ("0", ModifierMask::CONTROL),
    ("C", ModifierMask::CONTROL),
    ("V", ModifierMask::CONTROL),
    ("X", ModifierMask::CONTROL),
    ("A", ModifierMask::CONTROL),
    ("W", ModifierMask::CONTROL),
    ("Q", ModifierMask::CONTROL),
    ("M", ModifierMask::CONTROL),
    ("H", ModifierMask::CONTROL),
    (",", ModifierMask::CONTROL),
];

pub fn is_reserved_video_editor_combo(config: &ShortcutConfig) -> bool {
    RESERVED_VIDEO_EDITOR_COMBOS
        .iter()
        .any(|(k, m)| config.matches(k, *m))
}

/// Complete persisted shortcut state across all namespaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutPreferences {
    pub enabled: bool,
    pub global_bindings: BTreeMap<GlobalShortcutKind, Option<ShortcutConfig>>,
    pub disabled_global_shortcuts: BTreeSet<GlobalShortcutKind>,
    pub overlay_bindings: BTreeMap<OverlayShortcutKind, Option<ShortcutConfig>>,
    pub quick_access_card_actions_enabled: bool,
    pub quick_access_card_bindings: BTreeMap<QuickAccessActionKind, Option<ShortcutConfig>>,
    pub disabled_quick_access_card_actions: BTreeSet<QuickAccessActionKind>,
    pub annotate_tool_keys: BTreeMap<AnnotationToolType, Option<char>>,
    pub disabled_annotate_tools: BTreeSet<AnnotationToolType>,
    pub annotate_action_bindings: BTreeMap<AnnotateActionShortcutKind, Option<ShortcutConfig>>,
    pub disabled_annotate_actions: BTreeSet<AnnotateActionShortcutKind>,
    pub video_editor_bindings: BTreeMap<VideoEditorActionShortcutKind, Option<ShortcutConfig>>,
    pub disabled_video_editor_actions: BTreeSet<VideoEditorActionShortcutKind>,
}

impl Default for ShortcutPreferences {
    fn default() -> Self {
        let mut global_bindings = BTreeMap::new();
        for kind in GlobalShortcutKind::ALL {
            global_bindings.insert(kind, kind.default_shortcut());
        }

        let mut overlay_bindings = BTreeMap::new();
        for kind in OverlayShortcutKind::ALL {
            overlay_bindings.insert(kind, Some(kind.default_shortcut()));
        }

        let mut quick_access_card_bindings = BTreeMap::new();
        for action in QuickAccessActionKind::ALL {
            quick_access_card_bindings.insert(action, Some(action.default_shortcut()));
        }

        let mut annotate_tool_keys = BTreeMap::new();
        for tool in AnnotationToolType::CONFIGURABLE_TOOLS {
            annotate_tool_keys.insert(tool, Some(tool.default_shortcut()));
        }

        let mut annotate_action_bindings = BTreeMap::new();
        for kind in AnnotateActionShortcutKind::ALL {
            annotate_action_bindings.insert(kind, kind.default_shortcut());
        }

        let mut video_editor_bindings = BTreeMap::new();
        for kind in VideoEditorActionShortcutKind::ALL {
            video_editor_bindings.insert(kind, kind.default_shortcut());
        }

        Self {
            enabled: false,
            global_bindings,
            disabled_global_shortcuts: BTreeSet::new(),
            overlay_bindings,
            quick_access_card_actions_enabled: true,
            quick_access_card_bindings,
            disabled_quick_access_card_actions: BTreeSet::new(),
            annotate_tool_keys,
            disabled_annotate_tools: BTreeSet::new(),
            annotate_action_bindings,
            disabled_annotate_actions: BTreeSet::new(),
            video_editor_bindings,
            disabled_video_editor_actions: BTreeSet::new(),
        }
    }
}

impl ShortcutPreferences {
    pub fn global_shortcut(&self, kind: GlobalShortcutKind) -> Option<&ShortcutConfig> {
        self.global_bindings.get(&kind).and_then(|v| v.as_ref())
    }

    pub fn is_global_enabled(&self, kind: GlobalShortcutKind) -> bool {
        !self.disabled_global_shortcuts.contains(&kind)
    }

    pub fn set_global_shortcut(
        &mut self,
        kind: GlobalShortcutKind,
        config: Option<ShortcutConfig>,
    ) {
        self.global_bindings.insert(kind, config);
    }

    pub fn set_global_enabled(&mut self, kind: GlobalShortcutKind, enabled: bool) {
        if enabled {
            self.disabled_global_shortcuts.remove(&kind);
        } else {
            self.disabled_global_shortcuts.insert(kind);
        }
    }

    pub fn overlay_shortcut(&self, kind: OverlayShortcutKind) -> Option<&ShortcutConfig> {
        self.overlay_bindings.get(&kind).and_then(|v| v.as_ref())
    }

    pub fn set_overlay_shortcut(
        &mut self,
        kind: OverlayShortcutKind,
        config: Option<ShortcutConfig>,
    ) {
        self.overlay_bindings.insert(kind, config);
    }

    pub fn quick_access_card_shortcut(
        &self,
        action: QuickAccessActionKind,
    ) -> Option<&ShortcutConfig> {
        self.quick_access_card_bindings
            .get(&action)
            .and_then(|v| v.as_ref())
    }

    pub fn is_quick_access_card_enabled(&self, action: QuickAccessActionKind) -> bool {
        !self.disabled_quick_access_card_actions.contains(&action)
    }

    pub fn set_quick_access_card_shortcut(
        &mut self,
        action: QuickAccessActionKind,
        config: Option<ShortcutConfig>,
    ) {
        self.quick_access_card_bindings.insert(action, config);
    }

    pub fn set_quick_access_card_enabled(&mut self, action: QuickAccessActionKind, enabled: bool) {
        if enabled {
            self.disabled_quick_access_card_actions.remove(&action);
        } else {
            self.disabled_quick_access_card_actions.insert(action);
        }
    }

    pub fn annotate_tool_key(&self, tool: AnnotationToolType) -> Option<char> {
        self.annotate_tool_keys.get(&tool).copied().flatten()
    }

    pub fn is_annotate_tool_enabled(&self, tool: AnnotationToolType) -> bool {
        !self.disabled_annotate_tools.contains(&tool)
    }

    pub fn set_annotate_tool_key(&mut self, tool: AnnotationToolType, key: Option<char>) {
        self.annotate_tool_keys
            .insert(tool, key.map(|c| c.to_ascii_lowercase()));
    }

    pub fn set_annotate_tool_enabled(&mut self, tool: AnnotationToolType, enabled: bool) {
        if enabled {
            self.disabled_annotate_tools.remove(&tool);
        } else {
            self.disabled_annotate_tools.insert(tool);
        }
    }

    pub fn annotate_action_shortcut(
        &self,
        kind: AnnotateActionShortcutKind,
    ) -> Option<&ShortcutConfig> {
        self.annotate_action_bindings
            .get(&kind)
            .and_then(|v| v.as_ref())
    }

    pub fn is_annotate_action_enabled(&self, kind: AnnotateActionShortcutKind) -> bool {
        !self.disabled_annotate_actions.contains(&kind)
    }

    pub fn set_annotate_action_shortcut(
        &mut self,
        kind: AnnotateActionShortcutKind,
        config: Option<ShortcutConfig>,
    ) {
        self.annotate_action_bindings.insert(kind, config);
    }

    pub fn set_annotate_action_enabled(&mut self, kind: AnnotateActionShortcutKind, enabled: bool) {
        if enabled {
            self.disabled_annotate_actions.remove(&kind);
        } else {
            self.disabled_annotate_actions.insert(kind);
        }
    }

    pub fn video_editor_shortcut(
        &self,
        kind: VideoEditorActionShortcutKind,
    ) -> Option<&ShortcutConfig> {
        self.video_editor_bindings
            .get(&kind)
            .and_then(|v| v.as_ref())
    }

    pub fn is_video_editor_enabled(&self, kind: VideoEditorActionShortcutKind) -> bool {
        !self.disabled_video_editor_actions.contains(&kind)
    }

    pub fn set_video_editor_shortcut(
        &mut self,
        kind: VideoEditorActionShortcutKind,
        config: Option<ShortcutConfig>,
    ) {
        self.video_editor_bindings.insert(kind, config);
    }

    pub fn set_video_editor_enabled(&mut self, kind: VideoEditorActionShortcutKind, enabled: bool) {
        if enabled {
            self.disabled_video_editor_actions.remove(&kind);
        } else {
            self.disabled_video_editor_actions.insert(kind);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutValidationSeverity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutOwner {
    Global(GlobalShortcutKind),
    AnnotateAction(AnnotateActionShortcutKind),
    VideoEditorAction(VideoEditorActionShortcutKind),
    QuickAccessAction(QuickAccessActionKind),
    AnnotateTool(AnnotationToolType),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutValue {
    Combo(ShortcutConfig),
    Key(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutSwapProposal {
    pub owner: ShortcutOwner,
    pub value: ShortcutValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutValidationIssue {
    pub severity: ShortcutValidationSeverity,
    pub message: String,
    pub swap_proposal: Option<ShortcutSwapProposal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutValidationDecision {
    Accept(Option<ShortcutValidationIssue>),
    Reject(ShortcutValidationIssue),
}

impl ShortcutValidationDecision {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accept(_))
    }

    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Reject(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationShortcutBinding {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub hotkey: Option<ShortcutConfig>,
}

/// Centralized validation service enforcing cross-namespace collision rules,
/// Quick Access modifier rules, and Video Editor reserved combos.
pub struct ShortcutValidationService;

impl ShortcutValidationService {
    pub fn validate_global_shortcut(
        prefs: &ShortcutPreferences,
        automations: &[AutomationShortcutBinding],
        system_conflicts: &[String],
        kind: GlobalShortcutKind,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };

        if let Some(conflict) = Self::conflicting_global(prefs, config, Some(kind)) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::Global(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if let Some(auto) = Self::conflicting_automation(automations, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by automation '{}'", auto.name),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_annotate_action(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {} in Annotate", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::AnnotateAction(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if let Some(conflict) = Self::conflicting_video_editor_action(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!(
                    "Already used by {} in Video Editor",
                    conflict.display_name()
                ),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::VideoEditorAction(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if kind.is_system_conflict_relevant()
            && let Some(sys) = system_conflicts.first()
        {
            return ShortcutValidationDecision::Accept(Some(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Warning,
                message: format!("Conflicts with system shortcut: {sys}"),
                swap_proposal: None,
            }));
        }

        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_annotate_action_shortcut(
        prefs: &ShortcutPreferences,
        kind: AnnotateActionShortcutKind,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };

        if let Some(conflict) = Self::conflicting_annotate_action(prefs, config, Some(kind)) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::AnnotateAction(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if let Some(conflict) = Self::conflicting_global(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::Global(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_video_editor_action_shortcut(
        prefs: &ShortcutPreferences,
        kind: VideoEditorActionShortcutKind,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };

        if is_reserved_video_editor_combo(config) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: "Shortcut is reserved by the Video Editor".to_string(),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_video_editor_action(prefs, config, Some(kind)) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::VideoEditorAction(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if let Some(conflict) = Self::conflicting_global(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::Global(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_quick_access_action_shortcut(
        prefs: &ShortcutPreferences,
        action: QuickAccessActionKind,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };

        if config.modifiers.contains(ModifierMask::FN) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: "Fn modifier is not supported for Quick Access card actions".to_string(),
                swap_proposal: None,
            });
        }

        if !config.modifiers.has_primary_modifier() {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: "Quick Access card actions require Super, Alt, or Control".to_string(),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_quick_access_action(prefs, config, action) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: Some(ShortcutSwapProposal {
                    owner: ShortcutOwner::QuickAccessAction(conflict),
                    value: ShortcutValue::Combo(config.clone()),
                }),
            });
        }

        if let Some(conflict) = Self::conflicting_global(prefs, config, None) {
            return ShortcutValidationDecision::Accept(Some(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Warning,
                message: format!(
                    "Shadows global shortcut {} while hovering Quick Access card",
                    conflict.display_name()
                ),
                swap_proposal: None,
            }));
        }

        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_annotate_tool_shortcut(
        prefs: &ShortcutPreferences,
        tool: AnnotationToolType,
        key: char,
    ) -> ShortcutValidationDecision {
        let lower = key.to_ascii_lowercase();
        for other in AnnotationToolType::CONFIGURABLE_TOOLS {
            if other == tool || !prefs.is_annotate_tool_enabled(other) {
                continue;
            }
            if prefs
                .annotate_tool_key(other)
                .map(|c| c.to_ascii_lowercase())
                == Some(lower)
            {
                return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                    severity: ShortcutValidationSeverity::Error,
                    message: format!("Already used by {}", other.display_name()),
                    swap_proposal: Some(ShortcutSwapProposal {
                        owner: ShortcutOwner::AnnotateTool(other),
                        value: ShortcutValue::Key(lower),
                    }),
                });
            }
        }
        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_overlay_shortcut(
        prefs: &ShortcutPreferences,
        system_conflicts: &[String],
        kind: OverlayShortcutKind,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };
        if config.modifiers.is_empty() {
            return ShortcutValidationDecision::Accept(None);
        }

        if let Some(conflict) = Self::conflicting_global(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_annotate_action(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {} in Annotate", conflict.display_name()),
                swap_proposal: None,
            });
        }

        for other in OverlayShortcutKind::ALL {
            if other == kind {
                continue;
            }
            if let Some(other_cfg) = prefs.overlay_shortcut(other)
                && !other_cfg.modifiers.is_empty()
                && other_cfg == config
            {
                return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                    severity: ShortcutValidationSeverity::Error,
                    message: format!("Already used by {}", other.display_name()),
                    swap_proposal: None,
                });
            }
        }

        if let Some(sys) = system_conflicts.first() {
            return ShortcutValidationDecision::Accept(Some(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Warning,
                message: format!("Conflicts with system shortcut: {sys}"),
                swap_proposal: None,
            }));
        }

        ShortcutValidationDecision::Accept(None)
    }

    pub fn validate_automation_shortcut(
        prefs: &ShortcutPreferences,
        automations: &[AutomationShortcutBinding],
        automation_id: &str,
        candidate: Option<&ShortcutConfig>,
    ) -> ShortcutValidationDecision {
        let Some(config) = candidate else {
            return ShortcutValidationDecision::Accept(None);
        };

        if config.modifiers.is_empty() {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: "Automation shortcut requires at least one modifier".to_string(),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_global(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {}", conflict.display_name()),
                swap_proposal: None,
            });
        }

        if let Some(auto) = Self::conflicting_automation(automations, config, Some(automation_id)) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by automation '{}'", auto.name),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_annotate_action(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!("Already used by {} in Annotate", conflict.display_name()),
                swap_proposal: None,
            });
        }

        if let Some(conflict) = Self::conflicting_video_editor_action(prefs, config, None) {
            return ShortcutValidationDecision::Reject(ShortcutValidationIssue {
                severity: ShortcutValidationSeverity::Error,
                message: format!(
                    "Already used by {} in Video Editor",
                    conflict.display_name()
                ),
                swap_proposal: None,
            });
        }

        ShortcutValidationDecision::Accept(None)
    }

    fn conflicting_global(
        prefs: &ShortcutPreferences,
        config: &ShortcutConfig,
        excluding: Option<GlobalShortcutKind>,
    ) -> Option<GlobalShortcutKind> {
        GlobalShortcutKind::ALL.into_iter().find(|&k| {
            Some(k) != excluding
                && prefs.is_global_enabled(k)
                && prefs.global_shortcut(k) == Some(config)
        })
    }

    fn conflicting_annotate_action(
        prefs: &ShortcutPreferences,
        config: &ShortcutConfig,
        excluding: Option<AnnotateActionShortcutKind>,
    ) -> Option<AnnotateActionShortcutKind> {
        AnnotateActionShortcutKind::ALL.into_iter().find(|&k| {
            Some(k) != excluding
                && prefs.is_annotate_action_enabled(k)
                && prefs.annotate_action_shortcut(k) == Some(config)
        })
    }

    fn conflicting_video_editor_action(
        prefs: &ShortcutPreferences,
        config: &ShortcutConfig,
        excluding: Option<VideoEditorActionShortcutKind>,
    ) -> Option<VideoEditorActionShortcutKind> {
        VideoEditorActionShortcutKind::ALL.into_iter().find(|&k| {
            Some(k) != excluding
                && prefs.is_video_editor_enabled(k)
                && prefs.video_editor_shortcut(k) == Some(config)
        })
    }

    fn conflicting_quick_access_action(
        prefs: &ShortcutPreferences,
        config: &ShortcutConfig,
        excluding: QuickAccessActionKind,
    ) -> Option<QuickAccessActionKind> {
        QuickAccessActionKind::ALL.into_iter().find(|&k| {
            k != excluding
                && prefs.is_quick_access_card_enabled(k)
                && prefs.quick_access_card_shortcut(k) == Some(config)
        })
    }

    fn conflicting_automation<'a>(
        automations: &'a [AutomationShortcutBinding],
        config: &ShortcutConfig,
        excluding_id: Option<&str>,
    ) -> Option<&'a AutomationShortcutBinding> {
        automations.iter().find(|a| {
            Some(a.id.as_str()) != excluding_id && a.enabled && a.hotkey.as_ref() == Some(config)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shortcut_counts_and_bindings_match_spec() {
        assert_eq!(GlobalShortcutKind::ALL.len(), 25);
        assert_eq!(QuickAccessActionKind::ALL.len(), 9);
        assert_eq!(AnnotationToolType::CONFIGURABLE_TOOLS.len(), 18);
        assert_eq!(AnnotateActionShortcutKind::ALL.len(), 8);
        assert_eq!(VideoEditorActionShortcutKind::ALL.len(), 1);

        let unbound_count = GlobalShortcutKind::ALL
            .iter()
            .filter(|k| k.default_shortcut().is_none())
            .count();
        assert_eq!(unbound_count, 9);

        assert_eq!(
            GlobalShortcutKind::PauseResumeRecording
                .recommended_shortcut()
                .unwrap()
                .format_display(),
            "Super+Shift+Space"
        );
        assert_eq!(
            GlobalShortcutKind::RepeatArea
                .default_shortcut()
                .unwrap()
                .format_display(),
            "Ctrl+Super+Shift+4"
        );
        assert!(
            GlobalShortcutKind::SmartElement
                .default_shortcut()
                .is_none()
        );
        assert_eq!(
            OverlayShortcutKind::ApplicationCapture
                .default_shortcut()
                .key,
            "A"
        );
        assert!(
            OverlayShortcutKind::ApplicationCapture
                .default_shortcut()
                .modifiers
                .is_empty()
        );
    }

    #[test]
    fn parse_toml_modifiers_and_matching() {
        let mods = parse_toml_modifiers(&[
            "command".into(),
            "option".into(),
            "ctrl".into(),
            "shift".into(),
        ])
        .unwrap();
        assert_eq!(
            mods,
            ModifierMask::SUPER | ModifierMask::ALT | ModifierMask::CONTROL | ModifierMask::SHIFT
        );

        let sc = ShortcutConfig::new("k", ModifierMask::CONTROL);
        assert!(sc.matches("K", ModifierMask::CONTROL));
        assert!(!sc.matches("K", ModifierMask::CONTROL | ModifierMask::SHIFT));
        assert_eq!(sc.format_display(), "Ctrl+K");
    }

    #[test]
    fn validation_catches_collisions_quick_access_and_reserved_video_combos() {
        let prefs = ShortcutPreferences::default();

        // Global <-> Global collision
        let area = GlobalShortcutKind::Area.default_shortcut().unwrap();
        let res = ShortcutValidationService::validate_global_shortcut(
            &prefs,
            &[],
            &[],
            GlobalShortcutKind::Fullscreen,
            Some(&area),
        );
        assert!(res.is_rejected());

        // Global <-> Annotate action collision
        let copy_close = AnnotateActionShortcutKind::CopyAndClose
            .default_shortcut()
            .unwrap();
        let res = ShortcutValidationService::validate_global_shortcut(
            &prefs,
            &[],
            &[],
            GlobalShortcutKind::Fullscreen,
            Some(&copy_close),
        );
        assert!(res.is_rejected());

        // Quick Access requires Super/Alt/Ctrl (Shift-only rejected)
        let shift_only = ShortcutConfig::new("C", ModifierMask::SHIFT);
        assert!(
            ShortcutValidationService::validate_quick_access_action_shortcut(
                &prefs,
                QuickAccessActionKind::Copy,
                Some(&shift_only),
            )
            .is_rejected()
        );

        // Quick Access rejects Fn
        let with_fn = ShortcutConfig::new("C", ModifierMask::CONTROL | ModifierMask::FN);
        assert!(
            ShortcutValidationService::validate_quick_access_action_shortcut(
                &prefs,
                QuickAccessActionKind::Copy,
                Some(&with_fn),
            )
            .is_rejected()
        );

        // Quick Access warns when shadowing global shortcut
        let res = ShortcutValidationService::validate_quick_access_action_shortcut(
            &prefs,
            QuickAccessActionKind::Copy,
            Some(&area),
        );
        match res {
            ShortcutValidationDecision::Accept(Some(issue)) => {
                assert_eq!(issue.severity, ShortcutValidationSeverity::Warning);
            }
            other => panic!("Expected warning, got {other:?}"),
        }

        // Video Editor rejects reserved combos (e.g. Ctrl+Z, Ctrl+=)
        let reserved = ShortcutConfig::new("Z", ModifierMask::CONTROL);
        assert!(
            ShortcutValidationService::validate_video_editor_action_shortcut(
                &prefs,
                VideoEditorActionShortcutKind::AiPrompt,
                Some(&reserved),
            )
            .is_rejected()
        );

        // Video Editor may reuse Annotate-only shortcuts (Ctrl+B is reserved in VE, Ctrl+Shift+T is free in VE)
        let auto_translate = AnnotateActionShortcutKind::AutoTranslate
            .default_shortcut()
            .unwrap();
        assert!(
            ShortcutValidationService::validate_video_editor_action_shortcut(
                &prefs,
                VideoEditorActionShortcutKind::AiPrompt,
                Some(&auto_translate),
            )
            .is_accepted()
        );

        // Annotate tool collision
        assert!(
            ShortcutValidationService::validate_annotate_tool_shortcut(
                &prefs,
                AnnotationToolType::Arrow,
                'r',
            )
            .is_rejected()
        );
    }
}
