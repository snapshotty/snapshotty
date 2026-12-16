use anyhow::Result;
use snapshotty_agent::{AgentBridge, AgentRemoteConsent, EndpointCapabilityStore};
use snapshotty_annotate::{AnnotationSessionStore, CanvasPresetStore};
use snapshotty_automations::{
    AutomationFileOriginTracker, AutomationFolderAccessStore, AutomationRunLog,
    AutomationSecretStore, AutomationStore, AutomationTomlCodec,
};
use snapshotty_config::{
    AppearanceMode, AutoImportStatus, ConfigurationExporter, ConfigurationSyncCoordinator,
    Preferences, PreferencesStore, SecretStore, SyncResult, SyncStatus,
};
use snapshotty_core::{
    CrashSentinel, DiagnosticLogCategory, DiagnosticLogLevel, DiagnosticLogger, L10n,
    SnapshottyPaths,
};
use snapshotty_db::{
    CaptureHistoryRecord, CaptureHistoryRetentionService, CaptureHistoryStore, CaptureHistoryType,
    CloudUploadHistoryStore, DatabaseManager, HistoryThumbnailGenerator, RecordingMetadataStore,
    RetentionPolicy,
};
use snapshotty_video::VideoEditorSessionStore;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::broadcast;
use uuid::Uuid;

/// How an interactive recording session should begin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingStartMode {
    /// Open the interactive area selection overlay to choose a custom rectangle.
    Area,
    /// Pre-target the full monitor under the pointer and open the recording control bar.
    Screen,
    /// Open the selection overlay in window-snap mode to pick a window.
    Window,
}

/// UI commands dispatched from the tray, CLI socket, global hotkeys, or `snapshotty://` deep links
/// onto the GTK4 main loop.
#[derive(Debug, Clone)]
pub enum AppAction {
    CaptureFullscreen {
        delayed: bool,
    },
    CaptureArea {
        initial_window_mode: bool,
        inline_annotate: bool,
        delayed: bool,
        via_toolbar: bool,
    },
    CaptureRepeatArea,
    CaptureActiveWindow,
    CaptureScrolling,
    CaptureOcr {
        translate: bool,
    },
    CaptureSmartElement,
    CaptureObjectCutout,
    PickColor,
    MeasureScreen,
    StartRecording {
        mode: RecordingStartMode,
    },
    ToggleRecordingShortcut,
    PauseResumeRecording,
    ToggleRecordingPen,
    RestartRecording,
    CancelDeleteRecording,
    /// Asks for confirmation, then discards (`restart == false`) or restarts the active recording.
    /// Used by links, which must never delete footage silently.
    ConfirmDiscardRecording {
        restart: bool,
    },
    StopRecording,
    OpenAnnotate {
        path: Option<PathBuf>,
        quick_access_id: Option<Uuid>,
    },
    OpenCombine {
        files: Vec<PathBuf>,
    },
    OpenVideoEditor {
        path: Option<PathBuf>,
        quick_access_id: Option<Uuid>,
    },
    /// Add a Quick Access card with a known id (used by automations, which refer to it later).
    ShowQuickAccessCard {
        id: Uuid,
        path: PathBuf,
        is_video: bool,
        is_gif: bool,
    },
    /// An editor opened from (or closed for) a Quick Access card: hold the card while editing.
    QuickAccessEditing {
        id: Uuid,
        editing: bool,
    },
    /// The file behind a Quick Access card was rewritten by an editor: reload its preview.
    QuickAccessRefresh {
        id: Uuid,
        path: PathBuf,
    },
    OpenCloudUploads,
    ToggleHistory,
    ToggleShortcutOverlay,
    OpenPreferences {
        tab: Option<String>,
    },
    OpenOnboarding {
        force: bool,
    },
    OpenWhatsNew,
    OpenCrashReport,
    OpenAutomationCanvas {
        automation_id: Option<Uuid>,
    },
    RunAutomation {
        ref_str: String,
        files: Vec<PathBuf>,
        external: bool,
    },
    ShowFileAutomationPicker {
        files: Vec<PathBuf>,
    },
    /// Import request from a link. `url` is the raw `url=` / `recipe=` value: an HTTPS URL,
    /// recipe JSON or base64 recipe JSON. Always confirmed by the user before anything happens.
    ImportAutomationUrl {
        url: String,
    },
    PostCaptureCompleted {
        path: PathBuf,
        is_video: bool,
        is_gif: bool,
        pin_to_screen: bool,
        skip_quick_access: bool,
    },
    ShowToast {
        title: String,
        body: Option<String>,
        is_error: bool,
    },
    CancelOverlay,
    Quit,
}

