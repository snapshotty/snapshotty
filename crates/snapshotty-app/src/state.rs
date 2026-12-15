use anyhow::Result;
use snapshotty_agent::{AgentBridge, AgentRemoteConsent, EndpointCapabilityStore};
use snapshotty_annotate::{AnnotationSessionStore, CanvasPresetStore};
use snapshotty_automations::{
    AutomationFileOriginTracker, AutomationFolderAccessStore, AutomationRunLog,
    AutomationSecretStore, AutomationStore,
};
use snapshotty_config::{
    AppearanceMode, ConfigurationSyncCoordinator, Preferences, PreferencesStore, SecretStore,
};
use snapshotty_core::{
    CrashSentinel, DiagnosticLogCategory, DiagnosticLogLevel, DiagnosticLogger, L10n,
    SnapshottyPaths,
};
use snapshotty_db::{
    CaptureHistoryStore, CloudUploadHistoryStore, DatabaseManager, HistoryThumbnailGenerator,
    RecordingMetadataStore,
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

        let automations = AutomationStore::new(&paths, Some(&initial_prefs.capture.after_capture));
        let mut auto_json = serde_json::to_value(automations.automations()).unwrap_or_default();

        let config_sync = ConfigurationSyncCoordinator::new(&paths);
        let _ = config_sync.startup_auto_import(&prefs_store, &mut auto_json);

        let prefs = prefs_store.get();
        L10n::set_language(prefs.general.language);

        let logger = Arc::new(DiagnosticLogger::new(
            paths.logs_dir(),
            prefs.general.diagnostics_enabled,
        ));
        logger.start_session(env!("CARGO_PKG_VERSION"), did_crash);
        logger.cleanup_old_logs(prefs.general.diagnostics_retention_days);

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
        let automation_folders =
            AutomationFolderAccessStore::new(&paths, paths.default_export_dir());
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

    pub fn sync_config_toml(&self) {
        if let Ok(sync) = self.config_sync.lock() {
            let auto_json = self
                .automations
                .read()
                .ok()
                .map(|a| serde_json::to_value(a.automations()).unwrap_or_default())
                .unwrap_or_default();
            let _ = sync.sync_if_safe(&self.prefs_store, &auto_json);
        }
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
