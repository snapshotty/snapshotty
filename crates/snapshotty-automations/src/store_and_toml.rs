use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use snapshotty_cloud::SecretLookup;
use snapshotty_config::{
    AfterCaptureActions, AfterCaptureMatrix, AfterCaptureType, SecretStore, ShortcutConfig,
};
use snapshotty_core::SnapshottyPaths;
use thiserror::Error;
use uuid::Uuid;

use crate::models::{
    AfterCaptureAction, Automation, AutomationAiAnnotateConfig, AutomationAiProvider,
    AutomationAskChoice, AutomationAskConfig, AutomationCanvasPresetConfig,
    AutomationCaptureEventKind, AutomationCaptureMode, AutomationCaptureSpec, AutomationComparison,
    AutomationConditionConfig, AutomationConditionMatch, AutomationConditionOtherwise,
    AutomationConflictPolicy, AutomationConvertConfig, AutomationDimension,
    AutomationFailurePolicy, AutomationFileKind, AutomationFolderRef, AutomationGifConfig,
    AutomationHttpMethod, AutomationInvocation, AutomationKeyValue, AutomationLinkFormat,
    AutomationLinkStyle, AutomationLinkTemplate, AutomationOcrConfig, AutomationOpenInAppConfig,
    AutomationPredicate, AutomationPreset, AutomationRecordingOutput, AutomationRedactCategory,
    AutomationRedactConfig, AutomationRedactStyle, AutomationRef, AutomationResizeConfig,
    AutomationResizeMode, AutomationRunAutomationConfig, AutomationRunScriptConfig,
    AutomationRunShortcutConfig, AutomationSaveToFolderConfig, AutomationScriptOutput,
    AutomationScriptShell, AutomationShareService, AutomationShareSheetConfig,
    AutomationShortcutInput, AutomationShortcutOutput, AutomationSource, AutomationStep,
    AutomationStepAction, AutomationStepContent, AutomationStepKind, AutomationSystemDefault,
    AutomationTextTemplate, AutomationTranslateConfig, AutomationTriggerSlot,
    AutomationUploadConfig, AutomationUploadDestination, AutomationWebhookBodyKind,
    AutomationWebhookConfig, OptimizeImageFormat,
};
use crate::validator_and_trust::AutomationWebhookPolicy;
use crate::variables_and_runner::{AutomationEscape, AutomationVariables};

// =============================================================================
// Launch Rejection Reasons
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AutomationLaunchRejection {
    #[error("Automation not found")]
    NotFound,
    #[error("Multiple automations share that name; specify an ID")]
    AmbiguousName(Vec<Uuid>),
    #[error("Automation is disabled")]
    Disabled,
    #[error("External invocation is not enabled for this automation")]
    ExternalNotAllowed,
    #[error("URL scheme is disabled in Settings")]
    UrlSchemeDisabled,
    #[error("Automation uses a source from a newer Snapshotty version")]
    UnsupportedSource,
    #[error("Automation requires an input file")]
    NeedsFile,
    #[error("Unsupported file type: {0}")]
    UnsupportedFile(String),
    #[error("No enabled step accepts {0:?} files")]
    NoStepAcceptsFile(AutomationFileKind),
    #[error("File not found: {0}")]
    FileMissing(String),
    #[error("Screen capture permission is required")]
    PermissionRequired,
    #[error("Another capture or recording is already in progress")]
    CaptureInProgress,
    #[error("Clipboard does not contain an image")]
    ClipboardEmpty,
    #[error("Automation step chain has blocking validation issues")]
    InvalidChain,
    #[error("Imported automation requires review before running")]
    NeedsReview,
    #[error("Script and desktop action steps are disabled in Settings")]
    CodeStepsDisabled,
    #[error("External callers cannot run script steps without explicit opt-in")]
    ExternalCodeNotAllowed,
    #[error("Clipboard and folder events cannot run automations with script steps")]
    EventCodeNotAllowed,
}

impl AutomationLaunchRejection {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::AmbiguousName(_) => "ambiguous_name",
            Self::Disabled => "disabled",
            Self::ExternalNotAllowed => "external_not_allowed",
            Self::UrlSchemeDisabled => "url_scheme_disabled",
            Self::UnsupportedSource => "unsupported_source",
            Self::NeedsFile => "needs_file",
            Self::UnsupportedFile(_) => "unsupported_file",
            Self::NoStepAcceptsFile(_) => "no_step_accepts_file",
            Self::FileMissing(_) => "file_missing",
            Self::PermissionRequired => "permission_required",
            Self::CaptureInProgress => "capture_in_progress",
            Self::ClipboardEmpty => "clipboard_empty",
            Self::InvalidChain => "invalid_chain",
            Self::NeedsReview => "needs_review",
            Self::CodeStepsDisabled => "code_steps_disabled",
            Self::ExternalCodeNotAllowed => "external_code_not_allowed",
            Self::EventCodeNotAllowed => "event_code_not_allowed",
        }
    }

    /// True when the automation itself cannot run (dropping remaining queued event runs).
    pub fn stops_further_event_runs(&self) -> bool {
        matches!(
            self,
            Self::NotFound
                | Self::Disabled
                | Self::NeedsReview
                | Self::InvalidChain
                | Self::CodeStepsDisabled
                | Self::EventCodeNotAllowed
                | Self::UnsupportedSource
        )
    }
}

// =============================================================================
// Folder Access Store
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FolderBookmarkEntry {
    path: String,
}

pub struct AutomationFolderAccessStore {
    storage_path: Option<PathBuf>,
    export_dir: PathBuf,
    entries: Mutex<BTreeMap<Uuid, FolderBookmarkEntry>>,
}

impl AutomationFolderAccessStore {
    pub fn new(paths: &SnapshottyPaths, export_dir: PathBuf) -> Self {
        let storage_path = paths.data_dir.join("automation-folders.json");
        let entries = fs::read(&storage_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<BTreeMap<Uuid, FolderBookmarkEntry>>(&b).ok())
            .unwrap_or_default();
        Self {
            storage_path: Some(storage_path),
            export_dir,
            entries: Mutex::new(entries),
        }
    }

    pub fn in_memory(export_dir: PathBuf) -> Self {
        Self {
            storage_path: None,
            export_dir,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn register(&self, folder: &Path) -> Uuid {
        let canonical = folder
            .canonicalize()
            .unwrap_or_else(|_| folder.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let mut entries = self.entries.lock().unwrap();
        if let Some((existing_id, _)) = entries.iter().find(|(_, e)| e.path == canonical) {
            return *existing_id;
        }
        let id = Uuid::new_v4();
        entries.insert(id, FolderBookmarkEntry { path: canonical });
        self.persist_locked(&entries);
        id
    }

    pub fn register_with_id(&self, id: Uuid, folder: &Path) {
        let path_str = folder.to_string_lossy().into_owned();
        let mut entries = self.entries.lock().unwrap();
        entries.insert(id, FolderBookmarkEntry { path: path_str });
        self.persist_locked(&entries);
    }

    pub fn resolve(&self, folder_ref: AutomationFolderRef) -> Option<PathBuf> {
        let candidate = match folder_ref {
            AutomationFolderRef::ExportDirectory => self.export_dir.clone(),
            AutomationFolderRef::Bookmark(id) => {
                let entries = self.entries.lock().unwrap();
                PathBuf::from(&entries.get(&id)?.path)
            }
        };
        if candidate.is_dir() {
            Some(candidate)
        } else {
            None
        }
    }

    pub fn path(&self, folder_ref: AutomationFolderRef) -> Option<String> {
        match folder_ref {
            AutomationFolderRef::ExportDirectory => {
                Some(self.export_dir.to_string_lossy().into_owned())
            }
            AutomationFolderRef::Bookmark(id) => {
                let entries = self.entries.lock().unwrap();
                entries.get(&id).map(|e| e.path.clone())
            }
        }
    }

    fn persist_locked(&self, entries: &BTreeMap<Uuid, FolderBookmarkEntry>) {
        if let Some(path) = &self.storage_path {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(entries) {
                let _ = atomic_write(path, &bytes);
            }
        }
    }
}

// =============================================================================
// Secret Store (`{secret:NAME}` + Masking)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AutomationSecretError {
    #[error("Invalid secret name")]
    InvalidName,
    #[error("A secret with that name already exists")]
    DuplicateName,
    #[error("Secret value cannot be empty")]
    EmptyValue,
    #[error(
        "Maximum number of secrets ({}) reached",
        AutomationSecretStore::MAX_SECRETS
    )]
    LimitReached,
    #[error("Secret not found: {0}")]
    NotFound(String),
    #[error("Secret storage failure: {0}")]
    Storage(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationSecretEntry {
    pub name: String,
    pub id: Uuid,
}

enum SecretStorageBackend {
    Vault(SecretStore),
    Memory(Mutex<BTreeMap<String, String>>),
}

pub struct AutomationSecretStore {
    index_path: Option<PathBuf>,
    entries: Mutex<Vec<AutomationSecretEntry>>,
    backend: SecretStorageBackend,
}

impl AutomationSecretStore {
    pub const SERVICE: &'static str = "snapshotty.automations";
    pub const MAX_NAME_LENGTH: usize = 64;
    pub const MAX_SECRETS: usize = 50;
    pub const MASK_TEXT: &'static str = "••••";

    pub fn new(paths: &SnapshottyPaths) -> Self {
        let index_path = paths.data_dir.join("automation-secrets.json");
        let entries = fs::read(&index_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<AutomationSecretEntry>>(&b).ok())
            .unwrap_or_default();
        Self {
            index_path: Some(index_path),
            entries: Mutex::new(entries),
            backend: SecretStorageBackend::Vault(SecretStore::new(paths)),
        }
    }

    pub fn new_vault_only(paths: &SnapshottyPaths) -> Self {
        let index_path = paths.data_dir.join("automation-secrets.json");
        let entries = fs::read(&index_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<AutomationSecretEntry>>(&b).ok())
            .unwrap_or_default();
        Self {
            index_path: Some(index_path),
            entries: Mutex::new(entries),
            backend: SecretStorageBackend::Vault(SecretStore::new_vault_only(paths)),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            index_path: None,
            entries: Mutex::new(Vec::new()),
            backend: SecretStorageBackend::Memory(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn is_valid_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= Self::MAX_NAME_LENGTH
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    }

    pub fn names(&self) -> Vec<String> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.name.clone())
            .collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.entries.lock().unwrap().iter().any(|e| e.name == name)
    }

    pub fn value(&self, name: &str) -> Option<String> {
        let account = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .find(|e| e.name == name)
                .map(|e| e.id.hyphenated().to_string())?
        };
        match &self.backend {
            SecretStorageBackend::Vault(store) => store.get(Self::SERVICE, &account).ok().flatten(),
            SecretStorageBackend::Memory(map) => map.lock().unwrap().get(&account).cloned(),
        }
    }

    pub fn set(&self, raw_name: &str, value: &str) -> Result<(), AutomationSecretError> {
        let name = raw_name.trim();
        if !Self::is_valid_name(name) {
            return Err(AutomationSecretError::InvalidName);
        }
        if value.is_empty() {
            return Err(AutomationSecretError::EmptyValue);
        }
        let mut entries = self.entries.lock().unwrap();
        if let Some(existing) = entries.iter().find(|e| e.name == name) {
            let account = existing.id.hyphenated().to_string();
            self.write_secret(&account, value)?;
            return Ok(());
        }
        if entries.len() >= Self::MAX_SECRETS {
            return Err(AutomationSecretError::LimitReached);
        }
        let entry = AutomationSecretEntry {
            name: name.to_string(),
            id: Uuid::new_v4(),
        };
        self.write_secret(&entry.id.hyphenated().to_string(), value)?;
        entries.push(entry);
        entries.sort_by_key(|a| a.name.to_ascii_lowercase());
        self.persist_locked(&entries);
        Ok(())
    }

    pub fn rename(&self, old_name: &str, raw_new_name: &str) -> Result<(), AutomationSecretError> {
        let new_name = raw_new_name.trim();
        if !Self::is_valid_name(new_name) {
            return Err(AutomationSecretError::InvalidName);
        }
        let mut entries = self.entries.lock().unwrap();
        if new_name != old_name && entries.iter().any(|e| e.name == new_name) {
            return Err(AutomationSecretError::DuplicateName);
        }
        let Some(entry) = entries.iter_mut().find(|e| e.name == old_name) else {
            return Err(AutomationSecretError::NotFound(old_name.to_string()));
        };
        entry.name = new_name.to_string();
        entries.sort_by_key(|a| a.name.to_ascii_lowercase());
        self.persist_locked(&entries);
        Ok(())
    }

    pub fn delete(&self, name: &str) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(pos) = entries.iter().position(|e| e.name == name) {
            let removed = entries.remove(pos);
            let account = removed.id.hyphenated().to_string();
            match &self.backend {
                SecretStorageBackend::Vault(store) => {
                    let _ = store.delete(Self::SERVICE, &account);
                }
                SecretStorageBackend::Memory(map) => {
                    map.lock().unwrap().remove(&account);
                }
            }
            self.persist_locked(&entries);
        }
    }