/// Central thread-safe application context shared across GTK4 windows, tray, IPC server,
/// capture/recording engines, and automation runners.
pub struct AppContext {
    pub app_version: String,
    pub app_build: String,
    pub app_id: String,
    pub paths: SnapshottyPaths,
    pub prefs_store: PreferencesStore,
    pub config_sync: Mutex<ConfigurationSyncCoordinator>,
    pub secrets: SecretStore,
    pub automation_secrets: AutomationSecretStore,
    pub automation_folders: AutomationFolderAccessStore,
    pub db: DatabaseManager,
    pub history_store: CaptureHistoryStore,
    pub thumbnails: HistoryThumbnailGenerator,
    pub cloud_history: CloudUploadHistoryStore,
    pub recording_metadata: RecordingMetadataStore,
    pub annotation_sessions: AnnotationSessionStore,
    pub canvas_presets: CanvasPresetStore,
    pub video_sessions: VideoEditorSessionStore,
    pub automations: RwLock<AutomationStore>,
    /// Capture started by an automation run that is waiting for the capture flow to finish it.
    pub automation_capture: crate::automation_capture::AutomationCaptureSlot,
    pub automation_log: AutomationRunLog,
    pub file_origins: Arc<AutomationFileOriginTracker>,
    pub agent_bridge: Arc<AgentBridge>,
    pub agent_consent: RwLock<AgentRemoteConsent>,
    pub endpoint_caps: EndpointCapabilityStore,
    pub logger: Arc<DiagnosticLogger>,
    pub crash_sentinel: CrashSentinel,
    pub did_previous_session_crash: bool,
    pub is_capturing: AtomicBool,
    pub is_recording: AtomicBool,
    pub is_recording_paused: AtomicBool,
    pub is_ocr_processing: AtomicBool,
    pub is_cli_active: AtomicBool,
    pub recording_elapsed_secs: Mutex<u64>,
    pub active_clipboard_paths: RwLock<HashSet<PathBuf>>,
    pub screencast_restore_token: RwLock<Option<String>>,
    pub remote_desktop_restore_token: RwLock<Option<String>>,
    pub seen_feature_intros: RwLock<HashSet<String>>,
    pub action_tx: broadcast::Sender<AppAction>,
}

