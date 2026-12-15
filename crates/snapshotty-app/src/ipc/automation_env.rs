//! Bridges `snapshotty_automations::AutomationRunner` & M7 Event Monitors into live desktop
//! capture, recording, clipboard, cloud, translation, canvas preset, and AI services.

use crate::automation_capture::PendingAutomationCapture;
use crate::backend::{DisplayBackend, ScreenRecordingManager, SystemClipboard};
use crate::blocking_dialog::choose_blocking;
use crate::history::{upload_file_to_custom_uploader, upload_file_with_configured_provider};
use crate::state::{AppAction, AppContext, RecordingStartMode};
use image::DynamicImage;
use snapshotty_agent::AgentProviderSelection;
use snapshotty_annotate::{AnnotationSessionData, render_background_and_frame};
use snapshotty_automations::{
    Automation, AutomationAiAnnotateConfig, AutomationAiProvider, AutomationAppSnapshot,
    AutomationCaptureMode, AutomationCaptureSpec, AutomationCaptureStarter,
    AutomationEventDispatcher, AutomationEventMonitor, AutomationFileKind, AutomationFolderRef,
    AutomationFolderWatcher, AutomationFolderWatcherTiming, AutomationInput, AutomationInvocation,
    AutomationLaunchOutcome, AutomationLaunchStart, AutomationLauncher,
    AutomationNotificationContext, AutomationOcrConfig, AutomationPickerChoice, AutomationRef,
    AutomationRunEnvironment, AutomationRunRecord, AutomationRunUpdate, AutomationRunner,
    AutomationSource, AutomationStepError, AutomationUploadDestination, OptimizeImageFormat,
    OptimizeSettings, PostCaptureRouting,
};
use snapshotty_cloud::CloudUploadResult;
use snapshotty_config::{CustomOcrModel, ImageFormatOption};
use snapshotty_core::Size;
use snapshotty_db::CaptureHistoryType;
use snapshotty_media::{
    GifConverter, ImageEncoder, OcrContentType, OcrProviderConfig, OcrQrPayloadComposer,
    OcrService, QrCodeService, TranslationEngineSelection,
};
use snapshotty_proto::{
    CliAutomationList, CliAutomationRunResult, CliAutomationRunState, CliAutomationSummary,
    CliError, CliErrorCode,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub struct AppAutomationBridge {
    pub ctx: Arc<AppContext>,
    pub display: Arc<DisplayBackend>,
    pub recorder: Arc<ScreenRecordingManager>,
    pub interactive: bool,
    /// Runner whose runs this bridge starts captures for; set once the runner exists.
    runner: OnceLock<Weak<AutomationRunner>>,
}

impl AppAutomationBridge {
    pub fn new(
        ctx: Arc<AppContext>,
        display: Arc<DisplayBackend>,
        recorder: Arc<ScreenRecordingManager>,
        interactive: bool,
    ) -> Self {
        Self {
            ctx,
            display,
            recorder,
            interactive,
            runner: OnceLock::new(),
        }
    }

    /// Tells the bridge which runner owns the pending runs it starts captures for.
    pub fn attach_runner(&self, runner: &Arc<AutomationRunner>) {
        let _ = self.runner.set(Arc::downgrade(runner));
    }

    fn lookup_endpoint_secret(&self, model: &CustomOcrModel) -> Option<String> {
        let key_name = format!("ai_endpoint:{}", model.id);
        self.ctx
            .secrets
            .get("snapshotty.ai", &key_name)
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }
}

impl AutomationCaptureStarter for AppAutomationBridge {
    fn automation_capture_blocker(
        &self,
    ) -> Option<snapshotty_automations::AutomationLaunchRejection> {
        use std::sync::atomic::Ordering;
        if self.ctx.is_capturing.load(Ordering::SeqCst)
            || self.ctx.is_recording.load(Ordering::SeqCst)
        {
            Some(snapshotty_automations::AutomationLaunchRejection::CaptureInProgress)
        } else {
            None
        }
    }

    fn start_automation_capture(&self, spec: AutomationCaptureSpec, routing: PostCaptureRouting) {
        // Hand the run to the capture flow before the capture starts: it completes the run with the
        // captured file, or abandons it when the capture is cancelled.
        let Some(runner) = self.runner.get().and_then(Weak::upgrade) else {
            return;
        };
        self.ctx.automation_capture.set(PendingAutomationCapture {
            runner,
            routing,
            save_to_export: spec.save_to_export_directory,
            is_recording: spec.mode.is_recording(),
        });
        match spec.mode {
            AutomationCaptureMode::Area => self.ctx.dispatch(AppAction::CaptureArea {
                initial_window_mode: false,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            }),
            AutomationCaptureMode::Fullscreen => self
                .ctx
                .dispatch(AppAction::CaptureFullscreen { delayed: false }),
            AutomationCaptureMode::ActiveWindow => {
                self.ctx.dispatch(AppAction::CaptureActiveWindow)
            }
            AutomationCaptureMode::ApplicationWindow => self.ctx.dispatch(AppAction::CaptureArea {
                initial_window_mode: true,
                inline_annotate: false,
                delayed: false,
                via_toolbar: false,
            }),
            AutomationCaptureMode::Scrolling => self.ctx.dispatch(AppAction::CaptureScrolling),
            AutomationCaptureMode::RecordingArea => self.ctx.dispatch(AppAction::StartRecording {
                mode: RecordingStartMode::Area,
            }),
            AutomationCaptureMode::RecordingWindow => {
                self.ctx.dispatch(AppAction::StartRecording {
                    mode: RecordingStartMode::Window,
                })
            }
        }
    }
}

impl AutomationRunEnvironment for AppAutomationBridge {
    fn copy_images(&self, paths: &[PathBuf]) -> u64 {
        let Some(first) = paths.first() else {
            return SystemClipboard::change_count();
        };
        let mode = self.ctx.prefs().capture.clipboard_content;
        SystemClipboard::copy_captured_image(&self.ctx, first, mode)
            .unwrap_or_else(|_| SystemClipboard::change_count())
    }

    fn copy_media(&self, path: &Path) -> u64 {
        SystemClipboard::copy_file_uri(&self.ctx, path)
            .unwrap_or_else(|_| SystemClipboard::change_count())
    }

    fn copy_text(&self, text: &str) -> u64 {
        SystemClipboard::copy_text(text).unwrap_or_else(|_| SystemClipboard::change_count())
    }

    fn pasteboard_change_count(&self) -> u64 {
        SystemClipboard::change_count()
    }

    fn is_upload_configured(&self, destination: AutomationUploadDestination) -> bool {
        let prefs = self.ctx.prefs();
        match destination {
            AutomationUploadDestination::Default => true,
            AutomationUploadDestination::CustomUploader(id) => {
                prefs.cloud.custom_uploaders.iter().any(|u| u.id == id)
            }
        }
    }

    fn upload(
        &self,
        path: &Path,
        destination: AutomationUploadDestination,
    ) -> Result<CloudUploadResult, AutomationStepError> {
        // The step names its destination: never send the file somewhere else.
        match destination {
            AutomationUploadDestination::Default => {
                upload_file_with_configured_provider(&self.ctx, path)
            }
            AutomationUploadDestination::CustomUploader(id) => {
                upload_file_to_custom_uploader(&self.ctx, path, id)
            }
        }
        .map_err(|e| AutomationStepError::Failed(e.to_string()))
    }

    fn show_quick_access(
        &self,
        path: &Path,
        kind: AutomationFileKind,
        _session_data: Option<&AnnotationSessionData>,
    ) -> Option<Uuid> {
        self.ctx.dispatch(AppAction::PostCaptureCompleted {
            path: path.to_path_buf(),
            is_video: kind == AutomationFileKind::Video,
            is_gif: kind == AutomationFileKind::Gif,
            pin_to_screen: false,
            skip_quick_access: false,
        });
        Some(Uuid::new_v4())
    }

    fn open_annotate(
        &self,
        path: &Path,
        quick_access_item_id: Option<Uuid>,
        _session_data: Option<&AnnotationSessionData>,
    ) {
        self.ctx.dispatch(AppAction::OpenAnnotate {
            path: Some(path.to_path_buf()),
            quick_access_id: quick_access_item_id,
        });
    }

    fn pin(&self, path: &Path) -> bool {
        self.ctx.dispatch(AppAction::PostCaptureCompleted {
            path: path.to_path_buf(),
            is_video: false,
            is_gif: false,
            pin_to_screen: true,
            skip_quick_access: true,
        });
        true
    }

    fn reveal(&self, paths: &[PathBuf]) {
        if let Some(first) = paths.first() {
            AppContext::reveal_in_file_manager(first);
        }
    }

    fn apply_canvas_preset(
        &self,
        preset_id: Option<Uuid>,
        source: &Path,
        destination: &Path,
    ) -> Result<Option<AnnotationSessionData>, AutomationStepError> {
        let presets = self.ctx.canvas_presets.load_presets();
        let chosen = match preset_id {
            Some(id) => presets.into_iter().find(|p| p.id == id),
            None => self
                .ctx
                .canvas_presets
                .load_default_preset_id(&presets)
                .and_then(|def_id| presets.into_iter().find(|p| p.id == def_id)),
        }
        .ok_or(AutomationStepError::CanvasPresetMissing)?;

        let img = image::open(source)
            .map_err(|_| AutomationStepError::NoFile)?
            .to_rgba8();
        let effects = chosen.payload.to_canvas_effects();
        let rendered = render_background_and_frame(&img, &effects, None)
            .map_err(|_| AutomationStepError::RenderFailed)?;
        let dyn_img = DynamicImage::ImageRgba8(rendered);
        ImageEncoder::encode_to_file(
            &dyn_img,
            destination,
            ImageFormatOption::Png,
            0.95,
            1.0,
            false,
        )
        .map_err(|_| AutomationStepError::RenderFailed)?;
        let mut data = AnnotationSessionData::new(fs::read(source).unwrap_or_default());
        data.source_logical_size = Some(Size::new(f64::from(img.width()), f64::from(img.height())));
        data.canvas_effects = effects;
        Ok(Some(data))
    }

    fn optimize_settings(&self, _preset_id: Uuid) -> Option<OptimizeSettings> {
        Some(OptimizeSettings {
            scale_percent: 100,
            format: OptimizeImageFormat::Webp,
            quality_percent: 82,
            max_file_size_bytes: None,
        })
    }

    fn recognize_text(
        &self,
        path: &Path,
        config: &AutomationOcrConfig,
    ) -> Result<String, AutomationStepError> {
        let img = image::open(path).map_err(|_| AutomationStepError::NoFile)?;
        let prefs = self.ctx.prefs();
        let provider_cfg = resolve_ocr_provider(
            &self.ctx,
            &prefs.ocr_translate.ocr_selected_model,
            &prefs.ocr_translate.ocr_custom_models,
        );
        let res = OcrService::recognize_with_content_type(
            &img,
            config.language_identifier.as_deref(),
            OcrContentType::InterfaceText,
            &provider_cfg,
            false,
        )
        .ok()
        .map(|r| r.text)
        .filter(|t| !t.trim().is_empty());

        if !config.include_qr {
            return res.ok_or(AutomationStepError::NoTextFound);
        }
        let qr = QrCodeService::detect(&img);
        OcrQrPayloadComposer::compose(res.as_deref(), &qr, "QR Codes")
            .ok_or(AutomationStepError::NoTextFound)
    }

    fn translate(
        &self,
        text: &str,
        target_language: Option<&str>,
    ) -> Result<String, AutomationStepError> {
        let prefs = self.ctx.prefs();
        let target = target_language
            .or(prefs.ocr_translate.translate_target_language.as_deref())
            .unwrap_or("en");
        let engine = TranslationEngineSelection::from_persisted(
            &prefs.ocr_translate.translate_selected_engine,
        );
        let api_key = match &engine {
            TranslationEngineSelection::Custom(id) => prefs
                .ocr_translate
                .ocr_custom_models
                .iter()
                .find(|m| &m.id == id)
                .and_then(|m| self.lookup_endpoint_secret(m)),
            TranslationEngineSelection::Builtin => None,
        };
        crate::translation::translate_text(
            &self.ctx,
            text,
            target,
            &engine,
            &prefs.ocr_translate.ocr_custom_models,
            api_key.as_deref(),
            self.interactive,
        )
        .map(|r| r.translated_text)
        .map_err(AutomationStepError::TranslationUnavailable)
    }

    fn convert_to_gif(
        &self,
        video_path: &Path,
        config: &snapshotty_automations::AutomationGifConfig,
    ) -> Result<PathBuf, AutomationStepError> {
        let out_gif = video_path.with_extension("gif");
        GifConverter::convert_video_to_gif(
            video_path,
            &out_gif,
            Some(config.clamped_fps()),
            Some(config.clamped_max_width()),
            None,
        )
        .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
        Ok(out_gif)
    }

    fn resolve_folder(
        &self,
        folder_ref: AutomationFolderRef,
    ) -> Result<PathBuf, AutomationStepError> {
        self.ctx
            .automation_folders
            .resolve(folder_ref)
            .ok_or(AutomationStepError::FolderUnavailable)
    }

    fn secret_value(&self, name: &str) -> Option<String> {
        self.ctx.automation_secrets.value(name)
    }

    fn allows_code_steps(&self) -> bool {
        self.ctx.prefs().general.allow_code_steps
    }

    fn open_in_app(
        &self,
        items: &[String],
        app_bundle_id: &str,
        app_name: &str,
    ) -> Result<(), AutomationStepError> {
        let target = if !app_bundle_id.is_empty() {
            app_bundle_id
        } else {
            app_name
        };
        if !target.is_empty()
            && std::process::Command::new("gtk-launch")
                .arg(target)
                .args(items)
                .spawn()
                .is_ok()
        {
            return Ok(());
        }
        if !app_name.is_empty()
            && std::process::Command::new(app_name.to_ascii_lowercase())
                .args(items)
                .spawn()
                .is_ok()
        {
            return Ok(());
        }
        if let Some(first) = items.first() {
            let _ = std::process::Command::new("xdg-open").arg(first).spawn();
            return Ok(());
        }
        Err(AutomationStepError::AppNotFound(app_name.to_string()))
    }

    fn automation(&self, id: Uuid) -> Option<Automation> {
        self.ctx.automations.read().ok()?.automation(id).cloned()
    }

    fn describe_image(
        &self,
        path: &Path,
        config: &AutomationAiAnnotateConfig,
        interactive: bool,
    ) -> Result<String, AutomationStepError> {
        let img = image::open(path)
            .map_err(|_| AutomationStepError::NoFile)?
            .to_rgba8();
        let prefs = self.ctx.prefs();
        let selection = match &config.provider {
            AutomationAiProvider::Settings => {
                AgentProviderSelection::from_persisted(&prefs.annotate.ai_provider)
            }
            AutomationAiProvider::Endpoint(id) => AgentProviderSelection::Endpoint(*id),
            AutomationAiProvider::Cli(kind) => {
                AgentProviderSelection::from_persisted(&format!("cli:{kind}"))
            }
        };
        crate::ai_describe::describe_image(&self.ctx, &img, &config.prompt, &selection, interactive)
            .map_err(AutomationStepError::Failed)
    }

    fn record_history(&self, path: &Path, kind: AutomationFileKind) {
        let hist_type = match kind {
            AutomationFileKind::Image => CaptureHistoryType::Screenshot,
            AutomationFileKind::Video => CaptureHistoryType::Video,
            AutomationFileKind::Gif => CaptureHistoryType::Gif,
        };
        let (w, h) = image::image_dimensions(path).ok().unzip();
        let _ = self
            .ctx
            .history_store
            .add_capture(path, hist_type, w, h, None);
    }

    fn notify(
        &self,
        title: &str,
        body: &str,
        is_error: bool,
        _context: Option<&AutomationNotificationContext>,
    ) {
        self.ctx.dispatch(AppAction::ShowToast {
            title: title.to_string(),
            body: (!body.is_empty()).then(|| body.to_string()),
            is_error,
        });
    }

    fn run_did_update(&self, _update: AutomationRunUpdate) {}

    fn record_run(&self, record: AutomationRunRecord) {
        self.ctx.automation_log.append(record);
    }

    fn pick(
        &self,
        title: &str,
        _thumbnail: Option<&Path>,
        choices: &[AutomationPickerChoice],
    ) -> Option<AutomationPickerChoice> {
        // "Ask" needs a person. Runs from links, scripts and event triggers have nobody to ask and
        // must not silently pick for them: they cancel instead.
        if !self.interactive {
            return None;
        }
        let labels: Vec<String> = choices.iter().map(|c| c.title.clone()).collect();
        let picked = choose_blocking(
            title,
            "Choose how to continue this automation.",
            &labels,
            "Cancel",
            Duration::from_secs(300),
        )?;
        choices.get(picked).cloned()
    }
}

fn resolve_ocr_provider(
    ctx: &AppContext,
    selected: &str,
    models: &[CustomOcrModel],
) -> OcrProviderConfig {
    OcrProviderConfig::from_selection(
        selected,
        models,
        |id| {
            ctx.secrets
                .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                .ok()
                .flatten()
        },
        Some(ctx.paths.models_dir()),
    )
}

/// Lists all non-system user automations for `automation.list`.
pub fn list_cli_automations(ctx: &AppContext) -> CliAutomationList {
    let store = ctx.automations.read().expect("automations lock poisoned");
    let list = store
        .automations()
        .iter()
        .map(|a| CliAutomationSummary {
            id: a.id.to_string(),
            name: a.display_name().to_string(),
            source: match &a.source {
                AutomationSource::Capture { mode, .. } => mode.raw_value().to_string(),
                AutomationSource::Input => "input".to_string(),
                AutomationSource::ClipboardImage => "clipboardImage".to_string(),
                AutomationSource::Unsupported(_) => "unsupported".to_string(),
            },
            steps: a
                .steps
                .iter()
                .filter(|s| s.enabled)
                .map(|s| s.kind_label().to_string())
                .collect(),
            enabled: a.enabled,
            external: a.external_invocation,
        })
        .collect();
    CliAutomationList { automations: list }
}

/// Resolves and runs an automation synchronously for CLI/UI/deep-link execution.
pub fn execute_automation_sync(
    ctx: &Arc<AppContext>,
    display: &Arc<DisplayBackend>,
    recorder: &Arc<ScreenRecordingManager>,
    ref_str: &str,
    files: Vec<PathBuf>,
    invocation: AutomationInvocation,
) -> Result<CliAutomationRunResult, CliError> {
    let env = Arc::new(AppAutomationBridge::new(
        ctx.clone(),
        display.clone(),
        recorder.clone(),
        !invocation.is_external(),
    ));
    let runner = Arc::new(
        AutomationRunner::new(ctx.paths.clone(), env.clone())
            .with_origin_tracker(Arc::clone(&ctx.file_origins))
            .with_frontmost_app({
                let d = display.clone();
                move || {
                    if let Some(w) = d.active_window() {
                        AutomationAppSnapshot {
                            name: Some(w.app.name),
                            bundle_id: w.app.bundle_id,
                            window_title: w.title,
                        }
                    } else {
                        AutomationAppSnapshot::default()
                    }
                }
            }),
    );

    env.attach_runner(&runner);

    let launcher = AutomationLauncher::new(runner)
        .with_capture_starter(env)
        .with_url_scheme_enabled({
            let ctx = ctx.clone();
            move || ctx.prefs().general.url_scheme_enabled
        })
        .with_allows_code_steps({
            let ctx = ctx.clone();
            move || ctx.prefs().general.allow_code_steps
        })
        .with_read_clipboard_image({
            let ctx = ctx.clone();
            move || {
                let img = SystemClipboard::read_image_rgba()?;
                let dir = ctx.paths.automation_runs_dir();
                let _ = fs::create_dir_all(&dir);
                let p = dir.join(format!("clip-{}.png", Uuid::new_v4()));
                let dyn_img = DynamicImage::ImageRgba8(img);
                ImageEncoder::encode_to_file(
                    &dyn_img,
                    &p,
                    ImageFormatOption::Png,
                    0.95,
                    1.0,
                    false,
                )
                .ok()?;
                Some(p)
            }
        });

    // Work on a detached copy: holding the live store's read lock for the length of a run (or while
    // waiting for a capture) would block every writer, including the Settings UI on the main thread.
    let store = ctx
        .automations
        .read()
        .map_err(|_| CliError::new(CliErrorCode::Internal, "Automations store lock poisoned"))?
        .snapshot();
    let input = (!files.is_empty()).then(|| AutomationInput::new(files, false));
    let outcome = match launcher.launch_deferred(
        &store,
        AutomationRef::parse(ref_str),
        invocation,
        input.as_ref(),
    ) {
        AutomationLaunchStart::Ready(outcome) => outcome,
        AutomationLaunchStart::Pending(pending) => pending.wait(),
    };

    match outcome {
        AutomationLaunchOutcome::Finished(report) => Ok(CliAutomationRunResult {
            run_id: report.run_id.to_string(),
            automation_id: report.automation_id.to_string(),
            state: CliAutomationRunState::Finished,
            files: report
                .output_files
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            link: report.link,
            message: report.message,
            is_error: report.is_error,
            text: report.text,
        }),
        AutomationLaunchOutcome::Cancelled => Ok(CliAutomationRunResult {
            run_id: Uuid::new_v4().to_string(),
            automation_id: String::new(),
            state: CliAutomationRunState::Cancelled,
            files: Vec::new(),
            link: None,
            message: "Cancelled".to_string(),
            is_error: false,
            text: None,
        }),
        AutomationLaunchOutcome::Rejected(rej) => {
            use snapshotty_automations::AutomationLaunchRejection as R;
            let code = match rej {
                R::NotFound | R::FileMissing(_) => CliErrorCode::TargetNotFound,
                R::AmbiguousName(_)
                | R::NeedsFile
                | R::UnsupportedFile(_)
                | R::NoStepAcceptsFile(_)
                | R::InvalidChain => CliErrorCode::InvalidArguments,
                R::Disabled
                | R::UrlSchemeDisabled
                | R::CodeStepsDisabled
                | R::ExternalNotAllowed => CliErrorCode::Disabled,
                R::NeedsReview | R::ExternalCodeNotAllowed | R::EventCodeNotAllowed => {
                    CliErrorCode::NotAuthorized
                }
                R::CaptureInProgress => CliErrorCode::Busy,
                R::PermissionRequired => CliErrorCode::PermissionDenied,
                R::UnsupportedSource | R::ClipboardEmpty => CliErrorCode::Internal,
            };
            Err(CliError::new(code, rej.to_string()))
        }
    }
}

/// Runs an M7 automation event monitor thread (folder watch + clipboard change watch with
/// own-write loop prevention).
pub fn start_automation_event_monitors(
    ctx: Arc<AppContext>,
    display: Arc<DisplayBackend>,
    recorder: Arc<ScreenRecordingManager>,
) {
    std::thread::spawn(move || {
        let origin = Arc::clone(&ctx.file_origins);
        let dispatcher = Arc::new(AutomationEventDispatcher::new({
            let ctx = ctx.clone();
            let display = display.clone();
            let recorder = recorder.clone();
            move |auto_id, invocation, input| {
                let res = execute_automation_sync(
                    &ctx,
                    &display,
                    &recorder,
                    &auto_id.to_string(),
                    input.files,
                    invocation,
                );
                match res {
                    Ok(r) if r.state == CliAutomationRunState::Cancelled => {
                        AutomationLaunchOutcome::Cancelled
                    }
                    Ok(r) => AutomationLaunchOutcome::Finished(
                        snapshotty_automations::AutomationRunReport {
                            run_id: Uuid::parse_str(&r.run_id).unwrap_or_else(|_| Uuid::new_v4()),
                            automation_id: Uuid::parse_str(&r.automation_id).unwrap_or(auto_id),
                            files: Vec::new(),
                            link: r.link,
                            message: r.message,
                            is_error: r.is_error,
                            text: r.text,
                            output_files: r.files.into_iter().map(PathBuf::from).collect(),
                        },
                    ),
                    Err(_) => AutomationLaunchOutcome::Cancelled,
                }
            }
        }));
        let monitor = Arc::new(AutomationEventMonitor::new(dispatcher, origin));
        let mut active_watchers: HashMap<PathBuf, AutomationFolderWatcher> = HashMap::new();
        let mut last_clip_count = SystemClipboard::change_count();

        loop {
            std::thread::sleep(Duration::from_secs(2));
            let autos = {
                let Ok(store) = ctx.automations.read() else {
                    continue;
                };
                monitor.reconcile(&store)
            };

            // Reconcile watched directories
            let mut desired_dirs: HashSet<PathBuf> = HashSet::new();
            for auto in &autos {
                if let Some((Some(f_ref), _)) = auto.folder_watch()
                    && let Some(dir) = ctx.automation_folders.resolve(f_ref)
                    && dir.is_dir()
                {
                    desired_dirs.insert(dir);
                }
            }
            active_watchers.retain(|dir, _| desired_dirs.contains(dir));
            for dir in desired_dirs {
                if let std::collections::hash_map::Entry::Vacant(slot) = active_watchers.entry(dir)
                {
                    let dir_key = slot.key().clone();
                    let is_own_file: Arc<dyn Fn(&Path) -> bool + Send + Sync> = Arc::new({
                        let ctx = ctx.clone();
                        move |p: &Path| ctx.file_origins.was_written_by_snapshotty(p)
                    });
                    let w = AutomationFolderWatcher::new(
                        dir_key.clone(),
                        AutomationFolderWatcherTiming::default(),
                        Arc::new(Instant::now),
                        is_own_file,
                        {
                            let ctx = ctx.clone();
                            let monitor = monitor.clone();
                            move |files: Vec<PathBuf>| {
                                if let Ok(store) = ctx.automations.read() {
                                    monitor.handle_folder_files(
                                        &store,
                                        &ctx.automation_folders,
                                        &dir_key,
                                        &files,
                                    );
                                }
                            }
                        },
                    )
                    .with_on_folder_gone(|| {});
                    w.start();
                    slot.insert(w);
                }
            }

            // Poll external clipboard image changes when any automation subscribes to clipboard events.
            if autos.iter().any(|a| a.runs_on_clipboard_change()) {
                let count = SystemClipboard::change_count();
                if count != last_clip_count {
                    last_clip_count = count;
                    if let Some(img) = SystemClipboard::read_image_rgba() {
                        let tmp = ctx
                            .paths
                            .automation_runs_dir()
                            .join(format!("clip-watch-{}.png", Uuid::new_v4()));
                        let _ = fs::create_dir_all(tmp.parent().unwrap());
                        let dyn_img = DynamicImage::ImageRgba8(img);
                        if ImageEncoder::encode_to_file(
                            &dyn_img,
                            &tmp,
                            ImageFormatOption::Png,
                            0.95,
                            1.0,
                            false,
                        )
                        .is_ok()
                            && let Ok(store) = ctx.automations.read()
                        {
                            monitor.handle_clipboard_image(&store, &tmp, true);
                        }
                    }
                }
            }
        }
    });
}