    fn write_secret(&self, account: &str, value: &str) -> Result<(), AutomationSecretError> {
        match &self.backend {
            SecretStorageBackend::Vault(store) => store
                .set(Self::SERVICE, account, value)
                .map_err(|e| AutomationSecretError::Storage(e.to_string())),
            SecretStorageBackend::Memory(map) => {
                map.lock()
                    .unwrap()
                    .insert(account.to_string(), value.to_string());
                Ok(())
            }
        }
    }

    fn persist_locked(&self, entries: &[AutomationSecretEntry]) {
        if let Some(path) = &self.index_path {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(bytes) = serde_json::to_vec_pretty(entries) {
                let _ = atomic_write(path, &bytes);
            }
        }
    }

    /// Extracts `{secret:NAME}` references in order of first appearance.
    pub fn references(template: &str) -> Vec<String> {
        let mut names = Vec::new();
        let mut rest = template;
        while let Some(pos) = rest.find("{secret:") {
            let after = &rest[pos + "{secret:".len()..];
            let Some(close) = after.find('}') else {
                break;
            };
            let name = &after[..close];
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
            rest = &after[close + 1..];
        }
        names
    }

    pub fn resolve_template<F>(
        template: &str,
        escape: AutomationEscape,
        resolve: F,
    ) -> Result<(String, Vec<String>), AutomationSecretError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut text = template.to_string();
        let mut values = Vec::new();
        for name in Self::references(template) {
            let val =
                resolve(&name).ok_or_else(|| AutomationSecretError::NotFound(name.clone()))?;
            let escaped = AutomationVariables::escaped(&val, escape);
            text = text.replace(&format!("{{secret:{name}}}"), &escaped);
            values.push(val);
        }
        Ok((text, values))
    }

    /// Masks all secret values (length >= 3, longest first) with `••••`.
    pub fn mask<'a, I>(text: &str, values: I) -> String
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut sorted: Vec<&'a str> = values
            .into_iter()
            .filter(|v| v.chars().count() >= 3)
            .collect();
        sorted.sort_by_key(|b| std::cmp::Reverse(b.len()));
        sorted.dedup();
        let mut masked = text.to_string();
        for val in sorted {
            masked = masked.replace(val, Self::MASK_TEXT);
        }
        masked
    }
}

impl SecretLookup for AutomationSecretStore {
    fn secret_value(&self, name: &str) -> Option<String> {
        self.value(name)
    }
}

// =============================================================================
// Automation Store (20-Item Cap + System Defaults + Slot Queries)
// =============================================================================

type SystemDefaultCallback = Arc<dyn Fn(AfterCaptureType, AfterCaptureActions) + Send + Sync>;

pub struct AutomationStore {
    automations: Vec<Automation>,
    system_automations: Vec<Automation>,
    undecodable_entries: Vec<serde_json::Value>,
    seeded: bool,
    data_dir: Option<PathBuf>,
    on_system_default_changed: Option<SystemDefaultCallback>,
}

impl AutomationStore {
    pub const MAX_AUTOMATIONS: usize = 20;

    pub fn new(paths: &SnapshottyPaths, initial_matrix: Option<&AfterCaptureMatrix>) -> Self {
        let data_dir = paths.data_dir.clone();
        let items_path = data_dir.join("automations.json");
        let seeded_path = data_dir.join("automations-seeded.flag");
        let (automations, undecodable_entries) = Self::load_entries(&items_path);
        let seeded = seeded_path.exists();

        let mut store = Self {
            automations,
            system_automations: Vec::new(),
            undecodable_entries,
            seeded,
            data_dir: Some(data_dir),
            on_system_default_changed: None,
        };
        store.seed_presets_if_needed();
        store.load_system_defaults(initial_matrix);
        store
    }

    pub fn in_memory(seed_presets: bool, initial_matrix: Option<&AfterCaptureMatrix>) -> Self {
        let mut store = Self {
            automations: Vec::new(),
            system_automations: Vec::new(),
            undecodable_entries: Vec::new(),
            seeded: !seed_presets,
            data_dir: None,
            on_system_default_changed: None,
        };
        if seed_presets {
            store.seed_presets_if_needed();
        }
        store.load_system_defaults(initial_matrix);
        store
    }

    /// Detached read-only copy for running automations without holding the live store's lock.
    /// It never persists and has no change callbacks.
    pub fn snapshot(&self) -> Self {
        Self {
            automations: self.automations.clone(),
            system_automations: self.system_automations.clone(),
            undecodable_entries: Vec::new(),
            seeded: true,
            data_dir: None,
            on_system_default_changed: None,
        }
    }

    pub fn set_on_system_default_changed<F>(&mut self, callback: F)
    where
        F: Fn(AfterCaptureType, AfterCaptureActions) + Send + Sync + 'static,
    {
        self.on_system_default_changed = Some(Arc::new(callback));
    }

    pub fn automations(&self) -> &[Automation] {
        &self.automations
    }

    pub fn system_automations(&self) -> &[Automation] {
        &self.system_automations
    }

    pub fn can_add(&self) -> bool {
        self.automations.len() < Self::MAX_AUTOMATIONS
    }

    pub fn automation(&self, id: Uuid) -> Option<&Automation> {
        self.automations
            .iter()
            .find(|a| a.id == id)
            .or_else(|| self.system_automations.iter().find(|a| a.id == id))
    }

    /// Resolves a string reference (UUID or case-insensitive trimmed name/display name).
    pub fn resolve(&self, ref_str: &str) -> Result<&Automation, AutomationLaunchRejection> {
        self.resolve_ref(&AutomationRef::parse(ref_str))
    }

    pub fn resolve_ref(
        &self,
        reference: &AutomationRef,
    ) -> Result<&Automation, AutomationLaunchRejection> {
        match reference {
            AutomationRef::Id(id) => self
                .automation(*id)
                .ok_or(AutomationLaunchRejection::NotFound),
            AutomationRef::Name(raw) => {
                let wanted = Self::name_key(raw);
                if wanted.is_empty() {
                    return Err(AutomationLaunchRejection::NotFound);
                }
                let matches: Vec<&Automation> = self
                    .automations
                    .iter()
                    .filter(|a| {
                        Self::name_key(&a.name) == wanted
                            || Self::name_key(a.display_name()) == wanted
                    })
                    .collect();
                match matches.len() {
                    0 => Err(AutomationLaunchRejection::NotFound),
                    1 => Ok(matches[0]),
                    _ => Err(AutomationLaunchRejection::AmbiguousName(
                        matches.into_iter().map(|a| a.id).collect(),
                    )),
                }
            }
        }
    }

    pub fn duplicate_name_ids(&self, automation: &Automation) -> Vec<Uuid> {
        let key = Self::name_key(automation.display_name());
        if key.is_empty() {
            return Vec::new();
        }
        self.automations
            .iter()
            .filter(|a| a.id != automation.id && Self::name_key(a.display_name()) == key)
            .map(|a| a.id)
            .collect()
    }

    pub fn automations_for_slot(
        &self,
        slot: AutomationTriggerSlot,
        file_kind: Option<AutomationFileKind>,
    ) -> Vec<&Automation> {
        self.automations
            .iter()
            .filter(|a| {
                if !a.enabled || a.has_unsupported_source() {
                    return false;
                }
                let in_slot = match slot {
                    AutomationTriggerSlot::MenuBar => {
                        a.shows_in_menu_bar() && a.runs_without_input()
                    }
                    AutomationTriggerSlot::QuickAccess => a.shows_in_quick_access(),
                    AutomationTriggerSlot::History => a.shows_in_history(),
                    AutomationTriggerSlot::External => a.external_invocation,
                    AutomationTriggerSlot::FileManager => a.shows_in_file_manager(),
                    AutomationTriggerSlot::CaptureToolbar => {
                        a.shows_in_capture_toolbar() && !a.needs_review
                    }
                };
                if !in_slot {
                    return false;
                }
                match file_kind {
                    Some(kind) => a.accepts_file(kind),
                    None => true,
                }
            })
            .collect()
    }

    // --- System Defaults (M6) ---

    pub fn default_automation(&self, capture_type: AfterCaptureType) -> Automation {
        self.system_automations
            .iter()
            .find(|a| a.system_capture_type() == Some(capture_type))
            .cloned()
            .unwrap_or_else(|| {
                AutomationSystemDefault::make(
                    capture_type,
                    &AutomationSystemDefault::default_matrix(capture_type),
                    None,
                )
            })
    }

    pub fn default_matrix(&self, capture_type: AfterCaptureType) -> AfterCaptureActions {
        let auto = self.default_automation(capture_type);
        AutomationSystemDefault::lenient_matrix(&auto, capture_type)
    }

    pub fn set_default_matrix_action(
        &mut self,
        action: AfterCaptureAction,
        capture_type: AfterCaptureType,
        enabled: bool,
    ) {
        let current = self.default_automation(capture_type);
        let updated =
            AutomationSystemDefault::setting_matrix_cell(action, enabled, &current, capture_type);
        self.update_system_default(updated);
    }

    pub fn reset_default_automation(&mut self, capture_type: AfterCaptureType) {
        let current = self.default_automation(capture_type);
        let matrix = AutomationSystemDefault::lenient_matrix(&current, capture_type);
        let mut simple = AutomationSystemDefault::make(capture_type, &matrix, Some(&current));
        simple.name = AutomationSystemDefault::stored_name(capture_type).to_string();
        self.update_system_default(simple);
    }

    pub fn replace_system_defaults(&mut self, imported: &[Automation]) {
        for auto in imported.iter().filter(|a| a.is_system_default()) {
            self.update_system_default(auto.clone());
        }
    }

    fn update_system_default(&mut self, mut automation: Automation) {
        let Some(capture_type) = automation.system_capture_type() else {
            return;
        };
        automation.id = AutomationSystemDefault::id(capture_type);
        automation.preset_id = Some(AutomationSystemDefault::preset_id(capture_type).to_string());
        let normalized = automation.normalized();

        if let Some(idx) = self
            .system_automations
            .iter()
            .position(|a| a.system_capture_type() == Some(capture_type))
        {
            if self.system_automations[idx] == normalized {
                return;
            }
            self.system_automations[idx] = normalized.clone();
        } else {
            self.system_automations.push(normalized.clone());
        }
        self.persist_system_defaults();
        if let Some(cb) = &self.on_system_default_changed {
            cb(
                capture_type,
                AutomationSystemDefault::lenient_matrix(&normalized, capture_type),
            );
        }
    }