impl AppContext {
    pub fn initialize() -> Result<Arc<Self>> {
        let paths = SnapshottyPaths::resolve();
        SnapshottyPaths::ensure_dir(&paths.config_dir)?;
        SnapshottyPaths::ensure_dir(&paths.data_dir)?;
        SnapshottyPaths::ensure_dir(&paths.captures_dir())?;
        SnapshottyPaths::ensure_dir(&paths.logs_dir())?;

        let crash_sentinel = CrashSentinel::new(&paths.state_dir);
        let did_crash = crash_sentinel.check_and_arm();

        let prefs_store = PreferencesStore::new(&paths)?;
        let initial_prefs = prefs_store.get();

        let mut automations =
            AutomationStore::new(&paths, Some(&initial_prefs.capture.after_capture));
        let automation_folders =
            AutomationFolderAccessStore::new(&paths, paths.default_export_dir());

        // Apply edits made to config.toml while the app was closed: preferences through the
        // coordinator, automations through the automations codec (which owns their TOML format).
        let config_sync = ConfigurationSyncCoordinator::new(&paths);
        let mut config_notes: Vec<(DiagnosticLogLevel, String)> = Vec::new();
        match config_sync.startup_auto_import(&prefs_store, &mut serde_json::Value::Null) {
            Ok(result) if result.status == AutoImportStatus::Applied => {
                config_notes.extend(
                    result
                        .warnings
                        .iter()
                        .map(|w| (DiagnosticLogLevel::Wrn, format!("config.toml: {w}"))),
                );
                if let Ok(source) = std::fs::read_to_string(config_sync.config_path()) {
                    config_notes.extend(
                        apply_config_automations(
                            &mut automations,
                            &source,
                            Some(&automation_folders),
                        )
                        .into_iter()
                        .map(|w| (DiagnosticLogLevel::Wrn, format!("config.toml: {w}"))),
                    );
                }
            }
            Ok(result) if result.status == AutoImportStatus::Failed => {
                // A typo must not fail silently: nothing was applied and the file stays as it is.
                config_notes.extend(result.errors.iter().map(|e| {
                    (
                        DiagnosticLogLevel::Err,
                        format!("config.toml was not applied: {}: {}", e.path, e.message),
                    )
                }));
            }
            _ => {}
        }

        let prefs = prefs_store.get();
        L10n::set_language(prefs.general.language);

        let logger = Arc::new(DiagnosticLogger::new(
            paths.logs_dir(),
            prefs.general.diagnostics_enabled,
        ));
        logger.start_session(env!("CARGO_PKG_VERSION"), did_crash);
        logger.cleanup_old_logs(prefs.general.diagnostics_retention_days);
        for (level, note) in &config_notes {
            logger.log(*level, DiagnosticLogCategory::System, note, Some("config"));
        }

        let db_path = paths.database_path();
        let db = match DatabaseManager::open(&db_path) {
            Ok(mgr) => mgr,
            Err(err) => {
                logger.log(
                    DiagnosticLogLevel::Err,
                    DiagnosticLogCategory::System,
                    &format!("Database open failed ({err}); archiving and resetting"),
                    None,
                );
                let _ = DatabaseManager::reset_with_recovery_archive(&db_path);
                DatabaseManager::open(&db_path)?
            }
        };

        let history_store = CaptureHistoryStore::new(db.clone());
        let thumbnails = HistoryThumbnailGenerator::new(paths.history_thumbnails_dir())?;
        let cloud_history = CloudUploadHistoryStore::new(db.clone());
        let recording_metadata = RecordingMetadataStore;
        let annotation_sessions = AnnotationSessionStore::for_paths(&paths);
        let canvas_presets = CanvasPresetStore::for_paths(&paths);
        let video_sessions = VideoEditorSessionStore::for_paths(&paths);
        let automation_log = AutomationRunLog::new(&paths);
        let secrets = SecretStore::new(&paths);
        let automation_secrets = AutomationSecretStore::new_vault_only(&paths);
        let endpoint_caps = EndpointCapabilityStore::for_paths(&paths);

        let (action_tx, _) = broadcast::channel(256);

        let token_file = paths.data_dir.join("portal-tokens.json");
        let (sc_tok, rd_tok, seen_intros) = Self::load_local_tokens(&token_file);

        Ok(Arc::new(Self {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            app_build: "100".to_string(),
            app_id: "app.snapshotty.Snapshotty".to_string(),
            paths,
            prefs_store,
            config_sync: Mutex::new(config_sync),
            secrets,
            automation_secrets,
            automation_folders,
            db,
            history_store,
            thumbnails,
            cloud_history,
            recording_metadata,
            annotation_sessions,
            canvas_presets,
            video_sessions,
            automations: RwLock::new(automations),
            automation_capture: Default::default(),
            automation_log,
            file_origins: Arc::new(AutomationFileOriginTracker::default()),
            agent_bridge: Arc::new(AgentBridge::new()),
            agent_consent: RwLock::new(AgentRemoteConsent::from_preferences(&prefs.annotate)),
            endpoint_caps,
            logger,
            crash_sentinel,
            did_previous_session_crash: did_crash,
            is_capturing: AtomicBool::new(false),
            is_recording: AtomicBool::new(false),
            is_recording_paused: AtomicBool::new(false),
            is_ocr_processing: AtomicBool::new(false),
            is_cli_active: AtomicBool::new(false),
            recording_elapsed_secs: Mutex::new(0),
            active_clipboard_paths: RwLock::new(HashSet::new()),
            screencast_restore_token: RwLock::new(sc_tok),
            remote_desktop_restore_token: RwLock::new(rd_tok),
            seen_feature_intros: RwLock::new(seen_intros),
            action_tx,
        }))
    }

    pub fn prefs(&self) -> Preferences {
        self.prefs_store.get()
    }

    pub fn dispatch(&self, action: AppAction) {
        let _ = self.action_tx.send(action);
    }

    pub fn update_preferences<F>(&self, mutator: F)
    where
        F: FnOnce(&mut Preferences),
    {
        if self.prefs_store.update(mutator).is_ok() {
            let current = self.prefs_store.get();
            L10n::set_language(current.general.language);
            self.logger.set_enabled(current.general.diagnostics_enabled);
            self.sync_config_toml();
        }
    }

    /// Records a capture in the history, unless the user turned history off in Settings.
    pub fn record_history(
        &self,
        path: &Path,
        kind: CaptureHistoryType,
        width: Option<u32>,
        height: Option<u32>,
        duration_seconds: Option<f64>,
    ) -> Option<CaptureHistoryRecord> {
        if !self.prefs().history.enabled {
            return None;
        }
        match self
            .history_store
            .add_capture(path, kind, width, height, duration_seconds)
        {
            Ok(record) => Some(record),
            Err(err) => {
                tracing::warn!("history record failed: {err}");
                None
            }
        }
    }

    /// Applies "keep for N days" and "maximum items" from Settings. Only history records, the
    /// temporary captures they point to and orphaned thumbnails are removed; editor sessions (which
    /// hold the preserved originals of edited files) are never touched.
    pub fn run_history_retention(&self) {
        let history = self.prefs().history;
        let policy = RetentionPolicy {
            history_enabled: history.enabled,
            retention_days: history.retention_days,
            max_count: history.max_count as usize,
        };
        match CaptureHistoryRetentionService.sweep_records(
            &self.history_store,
            &self.paths,
            &policy,
            chrono::Utc::now(),
        ) {
            Ok(report) => {
                let removed = report.deleted_records_by_age
                    + report.deleted_records_by_count
                    + report.deleted_temp_files;
                if removed > 0 {
                    self.logger.log(
                        DiagnosticLogLevel::Inf,
                        DiagnosticLogCategory::System,
                        &format!(
                            "History retention removed {} record(s) and {} temporary file(s)",
                            report.deleted_records_by_age + report.deleted_records_by_count,
                            report.deleted_temp_files
                        ),
                        Some("history"),
                    );
                }
            }
            Err(err) => self.logger.log(
                DiagnosticLogLevel::Wrn,
                DiagnosticLogCategory::System,
                &format!("History retention failed: {err}"),
                Some("history"),
            ),
        }
    }

    pub fn sync_config_toml(&self) {
        let _ = self.sync_config_toml_status();
    }

    /// The automations section of `config.toml`, rendered by the automations codec (the same one
    /// that reads it back, so hand edits round trip instead of being dropped).
    fn automations_toml_section(&self) -> Option<String> {
        self.automations
            .read()
            .ok()
            .map(|a| AutomationTomlCodec::encode_store(&a, Some(&self.automation_folders)))
    }

    /// Writes `config.toml` when that is safe and reports what happened. A
    /// [`SyncStatus::Conflict`] means someone edited the file and Snapshotty left it alone.
    pub fn sync_config_toml_status(&self) -> Option<SyncResult> {
        let sync = self.config_sync.lock().ok()?;
        let section = self.automations_toml_section()?;
        sync.sync_if_safe_with_automations_toml(&self.prefs_store, &section)
            .ok()
    }

    /// The signature of the externally edited `config.toml` that Snapshotty refused to overwrite,
    /// or `None` when the file and the app agree.
    pub fn config_conflict(&self) -> Option<String> {
        let result = self.sync_config_toml_status()?;
        (result.status == SyncStatus::Conflict).then(|| {
            // An unreadable signature still has to be reported as a conflict.
            result.observed_file_signature.unwrap_or_default()
        })
    }