    // --- User Mutations ---

    pub fn add(&mut self, automation: Automation) -> bool {
        if !self.can_add() || automation.is_system_default() {
            return false;
        }
        self.automations.push(automation.normalized());
        self.persist();
        true
    }

    pub fn update(&mut self, automation: Automation) {
        if automation.is_system_default() {
            self.update_system_default(automation);
            return;
        }
        let Some(idx) = self.automations.iter().position(|a| a.id == automation.id) else {
            return;
        };
        let normalized = automation.normalized();
        if self.automations[idx] != normalized {
            self.automations[idx] = normalized;
            self.persist();
        }
    }

    pub fn duplicate(&mut self, id: Uuid) -> Option<Automation> {
        if !self.can_add() {
            return None;
        }
        let original = self.automation(id)?.clone();
        if original.is_system_default() {
            return None;
        }
        let mut copy = original.clone();
        copy.id = Uuid::new_v4();
        copy.name = format!("{} Copy", original.display_name());
        copy.preset_id = None;
        copy.set_hotkey(None);

        let mut id_map = BTreeMap::new();
        copy.steps = copy
            .steps
            .into_iter()
            .map(|mut step| {
                let fresh_id = Uuid::new_v4();
                id_map.insert(step.id, fresh_id);
                step.id = fresh_id;
                step
            })
            .collect();

        if let Some(canvas) = &copy.canvas {
            for step in canvas.detached.iter().flatten() {
                id_map.insert(step.id, Uuid::new_v4());
            }
            copy.canvas = Some(canvas.remapped(&id_map));
        }

        let normalized = copy.normalized();
        if let Some(idx) = self.automations.iter().position(|a| a.id == id) {
            self.automations.insert(idx + 1, normalized.clone());
        } else {
            self.automations.push(normalized.clone());
        }
        self.persist();
        Some(normalized)
    }

    pub fn delete(&mut self, id: Uuid) {
        let before = self.automations.len();
        self.automations.retain(|a| a.id != id);
        if self.automations.len() != before {
            self.persist();
        }
    }

    pub fn move_items(&mut self, from_indices: &[usize], to_offset: usize) {
        let mut unique: Vec<usize> = from_indices
            .iter()
            .copied()
            .filter(|&i| i < self.automations.len())
            .collect();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return;
        }

        let moving: Vec<Automation> = unique
            .iter()
            .map(|&i| self.automations[i].clone())
            .collect();
        for &idx in unique.iter().rev() {
            self.automations.remove(idx);
        }
        let removed_before = unique.iter().filter(|&&i| i < to_offset).count();
        let insert_at = to_offset
            .saturating_sub(removed_before)
            .min(self.automations.len());
        self.automations.splice(insert_at..insert_at, moving);
        self.persist();
    }

    pub fn set_enabled(&mut self, id: Uuid, enabled: bool) {
        if let Some(mut auto) = self.automation(id).cloned() {
            auto.enabled = enabled;
            self.update(auto);
        }
    }

    pub fn set_hotkey(&mut self, id: Uuid, shortcut: Option<ShortcutConfig>) {
        if let Some(mut auto) = self.automation(id).cloned() {
            auto.set_hotkey(shortcut);
            self.update(auto);
        }
    }

    pub fn missing_presets(&self) -> Vec<AutomationPreset> {
        let present: BTreeSet<&str> = self
            .automations
            .iter()
            .filter_map(|a| a.preset_id.as_deref())
            .collect();
        AutomationPreset::ALL
            .into_iter()
            .filter(|p| !present.contains(p.id()))
            .collect()
    }

    pub fn restore_missing_presets(&mut self) {
        let missing: BTreeSet<AutomationPreset> = self.missing_presets().into_iter().collect();
        if missing.is_empty() {
            return;
        }
        for preset in AutomationPreset::creation_order() {
            if missing.contains(&preset) && self.can_add() {
                let auto = preset.make_automation(|target_preset| {
                    self.automations
                        .iter()
                        .find(|a| a.preset_id.as_deref() == Some(target_preset.id()))
                        .map(|a| a.id)
                });
                self.automations.push(auto);
            }
        }
        self.persist();
    }

    pub fn replace_all(&mut self, new_automations: Vec<Automation>) {
        self.replace_system_defaults(&new_automations);
        self.automations = new_automations
            .into_iter()
            .filter(|a| !a.is_system_default())
            .take(Self::MAX_AUTOMATIONS)
            .map(|a| a.normalized())
            .collect();
        self.mark_seeded();
        self.persist();
    }

    // --- Persistence & Seeding ---

    fn seed_presets_if_needed(&mut self) {
        if self.seeded {
            return;
        }
        self.mark_seeded();
        if self.automations.is_empty() && self.undecodable_entries.is_empty() {
            for preset in AutomationPreset::creation_order() {
                let auto = preset.make_automation(|target_preset| {
                    self.automations
                        .iter()
                        .find(|a| a.preset_id.as_deref() == Some(target_preset.id()))
                        .map(|a| a.id)
                });
                self.automations.push(auto);
            }
            let catalog: Vec<&str> = AutomationPreset::ALL.iter().map(|p| p.id()).collect();
            self.automations.sort_by_key(|a| {
                a.preset_id
                    .as_deref()
                    .and_then(|pid| catalog.iter().position(|&c| c == pid))
                    .unwrap_or(usize::MAX)
            });
            self.persist();
        }
    }

    fn load_system_defaults(&mut self, initial_matrix: Option<&AfterCaptureMatrix>) {
        let mut loaded: Vec<Automation> = Vec::new();
        if let Some(dir) = &self.data_dir {
            let sys_path = dir.join("automations-system-defaults.json");
            if let Ok(bytes) = fs::read(&sys_path)
                && let Ok(entries) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes)
            {
                for entry in entries {
                    if let Ok(auto) = serde_json::from_value::<Automation>(entry)
                        && auto.is_system_default()
                    {
                        loaded.push(auto);
                    }
                }
            }
        }

        let mut migrated = false;
        for capture_type in [AfterCaptureType::Screenshot, AfterCaptureType::Recording] {
            if !loaded
                .iter()
                .any(|a| a.system_capture_type() == Some(capture_type))
            {
                let matrix = initial_matrix
                    .map(|m| AutomationSystemDefault::matrix_from_config(m, capture_type))
                    .unwrap_or_else(|| AutomationSystemDefault::default_matrix(capture_type));
                loaded.push(AutomationSystemDefault::make(capture_type, &matrix, None));
                migrated = true;
            }
        }

        self.system_automations = [AfterCaptureType::Screenshot, AfterCaptureType::Recording]
            .into_iter()
            .filter_map(|t| {
                loaded
                    .iter()
                    .find(|a| a.system_capture_type() == Some(t))
                    .map(Automation::normalized)
            })
            .collect();

        if migrated {
            self.persist_system_defaults();
        }
    }

    fn mark_seeded(&mut self) {
        self.seeded = true;
        if let Some(dir) = &self.data_dir {
            let _ = fs::create_dir_all(dir);
            let _ = atomic_write(&dir.join("automations-seeded.flag"), b"1");
        }
    }

    fn persist(&self) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let _ = fs::create_dir_all(dir);
        let mut all_entries: Vec<serde_json::Value> = self
            .automations
            .iter()
            .filter_map(|a| serde_json::to_value(a).ok())
            .collect();
        all_entries.extend(self.undecodable_entries.iter().cloned());
        if let Ok(bytes) = serde_json::to_vec_pretty(&all_entries) {
            let _ = atomic_write(&dir.join("automations.json"), &bytes);
        }
    }

    fn persist_system_defaults(&self) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let _ = fs::create_dir_all(dir);
        if let Ok(bytes) = serde_json::to_vec_pretty(&self.system_automations) {
            let _ = atomic_write(&dir.join("automations-system-defaults.json"), &bytes);
        }
    }

    fn load_entries(path: &Path) -> (Vec<Automation>, Vec<serde_json::Value>) {
        let Ok(bytes) = fs::read(path) else {
            return (Vec::new(), Vec::new());
        };
        let Ok(entries) = serde_json::from_slice::<Vec<serde_json::Value>>(&bytes) else {
            return (Vec::new(), Vec::new());
        };
        let mut automations = Vec::new();
        let mut undecodable = Vec::new();
        for entry in entries {
            match serde_json::from_value::<Automation>(entry.clone()) {
                Ok(auto) => automations.push(auto),
                Err(_) => undecodable.push(entry),
            }
        }
        (automations, undecodable)
    }

    fn name_key(raw: &str) -> String {
        raw.trim().to_lowercase()
    }
}

// =============================================================================
// Keyed TOML Codec (`[automations.<uuid>]` + `.steps.<nn>` + `.predicates.<mm>`)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationTomlParseResult {
    /// `None` when the TOML document contains no `[automations]` section.
    pub automations: Option<Vec<Automation>>,
    pub warnings: Vec<String>,
}

struct SimpleTomlBuilder {
    lines: Vec<String>,
}

impl SimpleTomlBuilder {
    fn new() -> Self {
        Self { lines: Vec::new() }
    }

    fn section(&mut self, header: &str) {
        if !self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.lines.push(format!("[{header}]"));
    }

    fn kv_str(&mut self, key: &str, value: &str) {
        self.lines.push(format!("{key} = {}", Self::quote(value)));
    }

    fn kv_bool(&mut self, key: &str, value: bool) {
        self.lines
            .push(format!("{key} = {}", if value { "true" } else { "false" }));
    }

    fn kv_int(&mut self, key: &str, value: i64) {
        self.lines.push(format!("{key} = {value}"));
    }

    fn kv_str_array(&mut self, key: &str, values: &[String]) {
        let items: Vec<String> = values.iter().map(|s| Self::quote(s)).collect();
        self.lines.push(format!("{key} = [{}]", items.join(", ")));
    }

    fn quote(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('"');
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    fn finish(self) -> String {
        if self.lines.is_empty() {
            String::new()
        } else {
            self.lines.join("\n") + "\n"
        }
    }
}

pub struct AutomationTomlCodec;

impl AutomationTomlCodec {
    pub const SECTION: &'static str = "automations";
    pub const INPUT_TOKEN: &'static str = "input";
    pub const CLIPBOARD_TOKEN: &'static str = "clipboard";

    pub fn step_key(index: usize) -> String {
        format!("{:02}", index + 1)
    }

    pub fn capture_event_token(
        kinds: Option<&BTreeSet<AutomationCaptureEventKind>>,
    ) -> &'static str {
        let Some(k) = kinds else {
            return "off";
        };
        let has_s = k.contains(&AutomationCaptureEventKind::Screenshot);
        let has_r = k.contains(&AutomationCaptureEventKind::Recording);
        match (has_s, has_r) {
            (true, true) => "both",
            (true, false) => "screenshot",
            (false, true) => "recording",
            (false, false) => "off",
        }
    }