    /// Resolves a conflict by overwriting `config.toml` with the app's current settings.
    pub fn keep_app_config(&self, observed_signature: &str) -> Result<(), String> {
        let sync = self
            .config_sync
            .lock()
            .map_err(|_| "config is busy".to_string())?;
        let section = self
            .automations_toml_section()
            .ok_or_else(|| "automations are busy".to_string())?;
        sync.force_sync_with_automations_toml(
            &self.prefs_store,
            &section,
            Some(observed_signature).filter(|s| !s.is_empty()),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Replaces the settings (and automations, when the text has them) with a `config.toml`.
    /// Nothing is applied when validation fails. Returns warnings to show the user.
    pub fn import_config_text(&self, toml: &str) -> Result<Vec<String>, Vec<String>> {
        let outcome = {
            let sync = self
                .config_sync
                .lock()
                .map_err(|_| vec!["config is busy".to_string()])?;
            let mut ignored = serde_json::Value::Null;
            sync.import_and_replace(&self.prefs_store, &mut ignored, toml)
                .map_err(|errs| {
                    errs.iter()
                        .map(|e| {
                            if e.path.is_empty() {
                                e.message.clone()
                            } else {
                                format!("{}: {}", e.path, e.message)
                            }
                        })
                        .collect::<Vec<_>>()
                })?
        };
        let mut notes = outcome.warnings;
        if let Ok(mut store) = self.automations.write() {
            notes.extend(apply_config_automations(
                &mut store,
                toml,
                Some(&self.automation_folders),
            ));
        }
        let current = self.prefs_store.get();
        L10n::set_language(current.general.language);
        self.logger.set_enabled(current.general.diagnostics_enabled);
        self.sync_config_toml();
        Ok(notes)
    }

    /// The settings and automations as a `config.toml` document.
    pub fn export_config_text(&self) -> Option<String> {
        let section = self.automations_toml_section()?;
        Some(ConfigurationExporter::export_with_automations_toml(
            &self.prefs_store.get(),
            &section,
        ))
    }

    /// Returns every setting to its default. Automations, history and files are kept.
    pub fn reset_settings(&self) -> Result<(), String> {
        let sync = self
            .config_sync
            .lock()
            .map_err(|_| "config is busy".to_string())?;
        let section = self
            .automations_toml_section()
            .ok_or_else(|| "automations are busy".to_string())?;
        sync.reset_preferences_with_automations_toml(&self.prefs_store, &section)
            .map_err(|e| e.to_string())?;
        let current = self.prefs_store.get();
        L10n::set_language(current.general.language);
        self.logger.set_enabled(current.general.diagnostics_enabled);
        Ok(())
    }

    pub fn save_portal_tokens(&self) {
        let token_file = self.paths.data_dir.join("portal-tokens.json");
        let sc = self
            .screencast_restore_token
            .read()
            .ok()
            .and_then(|g| g.clone());
        let rd = self
            .remote_desktop_restore_token
            .read()
            .ok()
            .and_then(|g| g.clone());
        let intros: Vec<String> = self
            .seen_feature_intros
            .read()
            .ok()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        let payload = serde_json::json!({
            "screencast": sc,
            "remote_desktop": rd,
            "seen_intros": intros,
        });
        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
            let _ = std::fs::write(token_file, bytes);
        }
    }

    fn load_local_tokens(path: &Path) -> (Option<String>, Option<String>, HashSet<String>) {
        let Ok(bytes) = std::fs::read(path) else {
            return (None, None, HashSet::new());
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return (None, None, HashSet::new());
        };
        let sc = val
            .get("screencast")
            .and_then(|v| v.as_str())
            .map(String::from);
        let rd = val
            .get("remote_desktop")
            .and_then(|v| v.as_str())
            .map(String::from);
        let intros = val
            .get("seen_intros")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        (sc, rd, intros)
    }

    pub fn is_dark_mode(&self) -> bool {
        let mode = self.prefs_store.get().general.appearance;
        match mode {
            AppearanceMode::Dark => true,
            AppearanceMode::Light => false,
            AppearanceMode::System => {
                if let Ok(out) = Command::new("gsettings")
                    .args(["get", "org.gnome.desktop.interface", "color-scheme"])
                    .output()
                    && out.status.success()
                {
                    let val = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                    if val.contains("prefer-dark") {
                        return true;
                    }
                    if val.contains("prefer-light") {
                        return false;
                    }
                }
                if let Ok(out) = Command::new("gsettings")
                    .args(["get", "org.gnome.desktop.interface", "gtk-theme"])
                    .output()
                    && out.status.success()
                {
                    let val = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
                    if val.contains("dark") {
                        return true;
                    }
                }
                true
            }
        }
    }

    pub fn play_sound(&self, name: &str) {
        if !self.prefs_store.get().general.play_sounds {
            return;
        }
        let candidates = [
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|r| r.join("assets").join("sounds").join(format!("{name}.ogg")))
                .unwrap_or_default(),
            self.paths
                .data_dir
                .join("Sounds")
                .join(format!("{name}.ogg")),
            PathBuf::from(format!("/usr/share/snapshotty/sounds/{name}.ogg")),
        ];
        if let Some(sound_path) = candidates.into_iter().find(|p| p.exists()) {
            let _ = Command::new("pw-play")
                .arg(&sound_path)
                .spawn()
                .or_else(|_| Command::new("paplay").arg(&sound_path).spawn());
        }
    }

    pub fn reveal_in_file_manager(path: &Path) {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let _ = Command::new("xdg-open").arg(target).spawn();
    }

    pub fn open_url(url: &str) {
        if url.starts_with("https://") || url.starts_with("http://") {
            let _ = Command::new("xdg-open").arg(url).spawn();
        }
    }

    pub fn shutdown(&self) {
        self.is_recording.store(false, Ordering::SeqCst);
        self.sync_config_toml();
        self.crash_sentinel.mark_terminated();
    }
}

/// Applies the `[automations]` section of a hand-edited `config.toml` to `store` and returns the
/// warnings to show. Edited automations go through the codec's review rules, so anything with
/// network or code steps stays switched off until reviewed. A file without any automations never
/// wipes the store (older versions wrote an empty section).
pub(crate) fn apply_config_automations(
    store: &mut AutomationStore,
    toml_source: &str,
    folders: Option<&AutomationFolderAccessStore>,
) -> Vec<String> {
    match AutomationTomlCodec::decode(toml_source, folders, Some(store)) {
        Ok(parsed) => {
            let mut warnings = parsed.warnings;
            match parsed.automations {
                Some(list) if !list.is_empty() => store.replace_all(list),
                Some(_) => warnings
                    .push("the automations section is empty; your automations were kept".into()),
                None => {}
            }
            warnings
        }
        Err(err) => vec![format!("automations were not applied: {err}")],
    }
}

#[cfg(test)]
mod config_automation_tests {
    use super::*;
    use snapshotty_automations::{
        Automation, AutomationHttpMethod, AutomationSource, AutomationStep, AutomationStepAction,
        AutomationWebhookBodyKind, AutomationWebhookConfig,
    };

    fn store_with(name: &str) -> (AutomationStore, uuid::Uuid) {
        let mut store = AutomationStore::in_memory(false, None);
        let a = Automation::new(
            name,
            AutomationSource::Input,
            vec![AutomationStep::new(AutomationStepAction::Notify)],
        );
        let id = a.id;
        assert!(store.add(a));
        (store, id)
    }

    #[test]
    fn hand_edits_in_config_toml_reach_the_store_and_survive_the_next_sync() {
        let (mut store, id) = store_with("Original name");
        let exported = AutomationTomlCodec::encode_store(&store, None);
        assert!(
            exported.contains("Original name"),
            "automations are exported"
        );

        // The user renames it in the file; the next start applies it.
        let edited = exported.replace("Original name", "Renamed by hand");
        assert!(apply_config_automations(&mut store, &edited, None).is_empty());
        assert_eq!(store.automation(id).unwrap().name, "Renamed by hand");

        // ...and exporting again keeps the edit instead of overwriting it with the old value.
        let again = AutomationTomlCodec::encode_store(&store, None);
        assert!(again.contains("Renamed by hand") && !again.contains("Original name"));
    }

    #[test]
    fn an_empty_automations_section_never_wipes_the_store() {
        let (mut store, id) = store_with("Keep me");
        let warnings = apply_config_automations(&mut store, "[automations]\n", None);
        assert!(store.automation(id).is_some(), "automation must survive");
        assert!(warnings.iter().any(|w| w.contains("kept")), "{warnings:?}");
        // No section at all is a no-op as well.
        assert!(apply_config_automations(&mut store, "schema_version = 1\n", None).is_empty());
        assert!(store.automation(id).is_some());
    }

    #[test]
    fn a_hand_added_webhook_automation_arrives_switched_off_for_review() {
        let (store, _) = store_with("Seed");
        let mut hostile = Automation::new(
            "Added in the file",
            AutomationSource::Input,
            vec![AutomationStep::new(AutomationStepAction::Webhook(
                AutomationWebhookConfig {
                    url: "https://example.com/hook".into(),
                    method: AutomationHttpMethod::Post,
                    headers: Vec::new(),
                    body_kind: AutomationWebhookBodyKind::Json,
                    json_template: "{}".into(),
                    fields: Vec::new(),
                    file_field: "file".into(),
                    response_link_path: None,
                    response_to_text: false,
                    timeout: 10.0,
                },
            ))],
        );
        hostile.needs_review = false;
        let hostile_id = hostile.id;
        let text = AutomationTomlCodec::encode(&[hostile], None);

        let mut target = store;
        let warnings = apply_config_automations(&mut target, &text, None);
        let imported = target.automation(hostile_id).expect("imported");
        assert!(
            imported.needs_review,
            "webhook steps need review before running"
        );
        assert!(
            warnings.iter().any(|w| w.contains("review")),
            "{warnings:?}"
        );
    }

    #[test]
    fn invalid_toml_reports_instead_of_changing_anything() {
        let (mut store, id) = store_with("Stable");
        let warnings = apply_config_automations(&mut store, "this is [not toml", None);
        assert!(
            warnings.iter().any(|w| w.contains("not applied")),
            "{warnings:?}"
        );
        assert_eq!(store.automation(id).unwrap().name, "Stable");
    }
}