    pub fn parse_capture_event_token(token: &str) -> Option<BTreeSet<AutomationCaptureEventKind>> {
        match token.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Some(BTreeSet::new()),
            "screenshot" => Some(BTreeSet::from([AutomationCaptureEventKind::Screenshot])),
            "recording" => Some(BTreeSet::from([AutomationCaptureEventKind::Recording])),
            "both" => Some(BTreeSet::from([
                AutomationCaptureEventKind::Screenshot,
                AutomationCaptureEventKind::Recording,
            ])),
            _ => None,
        }
    }

    pub fn collapse_home(path: &str) -> String {
        let Some(home) = dirs::home_dir() else {
            return path.to_string();
        };
        let home_str = home.to_string_lossy();
        if path == home_str.as_ref() {
            "~".to_string()
        } else if let Some(rest) = path.strip_prefix(&format!("{home_str}/")) {
            format!("~/{rest}")
        } else {
            path.to_string()
        }
    }

    pub fn expand_home(path: &str) -> String {
        if path == "~" {
            return dirs::home_dir()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string());
        }
        if let Some(rest) = path.strip_prefix("~/")
            && let Some(home) = dirs::home_dir()
        {
            return home.join(rest).to_string_lossy().into_owned();
        }
        path.to_string()
    }

    /// Exports user automations (plus any customized system defaults) as keyed TOML tables,
    /// including `[automations.<uuid>.steps.<nn>]` and `[automations.<uuid>.steps.<nn>.predicates.<mm>]`.
    pub fn encode(
        automations: &[Automation],
        folder_store: Option<&AutomationFolderAccessStore>,
    ) -> String {
        let mut w = SimpleTomlBuilder::new();
        w.section(Self::SECTION);

        for (index, automation) in automations.iter().enumerate() {
            if automation.is_system_default() && !automation.is_customized_system_default() {
                continue;
            }
            let id_str = automation.id.hyphenated().to_string();
            let auto_section = format!("{}.{id_str}", Self::SECTION);
            w.section(&auto_section);
            w.kv_int("order", index as i64);
            w.kv_str("name", &automation.name);
            if let Ok(json_str) = serde_json::to_string(automation) {
                w.kv_str("data", &json_str);
            }

            let capture_token = match &automation.source {
                AutomationSource::Capture { mode, .. } => mode.toml_token(),
                AutomationSource::Input => Self::INPUT_TOKEN,
                AutomationSource::ClipboardImage => Self::CLIPBOARD_TOKEN,
                AutomationSource::Unsupported(_) => continue,
            };

            if let Some(pid) = &automation.preset_id {
                w.kv_str("preset", pid);
            }
            w.kv_bool("enabled", automation.enabled);
            w.kv_str("capture", capture_token);
            if let Some(spec) = automation.capture_spec() {
                w.kv_bool("save_to_export", spec.save_to_export_directory);
                if spec.mode.is_recording() {
                    w.kv_str("recording_output", spec.recording_output.raw_value());
                }
            }
            if let Some(hotkey) = automation.hotkey() {
                w.kv_str("shortcut_key", &hotkey.key);
                w.kv_str_array("shortcut_modifiers", &hotkey.modifiers.to_toml_strings());
            }
            w.kv_bool("menu_bar", automation.shows_in_menu_bar());
            w.kv_bool("quick_access", automation.shows_in_quick_access());
            w.kv_bool("history", automation.shows_in_history());
            w.kv_bool("finder", automation.shows_in_file_manager());
            w.kv_bool("capture_toolbar", automation.shows_in_capture_toolbar());
            w.kv_str(
                "capture_event",
                Self::capture_event_token(automation.capture_event()),
            );
            w.kv_bool("clipboard_event", automation.runs_on_clipboard_change());

            let watch_path = automation
                .folder_watch()
                .and_then(|(f_ref, f_path)| {
                    f_ref
                        .and_then(|r| folder_store.and_then(|fs| fs.path(r)))
                        .or_else(|| f_path.map(ToString::to_string))
                })
                .map(|p| Self::collapse_home(&p))
                .unwrap_or_default();
            w.kv_str("watch_folder", &watch_path);
            w.kv_bool("external_invocation", automation.external_invocation);

            let migrated_steps: Vec<AutomationStep> =
                automation.steps.iter().flat_map(|s| s.migrated()).collect();
            for (step_idx, step) in migrated_steps.iter().enumerate() {
                let step_section = format!("{auto_section}.steps.{}", Self::step_key(step_idx));
                w.section(&step_section);
                Self::write_step(step, &mut w, &step_section, folder_store);
            }
        }

        w.finish()
    }

    /// Exports user automations + customized system defaults directly from an `AutomationStore`.
    pub fn encode_store(
        store: &AutomationStore,
        folder_store: Option<&AutomationFolderAccessStore>,
    ) -> String {
        let mut combined: Vec<Automation> = store.automations().to_vec();
        for sys in store.system_automations() {
            if sys.is_customized_system_default() {
                combined.push(sys.clone());
            }
        }
        Self::encode(&combined, folder_store)
    }

    fn write_step(
        step: &AutomationStep,
        w: &mut SimpleTomlBuilder,
        step_section: &str,
        folder_store: Option<&AutomationFolderAccessStore>,
    ) {
        let action = match &step.content {
            AutomationStepContent::Unsupported(raw) => {
                let kind = raw
                    .as_object()
                    .and_then(|m| m.get("kind"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                w.kv_str("kind", kind);
                if let Ok(json_str) = serde_json::to_string(raw) {
                    w.kv_str("json", &json_str);
                }
                return;
            }
            AutomationStepContent::Action(a) => a,
        };

        w.kv_str("kind", action.kind().toml_token());
        if !step.enabled {
            w.kv_bool("enabled", false);
        }
        if step.on_failure != AutomationFailurePolicy::Stop {
            w.kv_str("on_failure", step.on_failure.raw_value());
        }

        match action {
            AutomationStepAction::ApplyCanvasPreset(cfg) => {
                let preset = cfg
                    .preset_id
                    .map(|id| id.hyphenated().to_string())
                    .unwrap_or_else(|| "default".to_string());
                w.kv_str("preset", &preset);
            }
            AutomationStepAction::Resize(cfg) => {
                w.kv_str(
                    "mode",
                    match cfg.mode {
                        AutomationResizeMode::MaxDimension => "max_dimension",
                        AutomationResizeMode::ScalePercent => "scale_percent",
                    },
                );
                w.kv_int("max_dimension", i64::from(cfg.max_dimension));
                w.kv_int("scale_percent", i64::from(cfg.scale_percent));
            }
            AutomationStepAction::Convert(cfg) => {
                w.kv_str("format", cfg.format.raw_value());
                w.kv_int("quality", i64::from(cfg.quality));
                if let Some(kb) = cfg.max_file_size_kb {
                    w.kv_int("max_file_size_kb", kb as i64);
                }
                if let Some(name) = &cfg.optimize_preset {
                    w.kv_str("optimize_preset", name);
                }
            }
            AutomationStepAction::Ocr(cfg) => {
                if let Some(lang) = &cfg.language_identifier {
                    w.kv_str("language", lang);
                }
                w.kv_bool("include_qr", cfg.include_qr);
            }
            AutomationStepAction::Translate(cfg) => {
                if let Some(target) = &cfg.target_language {
                    w.kv_str("target", target);
                }
            }
            AutomationStepAction::ConvertToGif(cfg) => {
                w.kv_int("fps", i64::from(cfg.fps));
                w.kv_int("max_width", i64::from(cfg.max_width));
            }
            AutomationStepAction::CopyLink(tpl) => {
                w.kv_str("style", tpl.style.raw_value());
                if tpl.style == AutomationLinkStyle::Custom {
                    w.kv_str("template", &tpl.custom);
                }
            }
            AutomationStepAction::CopyText(tpl) => {
                w.kv_str("template", &tpl.template);
            }
            AutomationStepAction::SaveToFolder(cfg) => {
                let folder_str = if let Some(f_ref) = cfg.folder {
                    if f_ref == AutomationFolderRef::ExportDirectory {
                        Some(AutomationFolderRef::EXPORT_TOKEN.to_string())
                    } else {
                        folder_store
                            .and_then(|fs| fs.path(f_ref))
                            .or_else(|| cfg.folder_path.clone())
                            .map(|p| Self::collapse_home(&p))
                    }
                } else {
                    cfg.folder_path.as_ref().map(|p| Self::collapse_home(p))
                };
                if let Some(f) = folder_str {
                    w.kv_str("folder", &f);
                }
                w.kv_str("name", &cfg.name_template);
                w.kv_str("conflict", cfg.conflict.raw_value());
            }
            AutomationStepAction::UploadAndCopyLink(fmt) => {
                w.kv_str("format", fmt.raw_value());
            }
            AutomationStepAction::Upload(cfg) => {
                if let AutomationUploadDestination::CustomUploader(id) = cfg.destination {
                    w.kv_str("destination", &id.hyphenated().to_string());
                }
            }
            AutomationStepAction::Webhook(cfg) => {
                w.kv_str("method", cfg.method.raw_value());
                w.kv_str("url", &cfg.url);
                if !cfg.headers.is_empty() {
                    let hdrs: Vec<String> = cfg
                        .headers
                        .iter()
                        .map(|kv| format!("{}: {}", kv.name, kv.value))
                        .collect();
                    w.kv_str_array("headers", &hdrs);
                }
                w.kv_str("body", cfg.body_kind.raw_value());
                match cfg.body_kind {
                    AutomationWebhookBodyKind::Json => {
                        w.kv_str("template", &cfg.json_template);
                    }
                    AutomationWebhookBodyKind::Form | AutomationWebhookBodyKind::Multipart => {
                        let fields: Vec<String> = cfg
                            .fields
                            .iter()
                            .map(|kv| format!("{}={}", kv.name, kv.value))
                            .collect();
                        w.kv_str_array("fields", &fields);
                        if cfg.body_kind == AutomationWebhookBodyKind::Multipart {
                            w.kv_str("file_field", &cfg.file_field);
                        }
                    }
                    AutomationWebhookBodyKind::None => {}
                }
                w.kv_int("timeout", cfg.clamped_timeout() as i64);
                if cfg.response_to_text {
                    w.kv_bool("response_to_text", true);
                }
                if let Some(path) = cfg.trimmed_response_link_path() {
                    w.kv_str("response_link", path);
                }
            }
            AutomationStepAction::RunScript(cfg) => {
                w.kv_str("script", &cfg.script);
                w.kv_str("shell", cfg.shell.raw_value());
                if cfg.use_login_shell {
                    w.kv_bool("login_shell", true);
                }
                w.kv_int("timeout", cfg.clamped_timeout() as i64);
                w.kv_str("output", cfg.output.raw_value());
            }
            AutomationStepAction::RunShortcut(cfg) => {
                w.kv_str("shortcut", &cfg.name);
                w.kv_str("input", cfg.input.raw_value());
                w.kv_str("output", cfg.output.raw_value());
                w.kv_int("timeout", cfg.clamped_timeout() as i64);
            }
            AutomationStepAction::ShareSheet(cfg) => {
                w.kv_str("service", cfg.service.token());
            }
            AutomationStepAction::OpenInApp(cfg) => {
                w.kv_str("app", &cfg.app_bundle_id);
                if !cfg.app_name.is_empty() {
                    w.kv_str("app_name", &cfg.app_name);
                }
            }
            AutomationStepAction::Condition(cfg) => {
                w.kv_str("match", cfg.match_mode.raw_value());
                w.kv_str("otherwise", &cfg.otherwise.token());
                for (pred_idx, pred) in cfg.predicates.iter().enumerate() {
                    w.section(&format!(
                        "{step_section}.predicates.{}",
                        Self::step_key(pred_idx)
                    ));
                    Self::write_predicate(pred, w);
                }
            }
            AutomationStepAction::RunAutomation(cfg) => {
                if let Some(id) = cfg.automation_id {
                    w.kv_str("target", &id.hyphenated().to_string());
                }
            }
            AutomationStepAction::Ask(cfg) => {
                if !cfg.prompt.is_empty() {
                    w.kv_str("prompt", &cfg.prompt);
                }
                let choices: Vec<String> = cfg.choices.iter().map(|c| c.token()).collect();
                w.kv_str_array("choices", &choices);
            }
            AutomationStepAction::Redact(cfg) => {
                let cats: Vec<String> = cfg
                    .categories
                    .iter()
                    .map(|c| c.raw_value().to_string())
                    .collect();
                w.kv_str_array("categories", &cats);
                w.kv_str("style", cfg.style.raw_value());
            }
            AutomationStepAction::AiAnnotate(cfg) => {
                w.kv_str("prompt", &cfg.prompt);
                w.kv_str("provider", &cfg.provider.persisted_value());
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
    }

    fn write_predicate(predicate: &AutomationPredicate, w: &mut SimpleTomlBuilder) {
        if let AutomationPredicate::Unsupported(raw) = predicate {
            w.kv_str("type", predicate.predicate_type());
            if let Ok(json_str) = serde_json::to_string(raw) {
                w.kv_str("json", &json_str);
            }
            return;
        }
        w.kv_str("type", predicate.predicate_type());
        match predicate {
            AutomationPredicate::FrontmostApp { bundle_ids, negate } => {
                w.kv_str_array("bundle_ids", bundle_ids);
                if *negate {
                    w.kv_bool("negate", true);
                }
            }
            AutomationPredicate::CaptureMode(modes) => {
                let tokens: Vec<String> =
                    modes.iter().map(|m| m.toml_token().to_string()).collect();
                w.kv_str_array("modes", &tokens);
            }
            AutomationPredicate::Invocation(invocations) => {
                let tokens: Vec<String> = invocations
                    .iter()
                    .map(|i| i.raw_value().to_string())
                    .collect();
                w.kv_str_array("invocations", &tokens);
            }
            AutomationPredicate::FileKind(kinds) => {
                let tokens: Vec<String> = kinds.iter().map(|k| k.raw_value().to_string()).collect();
                w.kv_str_array("kinds", &tokens);
            }
            AutomationPredicate::PixelSize {
                dimension,
                comparison,
                value,
            } => {
                w.kv_str("dimension", dimension.raw_value());
                w.kv_str("comparison", comparison.raw_value());
                w.kv_int("value", i64::from(*value));
            }
            AutomationPredicate::FileSize { comparison, bytes } => {
                w.kv_str("comparison", comparison.raw_value());
                w.kv_int("bytes", *bytes as i64);
            }
            AutomationPredicate::HasText { contains } => {
                if let Some(c) = contains {
                    w.kv_str("contains", c);
                }
            }
            AutomationPredicate::Unsupported(_) => {}
        }
    }

    /// Parses a TOML configuration string's `[automations]` section.
    pub fn decode(
        toml_str: &str,
        folder_store: Option<&AutomationFolderAccessStore>,
        existing_store: Option<&AutomationStore>,
    ) -> Result<AutomationTomlParseResult, String> {
        let root: toml::Value =
            toml::from_str(toml_str).map_err(|e| format!("TOML parse error: {e}"))?;
        let Some(root_tbl) = root.as_table() else {
            return Err("Root TOML value must be a table".to_string());
        };
        let Some(section) = root_tbl.get(Self::SECTION) else {
            return Ok(AutomationTomlParseResult {
                automations: None,
                warnings: Vec::new(),
            });
        };
        let Some(tables) = section.as_table() else {
            return Ok(AutomationTomlParseResult {
                automations: None,
                warnings: vec![format!("{} must be a table of automations", Self::SECTION)],
            });
        };

        let mut warnings = Vec::new();
        let mut parsed: Vec<(i64, Automation)> = Vec::new();

        // First pass: collect lowercase names of automations defined in this file so
        // `run_automation` / `ask` can reference sibling automations by name.
        let mut file_names: BTreeMap<String, Vec<Uuid>> = BTreeMap::new();
        for (key, val) in tables {
            let Some(fields) = val.as_table() else {
                continue;
            };
            let Some(name) = fields
                .get("name")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let id = Uuid::parse_str(key).ok().or_else(|| {
                fields
                    .get("data")
                    .and_then(|v| v.as_str())
                    .and_then(|s| serde_json::from_str::<Automation>(s).ok())
                    .map(|a| a.id)
            });
            if let Some(id) = id {
                file_names.entry(name).or_default().push(id);
            }
        }

        let mut sorted_keys: Vec<&String> = tables.keys().collect();
        sorted_keys.sort();

        for key in sorted_keys {
            let path = format!("{}.{key}", Self::SECTION);
            let Some(fields) = tables.get(key).and_then(|v| v.as_table()) else {
                warnings.push(format!("{path} must be a table; skipped"));
                continue;
            };

            let base: Option<Automation> = fields
                .get("data")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str::<Automation>(s).ok());
            let id = Uuid::parse_str(key)
                .ok()
                .or_else(|| base.as_ref().map(|b| b.id))
                .unwrap_or_else(Uuid::new_v4);

            let capture_raw = fields.get("capture").and_then(|v| v.as_str());
            let source = if capture_raw.is_some_and(|s| s.eq_ignore_ascii_case(Self::INPUT_TOKEN)) {
                AutomationSource::Input
            } else if capture_raw.is_some_and(|s| s.eq_ignore_ascii_case(Self::CLIPBOARD_TOKEN)) {
                AutomationSource::ClipboardImage
            } else if let Some(mode) = capture_raw.and_then(AutomationCaptureMode::from_toml_token)
            {
                let save = fields
                    .get("save_to_export")
                    .and_then(|v| v.as_bool())
                    .or_else(|| {
                        base.as_ref()
                            .and_then(|b| b.capture_spec().map(|s| s.save_to_export_directory))
                    })
                    .unwrap_or(false);
                let rec_out = fields
                    .get("recording_output")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationRecordingOutput::from_raw)
                    .or_else(|| {
                        base.as_ref()
                            .and_then(|b| b.capture_spec().map(|s| s.recording_output))
                    })
                    .unwrap_or(AutomationRecordingOutput::Video);
                AutomationSource::capture(AutomationCaptureSpec::with_recording_output(
                    mode, save, rec_out,
                ))
            } else if let Some(b) = &base
                && b.has_unsupported_source()
                && capture_raw.is_none()
            {
                b.source.clone()
            } else {
                warnings.push(format!("{path}.capture is missing or invalid; skipped"));
                continue;
            };

            let steps = if let Some(step_tables) = fields.get("steps").and_then(|v| v.as_table()) {
                let mut parsed_steps = Vec::new();
                let mut step_keys: Vec<&String> = step_tables.keys().collect();
                step_keys.sort();
                for sk in step_keys {
                    let step_path = format!("{path}.steps.{sk}");
                    let Some(step_fields) = step_tables.get(sk).and_then(|v| v.as_table()) else {
                        warnings.push(format!("{step_path} must be a table; skipped"));
                        continue;
                    };
                    if let Some(mut step) = Self::parse_step(
                        step_fields,
                        &step_path,
                        folder_store,
                        existing_store,
                        &file_names,
                        &mut warnings,
                    ) {
                        let idx = parsed_steps.len();
                        if let Some(base_steps) = base.as_ref().map(|b| &b.steps)
                            && let Some(bs) = base_steps.get(idx)
                            && bs.action().map(AutomationStepAction::kind)
                                == step.action().map(AutomationStepAction::kind)
                        {
                            step.id = bs.id;
                        }
                        parsed_steps.push(step);
                    }
                }
                parsed_steps
            } else if let Some(arr) = fields.get("steps").and_then(|v| v.as_array()) {
                let mut legacy_steps = Vec::new();
                for val in arr {
                    if let Some(tok) = val.as_str() {
                        if let Some(act) = Self::legacy_step_action(tok) {
                            legacy_steps.push(AutomationStep::new(act));
                        } else {
                            warnings.push(format!("{path}.steps: unknown step \"{tok}\" ignored"));
                        }
                    }
                }
                legacy_steps
            } else if let Some(b) = &base {
                b.steps.clone()
            } else {
                Vec::new()
            };

            let mut auto = base
                .clone()
                .unwrap_or_else(|| Automation::new("", source.clone(), Vec::new()));
            auto.id = id;
            auto.name = fields
                .get("name")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .or_else(|| base.as_ref().map(|b| b.name.clone()))
                .unwrap_or_default();
            auto.enabled = fields
                .get("enabled")
                .and_then(|v| v.as_bool())
                .or_else(|| base.as_ref().map(|b| b.enabled))
                .unwrap_or(true);
            auto.source = source;
            auto.steps = steps;
            auto.external_invocation = fields
                .get("external_invocation")
                .and_then(|v| v.as_bool())
                .or_else(|| base.as_ref().map(|b| b.external_invocation))
                .unwrap_or(false);

            if let Some(v) = fields.get("menu_bar").and_then(|v| v.as_bool()) {
                auto.set_shows_in_menu_bar(v);
            }
            if let Some(v) = fields.get("quick_access").and_then(|v| v.as_bool()) {
                auto.set_shows_in_quick_access(v);
            }
            if let Some(v) = fields.get("history").and_then(|v| v.as_bool()) {
                auto.set_shows_in_history(v);
            }
            if let Some(v) = fields.get("capture_toolbar").and_then(|v| v.as_bool()) {
                auto.set_shows_in_capture_toolbar(v);
            }
            if let Some(v) = fields
                .get("finder")
                .or_else(|| fields.get("file_manager"))
                .and_then(|v| v.as_bool())
            {
                auto.set_shows_in_file_manager(v);
            }
            if let Some(token) = fields.get("capture_event").and_then(|v| v.as_str()) {
                match Self::parse_capture_event_token(token) {
                    Some(kinds) => {
                        auto.set_capture_event(if kinds.is_empty() {
                            None
                        } else {
                            Some(kinds)
                        });
                    }
                    None => warnings.push(format!(
                        "{path}.capture_event must be one of off, screenshot, recording, both; left unchanged"
                    )),
                }
            }
            if let Some(clip) = fields.get("clipboard_event").and_then(|v| v.as_bool()) {
                auto.set_runs_on_clipboard_change(clip);
            }
            if let Some(folder_str) = fields.get("watch_folder").and_then(|v| v.as_str()) {
                let trimmed = folder_str.trim();
                if trimmed.is_empty() {
                    auto.set_folder_watch(None);
                } else {
                    let expanded = Self::expand_home(trimmed);
                    let expanded_path = PathBuf::from(&expanded);
                    if expanded_path.is_dir() {
                        let f_ref = folder_store
                            .map(|fs| AutomationFolderRef::Bookmark(fs.register(&expanded_path)));
                        auto.set_folder_watch(Some((f_ref, Some(expanded))));
                    } else {
                        auto.set_folder_watch(Some((None, Some(expanded))));
                        warnings.push(format!(
                            "{path}.watch_folder \"{trimmed}\" not found; choose it again in Settings"
                        ));
                    }
                }
            }

            auto.preset_id = if let Some(preset_str) = fields.get("preset").and_then(|v| v.as_str())
            {
                AutomationPreset::from_id(preset_str)
                    .map(|p| p.id().to_string())
                    .or_else(|| {
                        AutomationSystemDefault::capture_type(Some(preset_str))
                            .map(|_| preset_str.to_string())
                    })
            } else if fields.get("preset").is_none() {
                base.as_ref().and_then(|b| b.preset_id.clone())
            } else {
                None
            };

            if auto.symbol.is_none() {
                auto.symbol = auto
                    .preset_id
                    .as_deref()
                    .and_then(AutomationPreset::from_id)
                    .map(|p| p.symbol().to_string());
            }

            if base.is_some() && fields.get("shortcut_key").is_none() {
                auto.set_hotkey(None);
            }
            if let Some(key_name) = fields
                .get("shortcut_key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                let modifiers: Vec<String> = fields
                    .get("shortcut_modifiers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                match ShortcutConfig::from_toml(key_name, &modifiers, true) {
                    Ok(sc) => auto.set_hotkey(Some(sc)),
                    Err(_) => warnings.push(format!(
                        "{path}: shortcut \"{key_name}\" with {modifiers:?} is invalid; left unbound"
                    )),
                }
            }

            // Review baseline is strictly what this machine already stores, NEVER the file's own `data`!
            let stored = existing_store.and_then(|s| s.automation(id));
            let reviewed = auto.normalized().flagged_for_review(stored);
            if reviewed.needs_review && !stored.is_some_and(|s| s.needs_review) {
                warnings.push(format!(
                    "{path}: has webhook, upload, AI or script steps; review and save in Settings to allow running"
                ));
            }

            let order = fields
                .get("order")
                .and_then(|v| v.as_integer())
                .unwrap_or(i64::MAX);
            parsed.push((order, reviewed));
        }

        parsed.sort_by_key(|(order, _)| *order);
        let sorted: Vec<Automation> = parsed.into_iter().map(|(_, a)| a).collect();
        let system_defaults: Vec<Automation> = sorted
            .iter()
            .filter(|a| a.is_system_default())
            .cloned()
            .collect();
        let mut user_autos: Vec<Automation> = sorted
            .into_iter()
            .filter(|a| !a.is_system_default())
            .collect();

        if user_autos.len() > AutomationStore::MAX_AUTOMATIONS {
            warnings.push(format!(
                "Only the first {} automations were imported",
                AutomationStore::MAX_AUTOMATIONS
            ));
            user_autos.truncate(AutomationStore::MAX_AUTOMATIONS);
        }
        user_autos.extend(system_defaults);

        let mut seen_hotkeys = BTreeSet::new();
        for auto in &mut user_autos {
            if let Some(hk) = auto.hotkey().cloned() {
                let sig = format!("{}-{}", hk.key, hk.modifiers.0);
                if !seen_hotkeys.insert(sig) {
                    warnings.push(format!(
                        "{}: shortcut already used by another automation; left unbound",
                        auto.name
                    ));
                    auto.set_hotkey(None);
                }
            }
        }

        Ok(AutomationTomlParseResult {
            automations: Some(user_autos),
            warnings,
        })
    }

    fn parse_step(
        fields: &toml::Table,
        path: &str,
        folder_store: Option<&AutomationFolderAccessStore>,
        existing_store: Option<&AutomationStore>,
        file_names: &BTreeMap<String, Vec<Uuid>>,
        warnings: &mut Vec<String>,
    ) -> Option<AutomationStep> {
        let Some(kind_token) = fields.get("kind").and_then(|v| v.as_str()) else {
            warnings.push(format!("{path}.kind is missing; skipped"));
            return None;
        };
        let Some(kind) = AutomationStepKind::from_toml_token(kind_token) else {
            if let Some(json_str) = fields.get("json").and_then(|v| v.as_str())
                && let Ok(raw) = serde_json::from_str::<serde_json::Value>(json_str)
            {
                return Some(AutomationStep::unsupported(raw));
            }
            warnings.push(format!("{path}: unknown step \"{kind_token}\" ignored"));
            return None;
        };

        let allowed = Self::allowed_keys_for_kind(kind);
        let common = ["kind", "enabled", "on_failure", "json"];
        for k in fields.keys() {
            if !common.contains(&k.as_str()) && !allowed.contains(&k.as_str()) {
                warnings.push(format!("{path}.{k} is not used by {kind_token}; ignored"));
            }
        }

        let get_str = |k: &str| fields.get(k).and_then(|v| v.as_str());
        let get_int = |k: &str| fields.get(k).and_then(|v| v.as_integer());
        let get_float = |k: &str| {
            fields
                .get(k)
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
        };
        let get_bool = |k: &str| fields.get(k).and_then(|v| v.as_bool());
        let get_strs = |k: &str| -> Option<Vec<String>> {
            let arr = fields.get(k)?.as_array()?;
            Some(
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToString::to_string))
                    .collect(),
            )
        };

        let action = match kind {
            AutomationStepKind::ApplyCanvasPreset => {
                let raw = get_str("preset");
                let preset_id = match raw {
                    None | Some("default") => None,
                    Some(s) => Uuid::parse_str(s).ok(),
                };
                AutomationStepAction::ApplyCanvasPreset(AutomationCanvasPresetConfig { preset_id })
            }
            AutomationStepKind::Resize => {
                let mut cfg = AutomationResizeConfig::default();
                if get_str("mode") == Some("scale_percent") {
                    cfg.mode = AutomationResizeMode::ScalePercent;
                }
                if let Some(md) = get_int("max_dimension") {
                    cfg.max_dimension = md.max(1) as u32;
                }
                if let Some(sp) = get_int("scale_percent") {
                    cfg.scale_percent = sp.max(1) as u32;
                }
                if fields.get("mode").is_none()
                    && fields.get("scale_percent").is_some()
                    && fields.get("max_dimension").is_none()
                {
                    cfg.mode = AutomationResizeMode::ScalePercent;
                }
                AutomationStepAction::Resize(cfg)
            }
            AutomationStepKind::Convert => {
                let mut cfg = AutomationConvertConfig::default();
                if let Some(raw) = get_str("format") {
                    match OptimizeImageFormat::from_raw(raw) {
                        Some(f) => cfg.format = f,
                        None => warnings.push(format!(
                            "{path}.format \"{raw}\" is unknown; using {}",
                            cfg.format.raw_value()
                        )),
                    }
                }
                if let Some(q) = get_int("quality") {
                    cfg.quality = q.clamp(1, 100) as u32;
                }
                cfg.max_file_size_kb = get_int("max_file_size_kb").map(|v| v.max(1) as u64);
                if let Some(raw) = get_str("optimize_preset") {
                    let name = raw.trim().to_ascii_lowercase();
                    if snapshotty_media::find_optimize_preset(&name).is_some() {
                        cfg.optimize_preset = Some(name);
                    } else {
                        let known = snapshotty_media::OPTIMIZE_PRESETS
                            .iter()
                            .map(|p| p.key)
                            .collect::<Vec<_>>()
                            .join(", ");
                        warnings.push(format!(
                            "{path}.optimize_preset \"{raw}\" is not a preset name (use one of: {known}); using the step's own format and quality"
                        ));
                    }
                }
                AutomationStepAction::Convert(cfg)
            }
            AutomationStepKind::Ocr => AutomationStepAction::Ocr(AutomationOcrConfig {
                language_identifier: get_str("language").map(ToString::to_string),
                include_qr: get_bool("include_qr").unwrap_or(false),
            }),
            AutomationStepKind::Translate => {
                AutomationStepAction::Translate(AutomationTranslateConfig {
                    target_language: get_str("target").map(ToString::to_string),
                })
            }
            AutomationStepKind::ConvertToGif => {
                AutomationStepAction::ConvertToGif(AutomationGifConfig {
                    fps: get_int("fps").unwrap_or(15).max(1) as u32,
                    max_width: get_int("max_width").unwrap_or(960).max(16) as u32,
                })
            }
            AutomationStepKind::CopyLink => {
                let style = get_str("style")
                    .and_then(AutomationLinkStyle::from_raw)
                    .unwrap_or_else(|| {
                        if fields.get("template").is_some() {
                            AutomationLinkStyle::Custom
                        } else {
                            AutomationLinkStyle::Url
                        }
                    });
                AutomationStepAction::CopyLink(AutomationLinkTemplate {
                    style,
                    custom: get_str("template").unwrap_or_default().to_string(),
                })
            }
            AutomationStepKind::CopyText => {
                AutomationStepAction::CopyText(AutomationTextTemplate {
                    template: get_str("template")
                        .unwrap_or(AutomationTextTemplate::DEFAULT_TEMPLATE)
                        .to_string(),
                })
            }
            AutomationStepKind::SaveToFolder => {
                let mut cfg = AutomationSaveToFolderConfig {
                    folder: None,
                    folder_path: None,
                    name_template: get_str("name")
                        .unwrap_or(AutomationSaveToFolderConfig::DEFAULT_NAME_TEMPLATE)
                        .to_string(),
                    conflict: get_str("conflict")
                        .and_then(AutomationConflictPolicy::from_raw)
                        .unwrap_or(AutomationConflictPolicy::Uniquify),
                };
                if let Some(folder_str) = get_str("folder") {
                    if folder_str == AutomationFolderRef::EXPORT_TOKEN {
                        cfg.folder = Some(AutomationFolderRef::ExportDirectory);
                    } else {
                        let expanded = Self::expand_home(folder_str);
                        let p = PathBuf::from(&expanded);
                        cfg.folder_path = Some(expanded);
                        if p.is_dir() {
                            if let Some(fs) = folder_store {
                                cfg.folder = Some(AutomationFolderRef::Bookmark(fs.register(&p)));
                            }
                        } else {
                            warnings.push(format!(
                                "{path}.folder \"{folder_str}\" not found; choose it again in Settings"
                            ));
                        }
                    }
                }
                AutomationStepAction::SaveToFolder(cfg)
            }
            AutomationStepKind::UploadAndCopyLink => AutomationStepAction::UploadAndCopyLink(
                get_str("format")
                    .and_then(AutomationLinkFormat::from_raw)
                    .unwrap_or(AutomationLinkFormat::Url),
            ),
            AutomationStepKind::CopyImage => AutomationStepAction::CopyImage,
            AutomationStepKind::CopyFile => AutomationStepAction::CopyFile,
            AutomationStepKind::ShowQuickAccess => AutomationStepAction::ShowQuickAccess,
            AutomationStepKind::OpenAnnotate => AutomationStepAction::OpenAnnotate,
            AutomationStepKind::Notify => AutomationStepAction::Notify,
            AutomationStepKind::StripMetadata => AutomationStepAction::StripMetadata,
            AutomationStepKind::Reveal => AutomationStepAction::Reveal,
            AutomationStepKind::Pin => AutomationStepAction::Pin,
            AutomationStepKind::Stop => AutomationStepAction::Stop,
            AutomationStepKind::Upload => {
                let mut cfg = AutomationUploadConfig::default();
                if let Some(dest) = get_str("destination")
                    && dest != AutomationUploadDestination::DEFAULT_TOKEN
                {
                    match Uuid::parse_str(dest) {
                        Ok(id) => cfg.destination = AutomationUploadDestination::CustomUploader(id),
                        Err(_) => warnings.push(format!(
                            "{path}.destination must be \"default\" or a custom uploader UUID; using default"
                        )),
                    }
                }
                AutomationStepAction::Upload(cfg)
            }
            AutomationStepKind::Webhook => {
                let mut cfg = AutomationWebhookConfig::default();
                if let Some(m) = get_str("method") {
                    match AutomationHttpMethod::from_raw(m) {
                        Some(method) => cfg.method = method,
                        None => {
                            warnings.push(format!("{path}.method \"{m}\" is unknown; using POST"))
                        }
                    }
                }
                cfg.url = get_str("url").unwrap_or_default().to_string();
                cfg.headers = Self::parse_pairs(
                    fields.get("headers"),
                    ':',
                    &format!("{path}.headers"),
                    warnings,
                );
                if let Some(b) = get_str("body") {
                    match AutomationWebhookBodyKind::from_raw(b) {
                        Some(bk) => cfg.body_kind = bk,
                        None => warnings.push(format!(
                            "{path}.body must be none, json, form or multipart; using json"
                        )),
                    }
                }
                if let Some(tpl) = get_str("template") {
                    cfg.json_template = tpl.to_string();
                }
                cfg.fields = Self::parse_pairs(
                    fields.get("fields"),
                    '=',
                    &format!("{path}.fields"),
                    warnings,
                );
                if let Some(ff) = get_str("file_field") {
                    cfg.file_field = ff.to_string();
                }
                if let Some(t) = get_float("timeout") {
                    cfg.timeout = t;
                }
                cfg.response_to_text = get_bool("response_to_text").unwrap_or(false);
                cfg.response_link_path = get_str("response_link").map(ToString::to_string);
                if !cfg.url.is_empty() && !AutomationWebhookPolicy::is_acceptable_template(&cfg.url)
                {
                    warnings.push(format!(
                        "{path}.url must start with https:// (or http://localhost)"
                    ));
                }
                AutomationStepAction::Webhook(cfg)
            }
            AutomationStepKind::RunScript => {
                let mut cfg = AutomationRunScriptConfig {
                    script: get_str("script").unwrap_or_default().to_string(),
                    shell: get_str("shell")
                        .and_then(AutomationScriptShell::from_raw)
                        .unwrap_or(AutomationScriptShell::Zsh),
                    use_login_shell: get_bool("login_shell").unwrap_or(false),
                    timeout: 30.0,
                    output: get_str("output")
                        .and_then(AutomationScriptOutput::from_raw)
                        .unwrap_or(AutomationScriptOutput::Ignore),
                };
                if let Some(t) = get_float("timeout") {
                    cfg.timeout = t;
                }
                AutomationStepAction::RunScript(cfg)
            }
            AutomationStepKind::RunShortcut => {
                let mut cfg = AutomationRunShortcutConfig {
                    name: get_str("shortcut").unwrap_or_default().to_string(),
                    input: get_str("input")
                        .and_then(AutomationShortcutInput::from_raw)
                        .unwrap_or(AutomationShortcutInput::File),
                    output: get_str("output")
                        .and_then(AutomationShortcutOutput::from_raw)
                        .unwrap_or(AutomationShortcutOutput::Ignore),
                    timeout: 60.0,
                };
                if let Some(t) = get_float("timeout") {
                    cfg.timeout = t;
                }
                AutomationStepAction::RunShortcut(cfg)
            }
            AutomationStepKind::ShareSheet => {
                AutomationStepAction::ShareSheet(AutomationShareSheetConfig {
                    service: AutomationShareService::from_token(
                        get_str("service").unwrap_or("picker"),
                    ),
                })
            }
            AutomationStepKind::OpenInApp => {
                AutomationStepAction::OpenInApp(AutomationOpenInAppConfig {
                    app_bundle_id: get_str("app").unwrap_or_default().to_string(),
                    app_name: get_str("app_name").unwrap_or_default().to_string(),
                })
            }
            AutomationStepKind::Condition => {
                let mut cfg = AutomationConditionConfig::default();
                if let Some(raw_m) = get_str("match") {
                    match AutomationConditionMatch::from_raw(raw_m) {
                        Some(m) => cfg.match_mode = m,
                        None => {
                            warnings.push(format!("{path}.match must be all or any; using all"))
                        }
                    }
                }
                if let Some(raw_o) = get_str("otherwise") {
                    match AutomationConditionOtherwise::from_token(raw_o) {
                        Some(o) => cfg.otherwise = o,
                        None => warnings.push(format!(
                            "{path}.otherwise must be \"stop\" or \"skip:<n>\"; using stop"
                        )),
                    }
                }
                if let Some(pred_tables) = fields.get("predicates").and_then(|v| v.as_table()) {
                    let mut pkeys: Vec<&String> = pred_tables.keys().collect();
                    pkeys.sort();
                    for pk in pkeys {
                        if let Some(pfields) = pred_tables.get(pk).and_then(|v| v.as_table())
                            && let Some(pred) = Self::parse_predicate(
                                pfields,
                                &format!("{path}.predicates.{pk}"),
                                warnings,
                            )
                        {
                            cfg.predicates.push(pred);
                        }
                    }
                }
                AutomationStepAction::Condition(cfg)
            }
            AutomationStepKind::RunAutomation => {
                let target = get_str("target").and_then(|raw| {
                    Self::resolve_target(
                        raw,
                        &format!("{path}.target"),
                        file_names,
                        existing_store,
                        warnings,
                    )
                });
                AutomationStepAction::RunAutomation(AutomationRunAutomationConfig {
                    automation_id: target,
                })
            }
            AutomationStepKind::Ask => {
                let mut cfg = AutomationAskConfig {
                    prompt: get_str("prompt").unwrap_or_default().to_string(),
                    choices: Vec::new(),
                };
                for raw in get_strs("choices").unwrap_or_default() {
                    match raw.trim().to_ascii_lowercase().as_str() {
                        "continue" => cfg.choices.push(AutomationAskChoice::ContinueRun),
                        "stop" => cfg.choices.push(AutomationAskChoice::StopRun),
                        _ => {
                            if let Some(id) = Self::resolve_target(
                                &raw,
                                &format!("{path}.choices"),
                                file_names,
                                existing_store,
                                warnings,
                            ) {
                                cfg.choices.push(AutomationAskChoice::Automation(id));
                            }
                        }
                    }
                }
                AutomationStepAction::Ask(cfg)
            }
            AutomationStepKind::Redact => {
                let mut cats = Vec::new();
                let raw_cats = get_strs("categories").unwrap_or_else(|| {
                    AutomationRedactCategory::DEFAULTS
                        .iter()
                        .map(|c| c.raw_value().to_string())
                        .collect()
                });
                for rc in raw_cats {
                    match AutomationRedactCategory::from_raw(&rc) {
                        Some(c) => cats.push(c),
                        None => warnings.push(format!(
                            "{path}.categories: unknown category \"{rc}\" ignored"
                        )),
                    }
                }
                let style = match get_str("style") {
                    Some(raw_s) => match AutomationRedactStyle::from_raw(raw_s) {
                        Some(s) => s,
                        None => {
                            warnings.push(format!(
                                "{path}.style must be pixelate, blur or solid; using pixelate"
                            ));
                            AutomationRedactStyle::Pixelate
                        }
                    },
                    None => AutomationRedactStyle::Pixelate,
                };
                AutomationStepAction::Redact(AutomationRedactConfig::new(cats, style))
            }
            AutomationStepKind::AiAnnotate => {
                AutomationStepAction::AiAnnotate(AutomationAiAnnotateConfig {
                    prompt: get_str("prompt")
                        .unwrap_or(AutomationAiAnnotateConfig::DEFAULT_PROMPT)
                        .to_string(),
                    provider: AutomationAiProvider::from_persisted(get_str("provider")),
                })
            }
        };

        let on_failure = match get_str("on_failure") {
            Some(raw_f) => match AutomationFailurePolicy::from_raw(raw_f) {
                Some(p) => p,
                None => {
                    warnings.push(format!(
                        "{path}.on_failure must be stop or continue; using stop"
                    ));
                    AutomationFailurePolicy::Stop
                }
            },
            None => AutomationFailurePolicy::Stop,
        };

        Some(AutomationStep {
            id: Uuid::new_v4(),
            content: AutomationStepContent::Action(action),
            enabled: get_bool("enabled").unwrap_or(true),
            on_failure,
        })
    }

    fn parse_predicate(
        fields: &toml::Table,
        path: &str,
        warnings: &mut Vec<String>,
    ) -> Option<AutomationPredicate> {
        let Some(ptype) = fields.get("type").and_then(|v| v.as_str()) else {
            warnings.push(format!("{path}.type is missing; predicate ignored"));
            return None;
        };
        let get_strs = |k: &str| -> Vec<String> {
            fields
                .get(k)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default()
        };
        let comparison = fields
            .get("comparison")
            .and_then(|v| v.as_str())
            .and_then(AutomationComparison::from_raw)
            .unwrap_or(AutomationComparison::GreaterThan);

        match ptype.trim().to_ascii_lowercase().as_str() {
            "frontmost_app" => Some(AutomationPredicate::FrontmostApp {
                bundle_ids: get_strs("bundle_ids"),
                negate: fields
                    .get("negate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            }),
            "capture_mode" => {
                let modes = get_strs("modes")
                    .into_iter()
                    .filter_map(|s| AutomationCaptureMode::from_toml_token(&s))
                    .collect();
                Some(AutomationPredicate::CaptureMode(modes))
            }
            "invocation" => {
                let invs = get_strs("invocations")
                    .into_iter()
                    .filter_map(|s| AutomationInvocation::from_raw(&s))
                    .collect();
                Some(AutomationPredicate::Invocation(invs))
            }
            "file_kind" => {
                let kinds = get_strs("kinds")
                    .into_iter()
                    .filter_map(|s| AutomationFileKind::from_raw(&s))
                    .collect();
                Some(AutomationPredicate::FileKind(kinds))
            }
            "pixel_size" => {
                let dimension = fields
                    .get("dimension")
                    .and_then(|v| v.as_str())
                    .and_then(AutomationDimension::from_raw)
                    .unwrap_or(AutomationDimension::Longest);
                let value = fields
                    .get("value")
                    .and_then(|v| v.as_integer())
                    .unwrap_or(0)
                    .max(0) as u32;
                Some(AutomationPredicate::PixelSize {
                    dimension,
                    comparison,
                    value,
                })
            }
            "file_size" => {
                let bytes = fields
                    .get("bytes")
                    .and_then(|v| v.as_integer())
                    .unwrap_or(0)
                    .max(0) as u64;
                Some(AutomationPredicate::FileSize { comparison, bytes })
            }
            "has_text" => {
                let contains = fields
                    .get("contains")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                Some(AutomationPredicate::HasText { contains })
            }
            _ => {
                if let Some(json_str) = fields.get("json").and_then(|v| v.as_str())
                    && let Ok(raw) = serde_json::from_str::<serde_json::Value>(json_str)
                {
                    return Some(AutomationPredicate::Unsupported(raw));
                }
                warnings.push(format!("{path}: unknown predicate \"{ptype}\" ignored"));
                None
            }
        }
    }

    fn resolve_target(
        raw: &str,
        path: &str,
        file_names: &BTreeMap<String, Vec<Uuid>>,
        existing_store: Option<&AutomationStore>,
        warnings: &mut Vec<String>,
    ) -> Option<Uuid> {
        let trimmed = raw.trim();
        if let Ok(id) = Uuid::parse_str(trimmed) {
            return Some(id);
        }
        let key = trimmed.to_lowercase();
        if let Some(ids) = file_names.get(&key) {
            if ids.len() == 1 {
                return Some(ids[0]);
            }
            warnings.push(format!(
                "{path}: several automations are named \"{raw}\"; use its ID"
            ));
            return None;
        }
        if let Some(store) = existing_store {
            match store.resolve(trimmed) {
                Ok(auto) => return Some(auto.id),
                Err(AutomationLaunchRejection::AmbiguousName(_)) => {
                    warnings.push(format!(
                        "{path}: several automations are named \"{raw}\"; use its ID"
                    ));
                    return None;
                }
                Err(_) => {}
            }
        }
        warnings.push(format!("{path}: no automation named \"{raw}\""));
        None
    }

    fn parse_pairs(
        val: Option<&toml::Value>,
        separator: char,
        path: &str,
        warnings: &mut Vec<String>,
    ) -> Vec<AutomationKeyValue> {
        let Some(val) = val else {
            return Vec::new();
        };
        let Some(arr) = val.as_array() else {
            warnings.push(format!("{path} must be an array of strings; ignored"));
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in arr {
            let Some(text) = item.as_str() else {
                warnings.push(format!("{path} must be an array of strings; ignored"));
                return Vec::new();
            };
            let Some((name_raw, rest)) = text.split_once(separator) else {
                warnings.push(format!(
                    "{path}: entries must look like \"name{separator}value\"; one was ignored"
                ));
                continue;
            };
            let name = name_raw.trim().to_string();
            let value = if separator == ':' {
                rest.trim().to_string()
            } else {
                rest.to_string()
            };
            out.push(AutomationKeyValue::new(name, value));
        }
        out
    }

    fn allowed_keys_for_kind(kind: AutomationStepKind) -> &'static [&'static str] {
        match kind {
            AutomationStepKind::ApplyCanvasPreset => &["preset"],
            AutomationStepKind::Resize => &["mode", "max_dimension", "scale_percent"],
            AutomationStepKind::Convert => {
                &["format", "quality", "max_file_size_kb", "optimize_preset"]
            }
            AutomationStepKind::Ocr => &["language", "include_qr"],
            AutomationStepKind::Translate => &["target"],
            AutomationStepKind::ConvertToGif => &["fps", "max_width"],
            AutomationStepKind::CopyLink => &["style", "template"],
            AutomationStepKind::CopyText => &["template"],
            AutomationStepKind::SaveToFolder => &["folder", "name", "conflict"],
            AutomationStepKind::UploadAndCopyLink => &["format"],
            AutomationStepKind::Upload => &["destination"],
            AutomationStepKind::Webhook => &[
                "method",
                "url",
                "headers",
                "body",
                "template",
                "fields",
                "file_field",
                "timeout",
                "response_to_text",
                "response_link",
            ],
            AutomationStepKind::RunScript => {
                &["script", "shell", "login_shell", "timeout", "output"]
            }
            AutomationStepKind::RunShortcut => &["shortcut", "input", "output", "timeout"],
            AutomationStepKind::ShareSheet => &["service"],
            AutomationStepKind::OpenInApp => &["app", "app_name"],
            AutomationStepKind::Condition => &["match", "otherwise", "predicates"],
            AutomationStepKind::RunAutomation => &["target"],
            AutomationStepKind::Ask => &["prompt", "choices"],
            AutomationStepKind::Redact => &["categories", "style"],
            AutomationStepKind::AiAnnotate => &["prompt", "provider"],
            _ => &[],
        }
    }

    pub fn legacy_step_action(token: &str) -> Option<AutomationStepAction> {
        match token.trim().to_ascii_lowercase().as_str() {
            "copy_image" => Some(AutomationStepAction::CopyImage),
            "upload_copy_link" | "upload_copy_link:url" => Some(
                AutomationStepAction::UploadAndCopyLink(AutomationLinkFormat::Url),
            ),
            "upload_copy_link:markdown" => Some(AutomationStepAction::UploadAndCopyLink(
                AutomationLinkFormat::Markdown,
            )),
            "show_quick_access" => Some(AutomationStepAction::ShowQuickAccess),
            "open_annotate" => Some(AutomationStepAction::OpenAnnotate),
            "notify" => Some(AutomationStepAction::Notify),
            _ => None,
        }
    }
}

// =============================================================================
// `.snapshottyautomation` Recipe Sharing & Import Coordinator (M6)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AutomationRecipeError {
    #[error("File is not a Snapshotty automation recipe")]
    NotARecipe,
    #[error("Unsupported recipe version: {0}")]
    UnsupportedVersion(u32),
    #[error("Recipe contains no compatible automations")]
    Empty,
    #[error("Recipe exceeds maximum allowed size")]
    TooLarge,
    #[error("Recipe download URL must use https://")]
    InsecureUrl,
    #[error("Recipe download failed: {0}")]
    Download(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRecipe {
    pub format: String,
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exported_by: Option<String>,
    pub automations: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationImportOrigin {
    File(String),
    Url(String),
    Gallery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationImportCandidate {
    pub automation: Automation,
    pub is_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationImportRequest {
    pub id: Uuid,
    pub origin: AutomationImportOrigin,
    pub candidates: Vec<AutomationImportCandidate>,
}

pub struct AutomationRecipeCodec;

impl AutomationRecipeCodec {
    pub const FORMAT: &'static str = "snapshotty-automation";
    pub const VERSION: u32 = 1;
    pub const FILE_EXTENSION: &'static str = "snapshottyautomation";
    pub const MAX_DOWNLOAD_BYTES: usize = 256 * 1024;
    pub const MAX_FILE_BYTES: usize = 1024 * 1024;

    pub fn is_recipe_file(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(Self::FILE_EXTENSION))
    }

    /// Exports user automations as a pretty-printed `.snapshottyautomation` JSON payload.
    /// System defaults, hotkeys, presets, external opt-ins, canvas layout, event triggers,
    /// and folder bookmark UUIDs are stripped.
    pub fn encode(
        automations: &[Automation],
        folder_store: Option<&AutomationFolderAccessStore>,
    ) -> Result<Vec<u8>, serde_json::Error> {
        let entries: Vec<serde_json::Value> = automations
            .iter()
            .filter(|a| !a.is_system_default())
            .filter_map(|a| {
                let stripped =
                    Self::stripped(a, |f_ref| folder_store.and_then(|fs| fs.path(f_ref)));
                serde_json::to_value(stripped).ok()
            })
            .collect();

        let recipe = AutomationRecipe {
            format: Self::FORMAT.to_string(),
            version: Self::VERSION,
            exported_by: Some(format!("Snapshotty {}", env!("CARGO_PKG_VERSION"))),
            automations: entries,
        };
        serde_json::to_vec_pretty(&recipe)
    }

    pub fn stripped<F>(automation: &Automation, folder_path_lookup: F) -> Automation
    where
        F: Fn(AutomationFolderRef) -> Option<String>,
    {
        let mut copy = automation.migrated();
        copy.name = automation.display_name().to_string();
        copy.preset_id = None;
        copy.set_hotkey(None);
        copy.external_invocation = false;
        copy.allow_external_code = false;
        copy.needs_review = false;
        copy.canvas = None;
        copy.triggers.retain(|t| !t.is_event());
        copy.steps = copy
            .steps
            .into_iter()
            .map(|mut step| {
                if let Some(AutomationStepAction::SaveToFolder(cfg)) = step.action_mut()
                    && let Some(f_ref @ AutomationFolderRef::Bookmark(_)) = cfg.folder
                {
                    cfg.folder_path = folder_path_lookup(f_ref).or_else(|| cfg.folder_path.clone());
                    cfg.folder = None;
                }
                step
            })
            .collect();
        copy
    }

    /// Decodes a `.snapshottyautomation` payload, skipping entries that fail decoding.
    pub fn decode(bytes: &[u8]) -> Result<Vec<Automation>, AutomationRecipeError> {
        if bytes.len() > Self::MAX_FILE_BYTES {
            return Err(AutomationRecipeError::TooLarge);
        }
        let recipe: AutomationRecipe =
            serde_json::from_slice(bytes).map_err(|_| AutomationRecipeError::NotARecipe)?;
        if recipe.format != Self::FORMAT {
            return Err(AutomationRecipeError::NotARecipe);
        }
        if recipe.version > Self::VERSION {
            return Err(AutomationRecipeError::UnsupportedVersion(recipe.version));
        }
        let automations: Vec<Automation> = recipe
            .automations
            .into_iter()
            .filter_map(|v| serde_json::from_value::<Automation>(v).ok())
            .collect();
        if automations.is_empty() {
            return Err(AutomationRecipeError::Empty);
        }
        Ok(automations)
    }

    /// Prepares decoded automations for import: filters system defaults, assigns fresh UUIDs
    /// for automations and steps, remaps internal `RunAutomation`/`Ask` references, strips
    /// machine state/hotkeys/events/external opt-ins/canvas, and flags review-sensitive steps.
    pub fn prepare_for_import(automations: &[Automation]) -> Vec<Automation> {
        let candidates: Vec<&Automation> = automations
            .iter()
            .filter(|a| !a.is_system_default())
            .collect();
        let mut id_map = BTreeMap::new();
        for c in &candidates {
            id_map.insert(c.id, Uuid::new_v4());
        }

        candidates
            .into_iter()
            .map(|original| {
                let mut copy = original.migrated();
                copy.id = id_map
                    .get(&original.id)
                    .copied()
                    .unwrap_or_else(Uuid::new_v4);
                copy.preset_id = None;
                copy.set_hotkey(None);
                copy.external_invocation = false;
                copy.allow_external_code = false;
                copy.canvas = None;
                copy.triggers.retain(|t| !t.is_event());
                copy.steps = copy
                    .steps
                    .into_iter()
                    .map(|mut step| {
                        step.id = Uuid::new_v4();
                        if let Some(action) = step.action().cloned() {
                            step.content =
                                AutomationStepContent::Action(Self::remap_action(action, &id_map));
                        }
                        step
                    })
                    .collect();
                copy.normalized().flagged_for_review(None)
            })
            .collect()
    }

    fn remap_action(
        action: AutomationStepAction,
        id_map: &BTreeMap<Uuid, Uuid>,
    ) -> AutomationStepAction {
        match action {
            AutomationStepAction::RunAutomation(mut cfg) => {
                cfg.automation_id = cfg
                    .automation_id
                    .map(|id| id_map.get(&id).copied().unwrap_or(id));
                AutomationStepAction::RunAutomation(cfg)
            }
            AutomationStepAction::Ask(mut cfg) => {
                cfg.choices = cfg
                    .choices
                    .into_iter()
                    .map(|choice| match choice {
                        AutomationAskChoice::Automation(id) => {
                            AutomationAskChoice::Automation(id_map.get(&id).copied().unwrap_or(id))
                        }
                        other => other,
                    })
                    .collect();
                AutomationStepAction::Ask(cfg)
            }
            other => other,
        }
    }

    pub fn prepare_import_request(
        bytes: &[u8],
        origin: AutomationImportOrigin,
    ) -> Result<AutomationImportRequest, AutomationRecipeError> {
        let limit = match origin {
            AutomationImportOrigin::Url(_) => Self::MAX_DOWNLOAD_BYTES,
            _ => Self::MAX_FILE_BYTES,
        };
        if bytes.len() > limit {
            return Err(AutomationRecipeError::TooLarge);
        }
        let mut prepared = Self::prepare_for_import(&Self::decode(bytes)?);
        if matches!(origin, AutomationImportOrigin::Url(_)) {
            for a in &mut prepared {
                a.enabled = false;
            }
        }
        Ok(AutomationImportRequest {
            id: Uuid::new_v4(),
            origin,
            candidates: prepared
                .into_iter()
                .map(|automation| AutomationImportCandidate {
                    automation,
                    is_selected: true,
                })
                .collect(),
        })
    }

    pub fn import_selected(
        request: &AutomationImportRequest,
        store: &mut AutomationStore,
    ) -> usize {
        let mut added = 0;
        for candidate in request.candidates.iter().filter(|c| c.is_selected) {
            let mut auto = candidate.automation.clone();
            if auto.needs_setup() {
                auto.enabled = false;
            }
            if !store.add(auto) {
                break;
            }
            added += 1;
        }
        added
    }

    /// Downloads a recipe strictly over HTTPS (verifying redirect stays HTTPS and <= 256 KB).
    pub fn download_https(url: &str) -> Result<Vec<u8>, AutomationRecipeError> {
        let trimmed = url.trim();
        let Some((scheme, rest)) = trimmed.split_once("://") else {
            return Err(AutomationRecipeError::InsecureUrl);
        };
        if !scheme.eq_ignore_ascii_case("https")
            || rest.split(['/', '?', '#']).next().unwrap_or("").is_empty()
        {
            return Err(AutomationRecipeError::InsecureUrl);
        }

        let agent = snapshotty_core::http::agent_builder()
            .timeout(Duration::from_secs(20))
            .build();
        let response = agent
            .get(trimmed)
            .set("Accept", "application/json")
            .call()
            .map_err(|e| AutomationRecipeError::Download(e.to_string()))?;

        if !response
            .get_url()
            .to_ascii_lowercase()
            .starts_with("https://")
        {
            return Err(AutomationRecipeError::InsecureUrl);
        }
        let status = response.status();
        if !(200..300).contains(&status) {
            return Err(AutomationRecipeError::Download(format!("HTTP {status}")));
        }

        let mut reader = response.into_reader();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            let n = std::io::Read::read(&mut reader, &mut chunk)
                .map_err(|e| AutomationRecipeError::Download(e.to_string()))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > Self::MAX_DOWNLOAD_BYTES {
                return Err(AutomationRecipeError::TooLarge);
            }
        }
        Ok(buf)
    }
}

// =============================================================================
// Atomic File Write Helper
// =============================================================================

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
