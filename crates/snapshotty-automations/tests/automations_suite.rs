use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use image::{DynamicImage, Rgba, RgbaImage};
use snapshotty_annotate::AnnotationSessionData;
use snapshotty_automations::*;
use snapshotty_cloud::CloudUploadResult;
use snapshotty_config::{AfterCaptureActions, AfterCaptureType, ModifierMask, ShortcutConfig};
use snapshotty_core::{Point, Rect, SnapshottyPaths};
use tempfile::TempDir;
use uuid::Uuid;

// =============================================================================
// Shared Test Helpers & Recording Fake Environment
// =============================================================================

fn make_test_paths(tmp: &TempDir) -> SnapshottyPaths {
    let base = tmp.path();
    let paths =
        SnapshottyPaths::from_roots(base.join("config"), base.join("data"), base.join("state"));
    fs::create_dir_all(&paths.config_dir).expect("config dir");
    fs::create_dir_all(&paths.data_dir).expect("data dir");
    fs::create_dir_all(&paths.state_dir).expect("state dir");
    fs::create_dir_all(paths.captures_dir()).expect("captures dir");
    fs::create_dir_all(paths.automation_runs_dir()).expect("automation runs dir");
    paths
}

fn new_blank(name: &str) -> Automation {
    Automation::new(
        name,
        AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        Vec::new(),
    )
}

fn sample_cloud_upload(url: &str, key: &str) -> CloudUploadResult {
    CloudUploadResult {
        key: key.to_string(),
        public_url: url.to_string(),
        delete_url: None,
        content_type: "image/png".to_string(),
        file_size: 1024,
    }
}

fn write_sample_png(path: &Path, width: u32, height: u32) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent dir");
    }
    let mut img = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 17) % 255) as u8;
            let g = ((y * 31) % 255) as u8;
            let b = (((x + y) * 13) % 255) as u8;
            img.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    DynamicImage::ImageRgba8(img)
        .save(path)
        .expect("write sample png");
}

fn write_sample_mp4(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent dir");
    }
    fs::write(path, b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom").expect("write mp4");
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecordedEffect {
    PrepareScreenshot(PathBuf),
    CopyImages(Vec<PathBuf>),
    CopyMedia(PathBuf),
    CopyText(String),
    ShowQuickAccess(PathBuf, AutomationFileKind),
    Pin(PathBuf),
    OpenAnnotate(PathBuf, bool),
    RecordHistory(PathBuf, AutomationFileKind),
    Notify {
        title: String,
        body: String,
        is_error: bool,
    },
}

struct RecordingEnvironment {
    effects: Mutex<Vec<RecordedEffect>>,
    pasteboard_seq: AtomicU64,
    upload_configured: AtomicBool,
    upload_result: Mutex<Result<CloudUploadResult, String>>,
    ocr_text: Mutex<Option<String>>,
    translated_text: Mutex<Option<String>>,
    secrets: Mutex<BTreeMap<String, String>>,
    http_response: Mutex<Result<AutomationHttpResponse, String>>,
    last_http_request: Mutex<Option<AutomationHttpRequest>>,
    redaction_regions: Mutex<Vec<AutomationRedactionRegion>>,
    folder_map: Mutex<BTreeMap<AutomationFolderRef, PathBuf>>,
    allows_code: AtomicBool,
    run_log: Arc<AutomationRunLog>,
    automations: Mutex<BTreeMap<Uuid, Automation>>,
    picker_selection: Mutex<Option<AutomationPickerChoiceValue>>,
    mid_run_external_clipboard_bump_on_upload: AtomicBool,
}

impl RecordingEnvironment {
    fn new(run_log: Arc<AutomationRunLog>) -> Self {
        Self {
            effects: Mutex::new(Vec::new()),
            pasteboard_seq: AtomicU64::new(10),
            upload_configured: AtomicBool::new(true),
            upload_result: Mutex::new(Ok(sample_cloud_upload(
                "https://cdn.snapshotty.example/shot.png",
                "shot.png",
            ))),
            ocr_text: Mutex::new(Some("Recognized text".to_string())),
            translated_text: Mutex::new(Some("Translated text".to_string())),
            secrets: Mutex::new(BTreeMap::new()),
            http_response: Mutex::new(Ok(AutomationHttpResponse {
                status_code: 200,
                body: br#"{"data":{"url":"https://hooks.snapshotty.example/ok"}}"#.to_vec(),
            })),
            last_http_request: Mutex::new(None),
            redaction_regions: Mutex::new(Vec::new()),
            folder_map: Mutex::new(BTreeMap::new()),
            allows_code: AtomicBool::new(false),
            run_log,
            automations: Mutex::new(BTreeMap::new()),
            picker_selection: Mutex::new(None),
            mid_run_external_clipboard_bump_on_upload: AtomicBool::new(false),
        }
    }

    fn take_effects(&self) -> Vec<RecordedEffect> {
        std::mem::take(&mut *self.effects.lock().unwrap())
    }
}

impl AutomationRunEnvironment for RecordingEnvironment {
    fn prepare_screenshot(&self, path: &Path) -> Option<AnnotationSessionData> {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::PrepareScreenshot(path.to_path_buf()));
        None
    }

    fn copy_images(&self, paths: &[PathBuf]) -> u64 {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::CopyImages(paths.to_vec()));
        self.pasteboard_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn copy_media(&self, path: &Path) -> u64 {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::CopyMedia(path.to_path_buf()));
        self.pasteboard_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn copy_text(&self, text: &str) -> u64 {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::CopyText(text.to_string()));
        self.pasteboard_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn pasteboard_change_count(&self) -> u64 {
        self.pasteboard_seq.load(Ordering::SeqCst)
    }

    fn is_upload_configured(&self, _destination: AutomationUploadDestination) -> bool {
        self.upload_configured.load(Ordering::SeqCst)
    }

    fn upload(
        &self,
        _path: &Path,
        _destination: AutomationUploadDestination,
    ) -> Result<CloudUploadResult, AutomationStepError> {
        if self
            .mid_run_external_clipboard_bump_on_upload
            .load(Ordering::SeqCst)
        {
            self.pasteboard_seq.fetch_add(1, Ordering::SeqCst);
        }
        match &*self.upload_result.lock().unwrap() {
            Ok(res) => Ok(res.clone()),
            Err(msg) => Err(AutomationStepError::Failed(msg.clone())),
        }
    }

    fn show_quick_access(
        &self,
        path: &Path,
        kind: AutomationFileKind,
        _session_data: Option<&AnnotationSessionData>,
    ) -> Option<Uuid> {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::ShowQuickAccess(path.to_path_buf(), kind));
        Some(Uuid::from_u128(0xABCD_0001))
    }

    fn open_annotate(
        &self,
        path: &Path,
        quick_access_item_id: Option<Uuid>,
        _session_data: Option<&AnnotationSessionData>,
    ) {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::OpenAnnotate(
                path.to_path_buf(),
                quick_access_item_id.is_some(),
            ));
    }

    fn pin(&self, path: &Path) -> bool {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::Pin(path.to_path_buf()));
        true
    }

    fn recognize_text(
        &self,
        _path: &Path,
        _config: &AutomationOcrConfig,
    ) -> Result<String, AutomationStepError> {
        self.ocr_text
            .lock()
            .unwrap()
            .clone()
            .ok_or(AutomationStepError::NoTextFound)
    }

    fn translate(
        &self,
        _text: &str,
        _target_language: Option<&str>,
    ) -> Result<String, AutomationStepError> {
        self.translated_text
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| AutomationStepError::TranslationUnavailable("unavailable".into()))
    }

    fn resolve_folder(
        &self,
        folder_ref: AutomationFolderRef,
    ) -> Result<PathBuf, AutomationStepError> {
        self.folder_map
            .lock()
            .unwrap()
            .get(&folder_ref)
            .cloned()
            .ok_or(AutomationStepError::FolderUnavailable)
    }

    fn secret_value(&self, name: &str) -> Option<String> {
        self.secrets.lock().unwrap().get(name).cloned()
    }

    fn allows_code_steps(&self) -> bool {
        self.allows_code.load(Ordering::SeqCst)
    }

    fn send_http(
        &self,
        request: &AutomationHttpRequest,
    ) -> Result<AutomationHttpResponse, AutomationStepError> {
        *self.last_http_request.lock().unwrap() = Some(request.clone());
        match &*self.http_response.lock().unwrap() {
            Ok(resp) => Ok(resp.clone()),
            Err(err) => Err(AutomationStepError::Failed(err.clone())),
        }
    }

    fn run_process(
        &self,
        request: &ProcessRequest,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<ProcessOutcome, AutomationStepError> {
        ProcessRunner::run(request, cancel_flag)
            .map_err(|e| AutomationStepError::Failed(e.to_string()))
    }

    fn automation(&self, id: Uuid) -> Option<Automation> {
        self.automations.lock().unwrap().get(&id).cloned()
    }

    fn pick(
        &self,
        _title: &str,
        _thumbnail: Option<&Path>,
        choices: &[AutomationPickerChoice],
    ) -> Option<AutomationPickerChoice> {
        let wanted = self.picker_selection.lock().unwrap().clone()?;
        choices.iter().find(|c| c.value == wanted).cloned()
    }

    fn detect_sensitive_regions(
        &self,
        _path: &Path,
        _config: &AutomationRedactConfig,
    ) -> Result<Vec<AutomationRedactionRegion>, AutomationStepError> {
        Ok(self.redaction_regions.lock().unwrap().clone())
    }

    fn record_history(&self, path: &Path, kind: AutomationFileKind) {
        self.effects
            .lock()
            .unwrap()
            .push(RecordedEffect::RecordHistory(path.to_path_buf(), kind));
    }

    fn notify(
        &self,
        title: &str,
        body: &str,
        is_error: bool,
        _context: Option<&AutomationNotificationContext>,
    ) {
        self.effects.lock().unwrap().push(RecordedEffect::Notify {
            title: title.to_string(),
            body: body.to_string(),
            is_error,
        });
    }

    fn record_run(&self, record: AutomationRunRecord) {
        self.run_log.append(record);
    }
}

// =============================================================================
// 1. After-Capture Matrix Parity (16 Combinations × Screenshot/Recording × Flags)
// =============================================================================

#[test]
fn after_capture_matrix_all_16_combinations_and_runtime_parity() {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let shot_path = paths.captures_dir().join("parity-shot.png");
    let rec_path = paths.captures_dir().join("parity-rec.mp4");
    write_sample_png(&shot_path, 64, 64);
    write_sample_mp4(&rec_path);

    let all_16 = PostCaptureActionHandler::all_16_matrix_combinations();
    assert_eq!(all_16.len(), 16);

    let run_log = Arc::new(AutomationRunLog::in_memory());
    let env = Arc::new(RecordingEnvironment::new(Arc::clone(&run_log)));
    let runner = Arc::new(AutomationRunner::new(
        paths,
        Arc::clone(&env) as Arc<dyn AutomationRunEnvironment>,
    ));

    for matrix in &all_16 {
        for capture_type in [AfterCaptureType::Screenshot, AfterCaptureType::Recording] {
            let default_auto = AutomationSystemDefault::make(capture_type, matrix, None);
            assert!(default_auto.is_system_default());
            assert!(!default_auto.is_customized_system_default());
            assert_eq!(
                default_auto.id,
                match capture_type {
                    AfterCaptureType::Screenshot => {
                        Uuid::parse_str("5A1D0000-0000-4000-8000-000000000001").unwrap()
                    }
                    AfterCaptureType::Recording => {
                        Uuid::parse_str("5A1D0000-0000-4000-8000-000000000002").unwrap()
                    }
                }
            );

            // Bidirectional simple projection check
            let projected = AutomationSystemDefault::project(&default_auto, capture_type)
                .expect("simple matrix default must project cleanly");
            let mut expected_matrix = matrix.clone();
            if capture_type == AfterCaptureType::Recording {
                expected_matrix.open_annotate = false;
            }
            assert_eq!(projected, expected_matrix);

            for pin_to_screen in [false, true] {
                for skip_quick_access in [false, true] {
                    // 1) Static parity check
                    let parity = PostCaptureActionHandler::check_parity(
                        &default_auto,
                        capture_type,
                        matrix,
                        pin_to_screen,
                        skip_quick_access,
                    );
                    assert!(
                        parity.matches,
                        "Parity mismatch for {capture_type:?} matrix={matrix:?} pin={pin_to_screen} skip_qa={skip_quick_access}: {parity:?}"
                    );

                    // 2) Live runtime execution parity: Legacy vs AutomationRunner::run_default
                    let target_file = match capture_type {
                        AfterCaptureType::Screenshot => &shot_path,
                        AfterCaptureType::Recording => &rec_path,
                    };
                    env.take_effects();
                    PostCaptureActionHandler::execute_legacy_actions(
                        capture_type,
                        matrix,
                        target_file,
                        pin_to_screen,
                        skip_quick_access,
                        env.as_ref(),
                    );
                    let legacy_side_effects = env.take_effects();

                    let run_res = runner
                        .run_default(
                            &default_auto,
                            capture_type,
                            std::slice::from_ref(target_file),
                            pin_to_screen,
                            skip_quick_access,
                            None,
                        )
                        .expect("default automation run should complete");
                    assert_eq!(run_res.outcome, AutomationRunOutcome::Succeeded);
                    let runner_side_effects = env.take_effects();

                    assert_eq!(
                        runner_side_effects, legacy_side_effects,
                        "Runtime side-effects diverged for {capture_type:?} matrix={matrix:?} pin={pin_to_screen} skip_qa={skip_quick_access}"
                    );
                }
            }
        }
    }

    // Standard matrix defaults run quietly and do not spam `automation-runs.json`
    assert!(run_log.records().is_empty());

    // Customizing a default automation disables exact `project()` while keeping `lenient_matrix()`
    // and `setting_matrix_cell()` working; if flagged `needs_review`, `run_default` falls back safely
    // to its lenient simple matrix form!
    let mut custom_default = AutomationSystemDefault::make(
        AfterCaptureType::Screenshot,
        &AfterCaptureActions {
            save: true,
            copy_file: true,
            quick_access: true,
            open_annotate: false,
        },
        None,
    );
    custom_default
        .steps
        .push(AutomationStep::new(AutomationStepAction::RunScript(
            AutomationRunScriptConfig {
                shell: AutomationScriptShell::Sh,
                script: "echo should_not_run_when_needs_review".into(),
                use_login_shell: false,
                output: AutomationScriptOutput::Ignore,
                timeout: 5.0,
            },
        )));
    custom_default.needs_review = true;
    assert!(
        AutomationSystemDefault::project(&custom_default, AfterCaptureType::Screenshot).is_none()
    );
    assert!(custom_default.is_customized_system_default());

    let toggled = AutomationSystemDefault::setting_matrix_cell(
        AfterCaptureAction::OpenAnnotate,
        true,
        &custom_default,
        AfterCaptureType::Screenshot,
    );
    assert!(
        AutomationSystemDefault::lenient_matrix(&toggled, AfterCaptureType::Screenshot)
            .open_annotate
    );

    env.take_effects();
    let fallback_res = runner
        .run_default(
            &custom_default,
            AfterCaptureType::Screenshot,
            std::slice::from_ref(&shot_path),
            false,
            false,
            None,
        )
        .unwrap();
    assert_eq!(fallback_res.outcome, AutomationRunOutcome::Succeeded);
    let effects = env.take_effects();
    assert!(effects.contains(&RecordedEffect::CopyImages(vec![shot_path.clone()])));
    assert!(effects.contains(&RecordedEffect::ShowQuickAccess(
        shot_path.clone(),
        AutomationFileKind::Image
    )));
}

// =============================================================================
// 2. Models, Schema v2 Migration, All Triggers/Sources/Steps, Presets & Store
// =============================================================================

#[test]
fn models_schema_v2_migration_presets_personas_and_store_caps() {
    let step_url_id = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
    let step_md_id = Uuid::parse_str("66666666-7777-4888-8999-aaaaaaaaaaaa").unwrap();
    let legacy = Automation {
        id: Uuid::new_v4(),
        name: "Legacy Upload".into(),
        symbol: None,
        preset_id: None,
        enabled: true,
        triggers: vec![AutomationTrigger::MenuBar],
        source: AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        steps: vec![
            AutomationStep::with_id(
                step_url_id,
                AutomationStepAction::UploadAndCopyLink(AutomationLinkFormat::Url),
            ),
            AutomationStep::with_id(
                step_md_id,
                AutomationStepAction::UploadAndCopyLink(AutomationLinkFormat::Markdown),
            ),
        ],
        external_invocation: false,
        allow_external_code: false,
        needs_review: false,
        schema_version: 1,
        canvas: None,
    };

    let migrated_once = legacy.migrated();
    let migrated_twice = migrated_once.migrated();
    assert_eq!(
        migrated_once, migrated_twice,
        "migration must be deterministic and idempotent"
    );
    assert_eq!(
        migrated_once.schema_version,
        Automation::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(migrated_once.steps.len(), 4);
    assert_eq!(migrated_once.steps[0].id, step_url_id);
    assert_eq!(
        migrated_once.steps[0]
            .action()
            .map(AutomationStepAction::kind),
        Some(AutomationStepKind::Upload)
    );
    assert_eq!(
        migrated_once.steps[1].action(),
        Some(&AutomationStepAction::CopyLink(
            AutomationLinkTemplate::new(AutomationLinkStyle::Url, "")
        ))
    );
    assert_eq!(
        migrated_once.steps[3].action(),
        Some(&AutomationStepAction::CopyLink(
            AutomationLinkTemplate::new(AutomationLinkStyle::Markdown, "")
        ))
    );

    // Forward-compatible `.Unsupported(serde_json::Value)` decoding & round-trip
    let future_json = serde_json::json!({
        "id": Uuid::new_v4(),
        "name": "Future Workflow",
        "enabled": true,
        "schemaVersion": 99,
        "triggers": [
            { "type": "menuBar" },
            { "type": "neuralImpulse", "sensitivity": 0.9 }
        ],
        "source": { "type": "hologramCapture", "dpi": 600 },
        "steps": [
            {
                "id": Uuid::new_v4(),
                "enabled": true,
                "kind": "quantumCompress",
                "ratio": 42
            }
        ],
        "externalInvocation": false,
        "allowExternalCode": false,
        "needsReview": false
    });
    let decoded_future: Automation =
        serde_json::from_value(future_json).expect("forward-compatible decode");
    assert_eq!(decoded_future.schema_version, 99);
    assert!(decoded_future.has_unsupported_source());
    assert!(matches!(
        decoded_future.triggers[1],
        AutomationTrigger::Unsupported(_)
    ));
    assert!(matches!(
        decoded_future.steps[0].content,
        AutomationStepContent::Unsupported(_)
    ));
    let reencoded = serde_json::to_value(&decoded_future).unwrap();
    assert_eq!(reencoded["triggers"][1]["type"], "neuralImpulse");
    assert_eq!(reencoded["source"]["type"], "hologramCapture");
    assert_eq!(reencoded["steps"][0]["kind"], "quantumCompress");

    // Verify all 29 v2 step kinds + 1 legacy UploadAndCopyLink (30 total) + RunDesktopAction alias
    assert_eq!(AutomationStepKind::ALL.len(), 30);
    assert_eq!(
        AutomationStepKind::RunDesktopAction,
        AutomationStepKind::RunShortcut
    );
    assert_eq!(
        AutomationStepKind::from_raw("runDesktopAction"),
        Some(AutomationStepKind::RunShortcut)
    );
    for kind in AutomationStepKind::ALL {
        let act = kind.default_action();
        assert_eq!(act.kind(), kind);
    }

    // Verify all 9 triggers round-trip via JSON
    let all_9_triggers = vec![
        AutomationTrigger::Hotkey(ShortcutConfig {
            key: "1".into(),
            modifiers: ModifierMask::CONTROL | ModifierMask::SHIFT,
        }),
        AutomationTrigger::MenuBar,
        AutomationTrigger::QuickAccessAction,
        AutomationTrigger::HistoryAction,
        AutomationTrigger::FileManagerQuickAction,
        AutomationTrigger::CaptureToolbar,
        AutomationTrigger::CaptureSaved {
            kinds: BTreeSet::from([
                AutomationCaptureEventKind::Screenshot,
                AutomationCaptureEventKind::Recording,
            ]),
        },
        AutomationTrigger::ClipboardChange,
        AutomationTrigger::FolderWatch {
            folder_id: Some(AutomationFolderRef::Bookmark(Uuid::new_v4())),
            folder_path: Some("~/Downloads".into()),
        },
    ];
    let trig_json = serde_json::to_string(&all_9_triggers).unwrap();
    let trig_back: Vec<AutomationTrigger> = serde_json::from_str(&trig_json).unwrap();
    assert_eq!(trig_back, all_9_triggers);

    // Verify seeding all 8 user presets + Gallery personas + ShareMenu wiring + 20-cap + resolve()
    let mut store = AutomationStore::in_memory(true, None);
    assert_eq!(store.automations().len(), 8);
    assert_eq!(store.system_automations().len(), 2);

    let persona_presets: BTreeSet<AutomationPreset> = AutomationRecipePersona::ALL
        .into_iter()
        .flat_map(AutomationRecipePersona::presets)
        .collect();
    assert_eq!(persona_presets.len(), 8);

    let docs_shot = store
        .resolve("  docs shot ")
        .expect("case-insensitive resolve");
    assert!(!docs_shot.enabled);
    let design_router = store
        .resolve("DESIGN ROUTER")
        .expect("resolve design router");
    assert!(!design_router.enabled);

    let share_menu = store.resolve("Share Menu").expect("resolve Share Menu");
    let Some(AutomationStepAction::Ask(ask_cfg)) = share_menu.steps[0].action() else {
        panic!("Share Menu first step must be Ask");
    };
    assert_eq!(
        ask_cfg.choices.len(),
        3,
        "Share Menu resolves Quick Copy, Cloud Share, Docs Shot"
    );

    while store.automations().len() < AutomationStore::MAX_AUTOMATIONS {
        let mut a = new_blank("Extra");
        a.name = format!("Extra {}", store.automations().len());
        assert!(store.add(a));
    }
    assert!(!store.can_add());
    assert!(!store.add(new_blank("Twenty-First")));
    assert_eq!(store.automations().len(), 20);

    // AmbiguousName check
    let dup_a = store.automations()[0].id;
    let mut dup_b = store.automations()[1].clone();
    dup_b.name = store.automations()[0].name.clone();
    store.update(dup_b.clone());
    assert_eq!(
        store.resolve(&dup_b.name),
        Err(AutomationLaunchRejection::AmbiguousName(vec![
            dup_a, dup_b.id
        ]))
    );
    assert_eq!(store.resolve(&dup_a.to_string()).unwrap().id, dup_a);
}

// =============================================================================
// 3. Chain Validator (Branching, Cycles, Depth > 3, RedactAfterNetwork) & Gates
// =============================================================================

#[test]
fn chain_validator_branching_cycles_depth_and_launcher_gates() {
    let translate_step = AutomationStep::new(AutomationStepAction::Translate(
        AutomationTranslateConfig::default(),
    ));
    let translate_id = translate_step.id;
    let invalid_branch = Automation {
        id: Uuid::new_v4(),
        name: "Branch Missing OCR".into(),
        symbol: None,
        preset_id: None,
        enabled: true,
        triggers: vec![AutomationTrigger::MenuBar],
        source: AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        steps: vec![
            AutomationStep::new(AutomationStepAction::Condition(AutomationConditionConfig {
                match_mode: AutomationConditionMatch::All,
                predicates: vec![AutomationPredicate::CaptureMode(vec![
                    AutomationCaptureMode::Area,
                ])],
                otherwise: AutomationConditionOtherwise::Skip(1),
            })),
            AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
            translate_step,
        ],
        external_invocation: false,
        allow_external_code: false,
        needs_review: false,
        schema_version: 2,
        canvas: None,
    };
    let branch_issues = AutomationChainValidator::validate(&invalid_branch);
    assert!(branch_issues.contains(&AutomationChainIssue {
        step_id: translate_id,
        reason: AutomationChainIssueReason::Needs(BTreeSet::from([AutomationPayloadKind::Text])),
    }));

    let valid_branch = Automation {
        id: Uuid::new_v4(),
        name: "Valid Guarded Branch".into(),
        symbol: None,
        preset_id: None,
        enabled: true,
        triggers: vec![AutomationTrigger::MenuBar],
        source: AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        steps: vec![
            AutomationStep::new(AutomationStepAction::Condition(AutomationConditionConfig {
                match_mode: AutomationConditionMatch::All,
                predicates: vec![AutomationPredicate::CaptureMode(vec![
                    AutomationCaptureMode::Area,
                ])],
                otherwise: AutomationConditionOtherwise::Skip(3),
            })),
            AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
            AutomationStep::new(AutomationStepAction::Translate(
                AutomationTranslateConfig::default(),
            )),
            AutomationStep::new(AutomationStepAction::Stop),
            AutomationStep::new(AutomationStepAction::CopyImage),
        ],
        external_invocation: false,
        allow_external_code: false,
        needs_review: false,
        schema_version: 2,
        canvas: None,
    };
    assert!(AutomationChainValidator::validate(&valid_branch).is_empty());

    // Cycle detection (`A -> B -> A`) and depth > 3 (`Root -> A -> B -> C` ok, `Root -> A -> B -> C -> D` Recursion)
    let make_call = |id: Uuid, name: &str, target: Option<Uuid>| Automation {
        id,
        name: name.into(),
        symbol: None,
        preset_id: None,
        enabled: true,
        triggers: vec![AutomationTrigger::MenuBar],
        source: AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        steps: match target {
            Some(tid) => vec![AutomationStep::new(AutomationStepAction::RunAutomation(
                AutomationRunAutomationConfig {
                    automation_id: Some(tid),
                },
            ))],
            None => vec![AutomationStep::new(AutomationStepAction::CopyImage)],
        },
        external_invocation: false,
        allow_external_code: false,
        needs_review: false,
        schema_version: 2,
        canvas: None,
    };

    let cyc_a_id = Uuid::new_v4();
    let cyc_b_id = Uuid::new_v4();
    let cyc_a = make_call(cyc_a_id, "CycA", Some(cyc_b_id));
    let cyc_b = make_call(cyc_b_id, "CycB", Some(cyc_a_id));
    let cyc_map = BTreeMap::from([(cyc_a_id, cyc_a.clone()), (cyc_b_id, cyc_b)]);
    let cyc_issues =
        AutomationChainValidator::validate_with_lookup(&cyc_a, |id| cyc_map.get(&id).cloned());
    assert_eq!(cyc_issues.len(), 1);
    assert_eq!(cyc_issues[0].reason, AutomationChainIssueReason::Recursion);

    let id_root = Uuid::new_v4();
    let id_1 = Uuid::new_v4();
    let id_2 = Uuid::new_v4();
    let id_3 = Uuid::new_v4();
    let id_4 = Uuid::new_v4();
    let depth3_map = BTreeMap::from([
        (id_root, make_call(id_root, "Root", Some(id_1))),
        (id_1, make_call(id_1, "D1", Some(id_2))),
        (id_2, make_call(id_2, "D2", Some(id_3))),
        (id_3, make_call(id_3, "Depth3Leaf", None)),
    ]);
    assert!(
        AutomationChainValidator::validate_with_lookup(depth3_map.get(&id_root).unwrap(), |id| {
            depth3_map.get(&id).cloned()
        })
        .is_empty(),
        "depth 3 (Root -> D1 -> D2 -> D3) must be permitted"
    );

    let depth4_map = BTreeMap::from([
        (id_root, make_call(id_root, "Root", Some(id_1))),
        (id_1, make_call(id_1, "D1", Some(id_2))),
        (id_2, make_call(id_2, "D2", Some(id_3))),
        (id_3, make_call(id_3, "D3", Some(id_4))),
        (id_4, make_call(id_4, "D4", None)),
    ]);
    let depth4_issues =
        AutomationChainValidator::validate_with_lookup(depth4_map.get(&id_root).unwrap(), |id| {
            depth4_map.get(&id).cloned()
        });
    assert_eq!(depth4_issues.len(), 1);
    assert_eq!(
        depth4_issues[0].reason,
        AutomationChainIssueReason::Recursion,
        "depth 4 (Root -> D1 -> D2 -> D3 -> D4) must trigger Recursion"
    );

    // Non-blocking `.RedactAfterNetwork` warning
    let redact_step = AutomationStep::new(AutomationStepAction::Redact(
        AutomationRedactConfig::default(),
    ));
    let redact_id = redact_step.id;
    let upload_then_redact = Automation {
        id: Uuid::new_v4(),
        name: "Late Redact".into(),
        symbol: None,
        preset_id: None,
        enabled: true,
        triggers: vec![AutomationTrigger::MenuBar],
        source: AutomationSource::capture_mode(AutomationCaptureMode::Area, false),
        steps: vec![
            AutomationStep::new(AutomationStepAction::Upload(
                AutomationUploadConfig::default(),
            )),
            redact_step,
        ],
        external_invocation: false,
        allow_external_code: false,
        needs_review: false,
        schema_version: 2,
        canvas: None,
    };
    let redact_issues = AutomationChainValidator::validate(&upload_then_redact);
    assert_eq!(
        redact_issues,
        vec![AutomationChainIssue {
            step_id: redact_id,
            reason: AutomationChainIssueReason::RedactAfterNetwork,
        }]
    );
    assert!(redact_issues[0].is_warning());
    assert!(!redact_issues[0].blocks_run());

    let translate_then_redact = Automation {
        steps: vec![
            AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
            AutomationStep::new(AutomationStepAction::Translate(
                AutomationTranslateConfig::default(),
            )),
            AutomationStep::new(AutomationStepAction::Redact(
                AutomationRedactConfig::default(),
            )),
        ],
        ..upload_then_redact
    };
    assert!(AutomationChainValidator::validate(&translate_then_redact).is_empty());

    // Launcher exact gate precedence + effective trust propagation across RunAutomation
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let run_log = Arc::new(AutomationRunLog::in_memory());
    let env = Arc::new(RecordingEnvironment::new(run_log));
    let runner = Arc::new(AutomationRunner::new(paths, env));

    let mut store = AutomationStore::in_memory(false, None);
    let code_child_id = Uuid::new_v4();
    let mut code_child = new_blank("Code Child");
    code_child.id = code_child_id;
    code_child.steps = vec![AutomationStep::new(AutomationStepAction::RunScript(
        AutomationRunScriptConfig {
            shell: AutomationScriptShell::Sh,
            script: "echo hi".into(),
            use_login_shell: false,
            output: AutomationScriptOutput::Ignore,
            timeout: 5.0,
        },
    ))];
    store.add(code_child);

    let mut caller = new_blank("Parent Caller");
    caller.source = AutomationSource::Input;
    caller.steps = vec![AutomationStep::new(AutomationStepAction::RunAutomation(
        AutomationRunAutomationConfig {
            automation_id: Some(code_child_id),
        },
    ))];
    store.add(caller.clone());

    assert_eq!(
        caller.effective_max_trust(|id| store.automation(id)),
        AutomationTrustTier::Code
    );

    let launcher_no_code = AutomationLauncher::new(Arc::clone(&runner))
        .with_url_scheme_enabled(|| false)
        .with_allows_code_steps(|| false);

    let mut probe = caller;
    probe.enabled = false;
    probe.needs_review = true;
    assert_eq!(
        launcher_no_code.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::Disabled)
    );
    probe.enabled = true;
    assert_eq!(
        launcher_no_code.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::NeedsReview)
    );
    probe.needs_review = false;
    assert_eq!(
        launcher_no_code.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::ExternalNotAllowed)
    );
    probe.external_invocation = true;
    assert_eq!(
        launcher_no_code.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::UrlSchemeDisabled)
    );

    let launcher_url_on = AutomationLauncher::new(Arc::clone(&runner))
        .with_url_scheme_enabled(|| true)
        .with_allows_code_steps(|| false);
    assert_eq!(
        launcher_url_on.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::CodeStepsDisabled)
    );

    let launcher_code_on = AutomationLauncher::new(rows_runner(&runner))
        .with_url_scheme_enabled(|| true)
        .with_allows_code_steps(|| true);
    assert_eq!(
        launcher_code_on.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::ExternalCodeNotAllowed)
    );
    assert_eq!(
        launcher_code_on.gate(&store, &probe, AutomationInvocation::FolderWatch, None),
        Some(AutomationLaunchRejection::EventCodeNotAllowed)
    );
    assert_eq!(
        launcher_code_on.gate(&store, &probe, AutomationInvocation::ClipboardChange, None),
        Some(AutomationLaunchRejection::EventCodeNotAllowed)
    );
    probe.allow_external_code = true;
    assert_eq!(
        launcher_code_on.gate(&store, &probe, AutomationInvocation::UrlScheme, None),
        Some(AutomationLaunchRejection::NeedsFile)
    );
}

fn rows_runner(r: &Arc<AutomationRunner>) -> Arc<AutomationRunner> {
    Arc::clone(r)
}

// =============================================================================
// 4. Real `/bin/sh` Script Step Zero-Interpolation Security & Process Timeout
// =============================================================================

#[test]
fn run_script_real_sh_zero_interpolation_security_and_process_group_timeout() {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);

    let hostile_dir = tmp.path().join("hostile");
    let hostile_file = hostile_dir.join("file'; touch pwned; '.png");
    write_sample_png(&hostile_file, 32, 32);

    let run_log = Arc::new(AutomationRunLog::with_file(paths.automation_runs_log()));
    let env = Arc::new(RecordingEnvironment::new(Arc::clone(&run_log)));
    env.allows_code.store(true, Ordering::SeqCst);
    let runner =
        AutomationRunner::new(paths, Arc::clone(&env) as Arc<dyn AutomationRunEnvironment>);

    let mut script_auto = new_blank("Safe Shell Echo");
    script_auto.source = AutomationSource::Input;
    script_auto.steps = vec![
        AutomationStep::new(AutomationStepAction::RunScript(AutomationRunScriptConfig {
            shell: AutomationScriptShell::Sh,
            script:
                r#"printf 'ENV=%s|ARG=%s|AUTO=%s' "$SNAPSHOTTY_FILE" "$1" "$SNAPSHOTTY_AUTOMATION""#
                    .to_string(),
            use_login_shell: false,
            output: AutomationScriptOutput::Text,
            timeout: 5.0,
        })),
        AutomationStep::new(AutomationStepAction::CopyText(
            AutomationTextTemplate::default(),
        )),
    ];

    let input = AutomationInput::new(vec![hostile_file], true);
    let result = runner
        .run_input(&script_auto, &input, AutomationInvocation::History)
        .expect("script automation run");

    assert_eq!(result.outcome, AutomationRunOutcome::Succeeded);
    assert!(
        !hostile_dir.join("pwned").exists() && !tmp.path().join("pwned").exists(),
        "Shell injection MUST NOT occur!"
    );
    let text = result
        .state
        .payload
        .text
        .as_deref()
        .expect("stdout captured into {text}");
    assert!(
        text.contains("file'; touch pwned; '.png"),
        "Exact literal hostile filename must arrive via SNAPSHOTTY_FILE and $1, got: {text}"
    );
    assert!(text.contains("|AUTO=Safe Shell Echo"));

    let mut timeout_auto = new_blank("Timeout Check");
    timeout_auto.source = AutomationSource::Input;
    timeout_auto.steps = vec![AutomationStep::new(AutomationStepAction::RunScript(
        AutomationRunScriptConfig {
            shell: AutomationScriptShell::Sh,
            script: "sleep 10".to_string(),
            use_login_shell: false,
            output: AutomationScriptOutput::Ignore,
            timeout: 0.2,
        },
    ))];

    let start = Instant::now();
    let timed_out = runner
        .run_input(&timeout_auto, &input, AutomationInvocation::History)
        .expect("timeout run");
    let elapsed = start.elapsed();
    assert_eq!(timed_out.outcome, AutomationRunOutcome::Failed);
    assert!(
        elapsed < Duration::from_secs(4),
        "Process-group timeout should terminate promptly, took {elapsed:?}"
    );
    assert!(
        timed_out.steps[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .contains("timed out")
    );
}

// =============================================================================
// 5. `{secret:NAME}` Single-Pass Non-Recursion & Log/Error Masking + 100-Ring
// =============================================================================

#[test]
fn variables_secret_single_pass_non_recursion_and_log_masking() {
    let secret_raw = "sk-live-ultra-secret-889900";

    // Single-pass non-recursion: OCR `{text}` containing `{secret:API_KEY}` MUST stay literal!
    let mut vars = AutomationVariables::default();
    vars.set("{text}", "OCR captured {secret:API_KEY} on screen");
    vars.set("{file.name}", "report.png");

    let (rendered, used_secrets) = vars
        .render_allowing_secrets(
            r#"{"auth":"Bearer {secret:API_KEY}","ocr":"{text}","file":"{file.name}"}"#,
            AutomationEscape::Json,
            Some(AutomationEscape::Json),
            |name| {
                if name == "API_KEY" {
                    Some(secret_raw.to_string())
                } else {
                    None
                }
            },
        )
        .expect("render allowing secrets");

    assert_eq!(used_secrets, vec![secret_raw.to_string()]);
    assert_eq!(
        rendered,
        format!(
            r#"{{"auth":"Bearer {secret_raw}","ocr":"OCR captured {{secret:API_KEY}} on screen","file":"report.png"}}"#
        )
    );

    assert_eq!(
        vars.render(
            "Header {secret:API_KEY} / {file.name}",
            AutomationEscape::None
        ),
        "Header {secret:API_KEY} / report.png"
    );

    // Webhook failure echoing secret masks it as `••••` across step error, notifications, and `automation-runs.json`!
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let shot = paths.captures_dir().join("secret-test.png");
    write_sample_png(&shot, 40, 40);

    let run_log = Arc::new(AutomationRunLog::with_file(paths.automation_runs_log()));
    let env = Arc::new(RecordingEnvironment::new(Arc::clone(&run_log)));
    env.secrets
        .lock()
        .unwrap()
        .insert("API_KEY".into(), secret_raw.into());
    env.ocr_text
        .lock()
        .unwrap()
        .replace("Image text with {secret:API_KEY} literal".into());
    *env.http_response.lock().unwrap() = Ok(AutomationHttpResponse {
        status_code: 401,
        body: format!("Unauthorized token {secret_raw} rejected").into_bytes(),
    });

    let runner = AutomationRunner::new(
        paths.clone(),
        Arc::clone(&env) as Arc<dyn AutomationRunEnvironment>,
    );

    let mut wh_auto = new_blank("Secret Webhook");
    wh_auto.source = AutomationSource::Input;
    wh_auto.steps = vec![
        AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
        AutomationStep::new(AutomationStepAction::Webhook(AutomationWebhookConfig {
            url: "https://api.snapshotty.example/ingest".into(),
            method: AutomationHttpMethod::Post,
            headers: vec![AutomationKeyValue::new(
                "Authorization",
                "Bearer {secret:API_KEY}",
            )],
            body_kind: AutomationWebhookBodyKind::Json,
            json_template: r#"{"ocr":"{text}"}"#.into(),
            fields: Vec::new(),
            file_field: "file".into(),
            response_link_path: None,
            response_to_text: false,
            timeout: 10.0,
        })),
        AutomationStep::new(AutomationStepAction::Notify),
    ];

    let res = runner
        .run_input(
            &wh_auto,
            &AutomationInput::new(vec![shot], true),
            AutomationInvocation::History,
        )
        .expect("webhook run");
    assert_eq!(res.outcome, AutomationRunOutcome::Failed);

    let sent_req = env.last_http_request.lock().unwrap().clone().unwrap();
    assert!(
        sent_req
            .headers
            .contains(&("Authorization".into(), format!("Bearer {secret_raw}")))
    );
    let sent_body = String::from_utf8(sent_req.body.unwrap()).unwrap();
    assert_eq!(
        sent_body,
        r#"{"ocr":"Image text with {secret:API_KEY} literal"}"#
    );

    let err_msg = res.steps[1].error.as_deref().unwrap();
    assert!(err_msg.contains(AutomationSecretStore::MASK_TEXT));
    assert!(!err_msg.contains(secret_raw));

    for eff in env.take_effects() {
        if let RecordedEffect::Notify { body, .. } = eff {
            assert!(
                !body.contains(secret_raw),
                "Notification leaked secret: {body}"
            );
        }
    }

    let persisted_log = fs::read_to_string(paths.automation_runs_log()).unwrap();
    assert!(
        !persisted_log.contains(secret_raw),
        "automation-runs.json MUST NEVER contain raw secret!"
    );
    assert!(persisted_log.contains(AutomationSecretStore::MASK_TEXT));

    // Verify 100-item ring cap on `AutomationRunLog`
    for i in 0..105 {
        run_log.append(AutomationRunRecord::new(
            Uuid::new_v4(),
            wh_auto.id,
            format!("Run {i}"),
            "history".into(),
            Utc::now(),
            1,
            AutomationRunOutcome::Succeeded,
            Vec::new(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            Vec::new(),
        ));
    }
    assert_eq!(run_log.records().len(), 100);
    assert_eq!(run_log.records()[0].automation_name, "Run 104");
}

// =============================================================================
// 6. Runner Working Copy Isolation, Upload Fallback & Pasteboard Guard
// =============================================================================

#[test]
fn runner_working_copy_isolation_upload_fallback_and_pasteboard_guard() {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let original = paths.captures_dir().join("master-shot.png");
    write_sample_png(&original, 200, 100);
    let original_bytes = fs::read(&original).unwrap();

    let export_dir = tmp.path().join("ExportOut");
    fs::create_dir_all(&export_dir).unwrap();

    let run_log = Arc::new(AutomationRunLog::in_memory());
    let env = Arc::new(RecordingEnvironment::new(run_log));
    env.folder_map
        .lock()
        .unwrap()
        .insert(AutomationFolderRef::ExportDirectory, export_dir.clone());
    env.redaction_regions
        .lock()
        .unwrap()
        .push(AutomationRedactionRegion {
            category: AutomationRedactCategory::Emails,
            rect: Rect::new(10.0, 10.0, 40.0, 20.0),
        });

    let runner = AutomationRunner::new(
        paths.clone(),
        Arc::clone(&env) as Arc<dyn AutomationRunEnvironment>,
    );

    let mut transform_auto = new_blank("Transform Isolated");
    transform_auto.source = AutomationSource::Input;
    transform_auto.steps = vec![
        AutomationStep::new(AutomationStepAction::Redact(AutomationRedactConfig {
            categories: vec![AutomationRedactCategory::Emails],
            style: AutomationRedactStyle::Pixelate,
        })),
        AutomationStep::new(AutomationStepAction::Resize(
            AutomationResizeConfig::max_dimension(80),
        )),
        AutomationStep::new(AutomationStepAction::StripMetadata),
        AutomationStep::new(AutomationStepAction::SaveToFolder(
            AutomationSaveToFolderConfig {
                folder: Some(AutomationFolderRef::ExportDirectory),
                folder_path: None,
                name_template: "cleaned-output".into(),
                conflict: AutomationConflictPolicy::Uniquify,
            },
        )),
    ];

    let res = runner
        .run_input(
            &transform_auto,
            &AutomationInput::new(vec![original.clone()], true),
            AutomationInvocation::History,
        )
        .unwrap();
    assert_eq!(res.outcome, AutomationRunOutcome::Succeeded);
    assert_eq!(
        fs::read(&original).unwrap(),
        original_bytes,
        "Original capture file MUST NEVER be mutated by transform/redact steps!"
    );
    let saved_out = export_dir.join("cleaned-output.png");
    assert!(saved_out.exists());
    let saved_dims = image::image_dimensions(&saved_out).unwrap();
    assert_eq!(saved_dims, (80, 40));
    let work_dir = paths
        .automation_runs_dir()
        .join(res.state.run_id.to_string());
    assert!(
        !work_dir.exists(),
        "Unretained working directory must be cleaned up after run"
    );

    // Upload failure fallback copies image to clipboard + shows Quick Access card
    env.take_effects();
    *env.upload_result.lock().unwrap() = Err("S3 503 SlowDown".into());
    let mut upload_auto = new_blank("Cloud Fallback");
    upload_auto.source = AutomationSource::Input;
    upload_auto.steps = vec![
        AutomationStep::new(AutomationStepAction::Upload(
            AutomationUploadConfig::default(),
        )),
        AutomationStep::new(AutomationStepAction::CopyLink(AutomationLinkTemplate::new(
            AutomationLinkStyle::Url,
            "",
        ))),
        AutomationStep::new(AutomationStepAction::Notify),
    ];
    let up_res = runner
        .run_input(
            &upload_auto,
            &AutomationInput::new(vec![original.clone()], true),
            AutomationInvocation::QuickAccess,
        )
        .unwrap();
    assert_eq!(up_res.outcome, AutomationRunOutcome::Failed);
    let fallback_effects = env.take_effects();
    assert!(
        fallback_effects
            .iter()
            .any(|e| matches!(e, RecordedEffect::CopyImages(_))),
        "Upload failure must copy image to clipboard as fallback"
    );
    assert!(
        fallback_effects
            .iter()
            .any(|e| matches!(e, RecordedEffect::ShowQuickAccess(_, _))),
        "Upload failure must surface Quick Access card as fallback"
    );

    // Pasteboard change-count guard: CopyImage -> Upload (external clipboard write mid-flight) -> CopyLink skipped!
    *env.upload_result.lock().unwrap() = Ok(sample_cloud_upload(
        "https://cdn.snapshotty.example/new.png",
        "new.png",
    ));
    env.mid_run_external_clipboard_bump_on_upload
        .store(true, Ordering::SeqCst);
    env.take_effects();

    let mut pb_guard_auto = new_blank("Pasteboard Guard");
    pb_guard_auto.source = AutomationSource::Input;
    pb_guard_auto.steps = vec![
        AutomationStep::new(AutomationStepAction::CopyImage),
        AutomationStep::new(AutomationStepAction::Upload(
            AutomationUploadConfig::default(),
        )),
        AutomationStep::new(AutomationStepAction::CopyLink(AutomationLinkTemplate::new(
            AutomationLinkStyle::Url,
            "",
        ))),
    ];
    let pb_res = runner
        .run_input(
            &pb_guard_auto,
            &AutomationInput::new(vec![original], true),
            AutomationInvocation::QuickAccess,
        )
        .unwrap();
    assert_eq!(pb_res.outcome, AutomationRunOutcome::Succeeded);
    assert_eq!(pb_res.steps[2].status, AutomationStepStatus::Succeeded);
    assert!(!pb_res.state.did_copy_link);
    assert_eq!(
        pb_res.state.last_delivery,
        Some(AutomationDelivery::LinkReady)
    );
    assert_eq!(pb_res.message, "Link ready");
    assert!(
        !env.take_effects()
            .iter()
            .any(|e| matches!(e, RecordedEffect::CopyText(_))),
        "CopyLink must not clobber user's external mid-run clipboard write!"
    );
}

// =============================================================================
// 7. `.snapshottyautomation` Recipe Export/Import, ID Remapping & `needs_review`
// =============================================================================

#[test]
fn recipe_export_import_needs_review_and_id_remapping() {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let folder_store = AutomationFolderAccessStore::new(&paths, tmp.path().join("Export"));
    let docs_dir = tmp.path().join("MyDocs");
    fs::create_dir_all(&docs_dir).unwrap();
    let bookmark_id = folder_store.register(&docs_dir);
    let folder_ref = AutomationFolderRef::Bookmark(bookmark_id);

    let target_old_id = Uuid::new_v4();
    let mut target_safe = new_blank("Local Target");
    target_safe.id = target_old_id;
    target_safe.preset_id = Some("quick-copy".into());
    target_safe.external_invocation = true;
    target_safe.allow_external_code = true;
    target_safe.triggers = vec![
        AutomationTrigger::MenuBar,
        AutomationTrigger::Hotkey(ShortcutConfig {
            key: "9".into(),
            modifiers: ModifierMask::CONTROL,
        }),
        AutomationTrigger::ClipboardChange,
    ];
    target_safe.steps = vec![
        AutomationStep::new(AutomationStepAction::CopyImage),
        AutomationStep::new(AutomationStepAction::SaveToFolder(
            AutomationSaveToFolderConfig {
                folder: Some(folder_ref),
                folder_path: None,
                name_template: "{datetime}".into(),
                conflict: AutomationConflictPolicy::Uniquify,
            },
        )),
    ];

    let caller_old_id = Uuid::new_v4();
    let mut caller_review = new_blank("Caller & Script");
    caller_review.id = caller_old_id;
    caller_review.steps = vec![
        AutomationStep::new(AutomationStepAction::RunAutomation(
            AutomationRunAutomationConfig {
                automation_id: Some(target_old_id),
            },
        )),
        AutomationStep::new(AutomationStepAction::Ask(AutomationAskConfig {
            prompt: "Next?".into(),
            choices: vec![
                AutomationAskChoice::Automation(target_old_id),
                AutomationAskChoice::StopRun,
            ],
        })),
    ];

    let mut webhook_auto = new_blank("Webhook Hook");
    webhook_auto.steps = vec![AutomationStep::new(AutomationStepAction::Webhook(
        AutomationWebhookConfig {
            url: "https://hooks.snapshotty.example/post".into(),
            ..AutomationWebhookConfig::default()
        },
    ))];

    let mut custom_up_auto = new_blank("Custom Uploader");
    custom_up_auto.steps = vec![AutomationStep::new(AutomationStepAction::Upload(
        AutomationUploadConfig {
            destination: AutomationUploadDestination::CustomUploader(Uuid::new_v4()),
        },
    ))];

    let mut script_auto = new_blank("Script Step");
    script_auto.steps = vec![AutomationStep::new(AutomationStepAction::RunScript(
        AutomationRunScriptConfig {
            shell: AutomationScriptShell::Bash,
            script: "echo ok".into(),
            use_login_shell: false,
            output: AutomationScriptOutput::Ignore,
            timeout: 5.0,
        },
    ))];

    let mut ai_auto = new_blank("AI Describe");
    ai_auto.steps = vec![AutomationStep::new(AutomationStepAction::AiAnnotate(
        AutomationAiAnnotateConfig::default(),
    ))];

    let sys_default = AutomationSystemDefault::make(
        AfterCaptureType::Screenshot,
        &AfterCaptureActions::default(),
        None,
    );

    let encoded = AutomationRecipeCodec::encode(
        &[
            target_safe,
            caller_review,
            webhook_auto,
            custom_up_auto,
            script_auto,
            ai_auto,
            sys_default,
        ],
        Some(&folder_store),
    )
    .expect("encode recipe");

    let raw_recipe_val: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(raw_recipe_val["format"], "snapshotty-automation");
    assert_eq!(raw_recipe_val["version"], 1);
    assert_eq!(raw_recipe_val["automations"].as_array().unwrap().len(), 6);

    let req = AutomationRecipeCodec::prepare_import_request(
        &encoded,
        AutomationImportOrigin::File("bundle.snapshottyautomation".into()),
    )
    .expect("prepare import request");
    assert_eq!(req.candidates.len(), 6);

    let imported_target = &req.candidates[0].automation;
    assert_ne!(imported_target.id, target_old_id, "must assign fresh UUID");
    assert_eq!(imported_target.preset_id, None, "preset_id stripped");
    assert!(imported_target.hotkey().is_none(), "hotkey stripped");
    assert!(
        !imported_target.has_event_triggers(),
        "event triggers stripped"
    );
    assert!(
        !imported_target.external_invocation,
        "external opt-in stripped"
    );
    assert!(
        !imported_target.allow_external_code,
        "external code opt-in stripped"
    );
    assert!(
        !imported_target.needs_review,
        "pure local CopyImage + SaveToFolder should NOT require review"
    );
    let Some(AutomationStepAction::SaveToFolder(stf)) = imported_target.steps[1].action() else {
        panic!("expected SaveToFolder");
    };
    assert_eq!(stf.folder, None, "machine bookmark UUID stripped");
    assert!(
        stf.folder_path.is_some(),
        "human-readable folder_path hint preserved across export"
    );

    let imported_caller = &req.candidates[1].automation;
    assert_ne!(imported_caller.id, caller_old_id);
    assert!(imported_caller.needs_review);
    assert_eq!(
        imported_caller.steps[0].action(),
        Some(&AutomationStepAction::RunAutomation(
            AutomationRunAutomationConfig {
                automation_id: Some(imported_target.id),
            }
        ))
    );
    assert_eq!(
        imported_caller.steps[1].action(),
        Some(&AutomationStepAction::Ask(AutomationAskConfig {
            prompt: "Next?".into(),
            choices: vec![
                AutomationAskChoice::Automation(imported_target.id),
                AutomationAskChoice::StopRun,
            ],
        }))
    );

    for (idx, candidate) in req.candidates.iter().enumerate().take(6).skip(2) {
        assert!(
            candidate.automation.needs_review,
            "Candidate {idx} ({}) must be flagged needs_review on import!",
            candidate.automation.name
        );
    }

    let url_req = AutomationRecipeCodec::prepare_import_request(
        &encoded,
        AutomationImportOrigin::Url("https://snapshotty.example/r.snapshottyautomation".into()),
    )
    .unwrap();
    assert!(url_req.candidates.iter().all(|c| !c.automation.enabled));
    assert_eq!(
        AutomationRecipeCodec::download_https(
            "http://snapshotty.example/insecure.snapshottyautomation"
        ),
        Err(AutomationRecipeError::InsecureUrl)
    );
}

// =============================================================================
// 8. Keyed TOML Round-Trip Including Nested `.predicates.<mm>` & Custom Default
// =============================================================================

#[test]
fn keyed_toml_roundtrip_with_nested_predicates_and_custom_system_default() {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let watch_box = tmp.path().join("watch-box");
    fs::create_dir_all(&watch_box).unwrap();
    let folder_store = AutomationFolderAccessStore::new(&paths, tmp.path().join("Export"));
    let watch_ref = AutomationFolderRef::Bookmark(folder_store.register(&watch_box));

    let auto_id = Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();
    let rich = Automation {
        id: auto_id,
        name: "All Predicates Router".into(),
        symbol: Some("arrow.triangle.branch".into()),
        preset_id: None,
        enabled: true,
        triggers: vec![
            AutomationTrigger::MenuBar,
            AutomationTrigger::CaptureToolbar,
            AutomationTrigger::CaptureSaved {
                kinds: BTreeSet::from([AutomationCaptureEventKind::Screenshot]),
            },
            AutomationTrigger::ClipboardChange,
            AutomationTrigger::FolderWatch {
                folder_id: Some(watch_ref),
                folder_path: folder_store.path(watch_ref),
            },
        ],
        source: AutomationSource::Capture {
            mode: AutomationCaptureMode::ActiveWindow,
            save_to_export_directory: true,
            recording_output: AutomationRecordingOutput::Video,
        },
        steps: vec![
            AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default())),
            AutomationStep::new(AutomationStepAction::Condition(AutomationConditionConfig {
                match_mode: AutomationConditionMatch::Any,
                predicates: vec![
                    AutomationPredicate::FrontmostApp {
                        bundle_ids: vec!["org.mozilla.firefox".into(), "com.figma.Desktop".into()],
                        negate: true,
                    },
                    AutomationPredicate::CaptureMode(vec![
                        AutomationCaptureMode::Area,
                        AutomationCaptureMode::ActiveWindow,
                    ]),
                    AutomationPredicate::Invocation(vec![
                        AutomationInvocation::MenuBar,
                        AutomationInvocation::Hotkey,
                    ]),
                    AutomationPredicate::FileKind(vec![
                        AutomationFileKind::Image,
                        AutomationFileKind::Gif,
                    ]),
                    AutomationPredicate::PixelSize {
                        dimension: AutomationDimension::Width,
                        comparison: AutomationComparison::GreaterThan,
                        value: 1280,
                    },
                    AutomationPredicate::FileSize {
                        comparison: AutomationComparison::LessThan,
                        bytes: 5_000_000,
                    },
                    AutomationPredicate::HasText {
                        contains: Some("CONFIDENTIAL".into()),
                    },
                ],
                otherwise: AutomationConditionOtherwise::Skip(1),
            })),
            AutomationStep::new(AutomationStepAction::Redact(
                AutomationRedactConfig::default(),
            )),
            AutomationStep::new(AutomationStepAction::CopyImage),
        ],
        external_invocation: true,
        allow_external_code: false,
        needs_review: false,
        schema_version: 2,
        canvas: None,
    };

    let mut custom_sys = AutomationSystemDefault::make(
        AfterCaptureType::Screenshot,
        &AfterCaptureActions::default(),
        None,
    );
    custom_sys
        .steps
        .insert(0, AutomationStep::new(AutomationStepAction::StripMetadata));
    assert!(custom_sys.is_customized_system_default());

    let toml_text =
        AutomationTomlCodec::encode(&[rich.clone(), custom_sys.clone()], Some(&folder_store));
    assert!(toml_text.contains(&format!("[automations.{auto_id}]")));
    assert!(toml_text.contains(&format!("[automations.{auto_id}.steps.02]")));
    assert!(toml_text.contains(&format!("[automations.{auto_id}.steps.02.predicates.01]")));
    assert!(toml_text.contains(&format!("[automations.{auto_id}.steps.02.predicates.07]")));

    let parsed_full = AutomationTomlCodec::decode(&toml_text, Some(&folder_store), None)
        .expect("decode full TOML");
    let decoded_list = parsed_full.automations.expect("automations present");
    assert_eq!(decoded_list.len(), 2);
    assert_eq!(decoded_list[0], rich.normalized());
    assert_eq!(decoded_list[1], custom_sys.normalized());

    // Hand-edited / pure-TOML round-trip (strip `data = ...` lines completely!)
    let pure_toml: String = toml_text
        .lines()
        .filter(|line| !line.starts_with("data = "))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed_pure = AutomationTomlCodec::decode(&pure_toml, Some(&folder_store), None)
        .expect("decode pure TOML tables");
    assert!(
        parsed_pure.warnings.is_empty(),
        "Pure TOML decode had unexpected warnings: {:?}",
        parsed_pure.warnings
    );
    let pure_list = parsed_pure.automations.unwrap();
    let Some(AutomationStepAction::Condition(cond_back)) = pure_list[0].steps[1].action() else {
        panic!("expected Condition step at index 1");
    };
    assert_eq!(cond_back.match_mode, AutomationConditionMatch::Any);
    assert_eq!(cond_back.otherwise, AutomationConditionOtherwise::Skip(1));
    assert_eq!(
        cond_back.predicates,
        rich.steps[1]
            .action()
            .and_then(|a| match a {
                AutomationStepAction::Condition(c) => Some(c.predicates.clone()),
                _ => None,
            })
            .unwrap()
    );
}

// =============================================================================
// 9. Canvas Graph (`skip(n)` Recomputation, Detached Chains & Tidy Layout)
// =============================================================================

#[test]
fn canvas_graph_skip_recomputation_detached_chains_and_tidy_layout() {
    let cond = AutomationStep::new(AutomationStepAction::Condition(AutomationConditionConfig {
        match_mode: AutomationConditionMatch::All,
        predicates: vec![AutomationPredicate::CaptureMode(vec![
            AutomationCaptureMode::Area,
        ])],
        otherwise: AutomationConditionOtherwise::Skip(2),
    }));
    let cond_id = cond.id;
    let s1 = AutomationStep::new(AutomationStepAction::Ocr(AutomationOcrConfig::default()));
    let s1_id = s1.id;
    let s2 = AutomationStep::new(AutomationStepAction::CopyText(
        AutomationTextTemplate::default(),
    ));
    let s2_id = s2.id;
    let tail = AutomationStep::new(AutomationStepAction::Notify);
    let tail_id = tail.id;

    let mut auto = new_blank("Canvas Skip Sync");
    auto.steps = vec![cond, s1, s2, tail];

    let mut graph = AutomationCanvasGraph::from_automation(&auto);
    assert_eq!(graph.chain(), vec![cond_id, s1_id, s2_id, tail_id]);

    assert!(!graph.can_connect(
        AutomationCanvasNodeId::Step(tail_id),
        AutomationCanvasNodeId::Step(cond_id)
    ));
    assert!(!graph.can_connect(
        AutomationCanvasNodeId::Trigger,
        AutomationCanvasNodeId::Step(cond_id)
    ));

    let read_skip = |g: &AutomationCanvasGraph| -> AutomationConditionOtherwise {
        match g.step(cond_id).unwrap().action().unwrap() {
            AutomationStepAction::Condition(c) => c.otherwise,
            _ => panic!("expected condition"),
        }
    };

    // 1) Insert a step INSIDE the skipped range (after `s1`) -> `Skip(2)` becomes `Skip(3)`!
    let inserted_mid = AutomationStep::new(AutomationStepAction::Translate(
        AutomationTranslateConfig::default(),
    ));
    let mid_id = inserted_mid.id;
    graph.insert(
        inserted_mid,
        Some(AutomationCanvasNodeId::Step(s1_id)),
        None,
    );
    assert_eq!(read_skip(&graph), AutomationConditionOtherwise::Skip(3));

    // 2) Insert a step AFTER the skipped range (after `tail`) -> `Skip(3)` stays `Skip(3)`!
    let after_tail = AutomationStep::new(AutomationStepAction::Reveal);
    let after_tail_id = after_tail.id;
    graph.insert(
        after_tail,
        Some(AutomationCanvasNodeId::Step(tail_id)),
        None,
    );
    assert_eq!(read_skip(&graph), AutomationConditionOtherwise::Skip(3));

    // 3) Remove `mid_id` inside the skipped range -> `Skip(3)` shrinks back to `Skip(2)`!
    graph.remove(mid_id);
    assert_eq!(read_skip(&graph), AutomationConditionOtherwise::Skip(2));

    // 4) Insert detached node (`after = None`), verify detached chain & `applied_to` round-trip
    let detached_step = AutomationStep::new(AutomationStepAction::Pin);
    let detached_id = detached_step.id;
    graph.insert(detached_step, None, Some(Point::new(500.0, 300.0)));
    assert!(graph.detached_ids().contains(&detached_id));

    // 5) Cut link right after `cond_id` -> skipped nodes become detached, `Skip(2)` clamps to min `Skip(1)`
    assert!(graph.cut_link(
        AutomationCanvasNodeId::Step(cond_id),
        AutomationCanvasNodeId::Step(s1_id)
    ));
    assert_eq!(read_skip(&graph), AutomationConditionOtherwise::Skip(1));
    assert_eq!(graph.chain(), vec![cond_id]);
    assert_eq!(graph.detached_chains().len(), 2);

    graph.tidy_up();
    let saved_auto = graph.applied_to(&auto);
    let reloaded_graph = AutomationCanvasGraph::from_automation(&saved_auto);
    assert_eq!(reloaded_graph.chain(), vec![cond_id]);
    assert!(reloaded_graph.detached_ids().contains(&after_tail_id));
    assert!(reloaded_graph.detached_ids().contains(&detached_id));
}

// =============================================================================
// 10. M7 Event Triggers: Origin Loop Guard, Folder Settle, Clipboard & Breaker
// =============================================================================

struct FakeClipboard {
    count: AtomicU64,
    mimes: Mutex<Vec<String>>,
    files: Mutex<Vec<PathBuf>>,
}

impl FakeClipboard {
    fn new() -> Self {
        Self {
            count: AtomicU64::new(1),
            mimes: Mutex::new(Vec::new()),
            files: Mutex::new(Vec::new()),
        }
    }
}

impl AutomationClipboardReading for FakeClipboard {
    fn change_count(&self) -> u64 {
        self.count.load(Ordering::SeqCst)
    }

    fn mime_types(&self) -> Vec<String> {
        self.mimes.lock().unwrap().clone()
    }

    fn file_paths(&self) -> Vec<PathBuf> {
        self.files.lock().unwrap().clone()
    }
}

#[test]
fn m7_event_triggers_origin_loop_guard_folder_settle_clipboard_and_circuit_breaker() {
    let tmp = TempDir::new().unwrap();

    // 10a) AutomationFileOriginTracker 10-min TTL + pre-write symlink resolution
    let now_clock = Arc::new(Mutex::new(Instant::now()));
    let c1 = Arc::clone(&now_clock);
    let tracker = Arc::new(AutomationFileOriginTracker::new(
        Duration::from_secs(600),
        Arc::new(move || *c1.lock().unwrap()),
    ));

    let real_watched = tmp.path().join("real-watched");
    fs::create_dir_all(&real_watched).unwrap();
    let symlink_watched = tmp.path().join("link-watched");
    std::os::unix::fs::symlink(&real_watched, &symlink_watched).unwrap();

    let via_link = symlink_watched.join("saved-by-snapshotty.png");
    let via_real = real_watched.join("saved-by-snapshotty.png");
    tracker.mark_written(std::slice::from_ref(&via_link));
    write_sample_png(&via_real, 16, 16);
    assert!(
        tracker.is_own_file(&via_real),
        "Pre-write mark through symlinked parent must match canonical real file!"
    );

    *now_clock.lock().unwrap() += Duration::from_secs(601);
    assert!(!tracker.is_own_file(&via_real));

    // 10b) AutomationFolderWatcher: baseline ignored, 0.6s file-size settle, own-file suppressed, delete+readd fires
    let watch_dir = tmp.path().join("dropzone");
    fs::create_dir_all(&watch_dir).unwrap();
    let baseline_file = watch_dir.join("existing.png");
    write_sample_png(&baseline_file, 16, 16);

    let fired_batches: Arc<Mutex<Vec<Vec<PathBuf>>>> = Arc::new(Mutex::new(Vec::new()));
    let fired_clone = Arc::clone(&fired_batches);
    let fw_clock = Arc::new(Mutex::new(Instant::now()));
    let fw_clock_read = Arc::clone(&fw_clock);
    let tracker_for_fw = Arc::clone(&tracker);

    let watcher = AutomationFolderWatcher::new(
        watch_dir.clone(),
        AutomationFolderWatcherTiming::default(),
        Arc::new(move || *fw_clock_read.lock().unwrap()),
        Arc::new(move |p| tracker_for_fw.is_own_file(p)),
        move |paths| fired_clone.lock().unwrap().push(paths),
    );

    watcher.scan_now();
    assert!(fired_batches.lock().unwrap().is_empty());

    let incoming = watch_dir.join("incoming.png");
    let own_drop = watch_dir.join("own.png");
    tracker.mark_written(std::slice::from_ref(&own_drop));
    fs::write(&incoming, b"part1").unwrap();
    write_sample_png(&own_drop, 16, 16);

    watcher.scan_now();
    assert!(fired_batches.lock().unwrap().is_empty());

    // Grow `incoming.png` at t=0.4s -> resets stability timer!
    *fw_clock.lock().unwrap() += Duration::from_millis(400);
    write_sample_png(&incoming, 24, 24);
    watcher.scan_now();
    assert!(
        fired_batches.lock().unwrap().is_empty(),
        "Growing file must not fire before 0.6s size stability!"
    );

    *fw_clock.lock().unwrap() += Duration::from_millis(500);
    watcher.scan_now();
    assert!(fired_batches.lock().unwrap().is_empty());

    // At +0.2s more (>= 0.6s stable), `incoming.png` fires while `own.png` was suppressed!
    *fw_clock.lock().unwrap() += Duration::from_millis(200);
    watcher.scan_now();
    assert_eq!(*fired_batches.lock().unwrap(), vec![vec![incoming.clone()]]);

    // Delete + re-add with same filename fires again!
    fs::remove_file(&incoming).unwrap();
    watcher.scan_now();
    write_sample_png(&incoming, 24, 24);
    watcher.scan_now();
    *fw_clock.lock().unwrap() += Duration::from_millis(650);
    watcher.scan_now();
    assert_eq!(fired_batches.lock().unwrap().len(), 2);

    // 10c) AutomationClipboardWatcher: skips own writes & concealed password-manager types, fires on external PNG
    let fake_clip = Arc::new(FakeClipboard::new());
    let clip_events = Arc::new(Mutex::new(Vec::new()));
    let clip_events_cb = Arc::clone(&clip_events);
    let clip_watcher = AutomationClipboardWatcher::new(
        Arc::clone(&fake_clip) as Arc<dyn AutomationClipboardReading>,
        Arc::new(|seq| seq == 2),
        Arc::new(|| false),
        Arc::new(|_| false),
        move |seq| clip_events_cb.lock().unwrap().push(seq),
    );

    fake_clip.count.store(2, Ordering::SeqCst);
    *fake_clip.mimes.lock().unwrap() = vec!["image/png".into()];
    assert!(!clip_watcher.poll());

    fake_clip.count.store(3, Ordering::SeqCst);
    *fake_clip.mimes.lock().unwrap() =
        vec!["image/png".into(), "org.nspasteboard.ConcealedType".into()];
    assert!(!clip_watcher.poll());

    fake_clip.count.store(4, Ordering::SeqCst);
    *fake_clip.mimes.lock().unwrap() = vec!["image/png".into()];
    assert!(clip_watcher.poll());
    assert_eq!(*clip_events.lock().unwrap(), vec![4]);

    // 10d) AutomationEventDispatcher: queue cap 20, concurrency cap 2, and >30 starts in 60s circuit breaker!
    let manual = AutomationEventDispatcher::new_manual();
    let a1 = Uuid::new_v4();
    let a2 = Uuid::new_v4();
    let a3 = Uuid::new_v4();

    let many_files: Vec<PathBuf> = (0..25)
        .map(|i| tmp.path().join(format!("f-{i}.png")))
        .collect();
    manual.enqueue(a1, AutomationInvocation::FolderWatch, &many_files, false);
    assert_eq!(manual.running_count(), 1);
    assert_eq!(
        manual.pending_count(a1),
        AutomationEventLimits::MAX_PENDING_PER_AUTOMATION - 1
    );

    // Enqueuing 5 more while `a1` is already running fills pending queue up to exact cap (20) and drops 4
    let more_files: Vec<PathBuf> = (25..30)
        .map(|i| tmp.path().join(format!("f-{i}.png")))
        .collect();
    manual.enqueue(a1, AutomationInvocation::FolderWatch, &more_files, false);
    assert_eq!(
        manual.pending_count(a1),
        AutomationEventLimits::MAX_PENDING_PER_AUTOMATION
    );

    manual.enqueue(
        a2,
        AutomationInvocation::FolderWatch,
        &[tmp.path().join("a2.png")],
        false,
    );
    manual.enqueue(
        a3,
        AutomationInvocation::FolderWatch,
        &[tmp.path().join("a3.png")],
        false,
    );
    assert_eq!(manual.running_count(), 2);
    assert_eq!(manual.pending_count(a3), 1);

    manual.complete_job(a2, AutomationLaunchOutcome::Cancelled);
    assert_eq!(manual.running_count(), 2);
    assert_eq!(manual.pending_count(a3), 0);

    let mut store = AutomationStore::in_memory(false, None);
    let burst_id = Uuid::new_v4();
    let mut burst_auto = new_blank("Burst Watcher");
    burst_auto.id = burst_id;
    burst_auto.source = AutomationSource::Input;
    burst_auto.triggers = vec![AutomationTrigger::FolderWatch {
        folder_id: None,
        folder_path: Some(watch_dir.to_string_lossy().into_owned()),
    }];
    burst_auto.steps = vec![AutomationStep::new(AutomationStepAction::CopyImage)];
    store.add(burst_auto.clone());

    let burst_clock = Arc::new(Mutex::new(Instant::now()));
    let bc_read = Arc::clone(&burst_clock);
    let run_counter = Arc::new(AtomicU64::new(0));
    let rc_clone = Arc::clone(&run_counter);
    let paused_notified = Arc::new(Mutex::new(Vec::new()));
    let pn_clone = Arc::clone(&paused_notified);

    let dispatcher = Arc::new(
        AutomationEventDispatcher::new(move |_id, _inv, _inp| {
            rc_clone.fetch_add(1, Ordering::SeqCst);
            AutomationLaunchOutcome::Cancelled
        })
        .with_clock(move || *bc_read.lock().unwrap())
        .with_on_burst_paused(move |id| pn_clone.lock().unwrap().push(id)),
    );
    let monitor = AutomationEventMonitor::new(Arc::clone(&dispatcher), Arc::clone(&tracker));

    for i in 0..35 {
        *burst_clock.lock().unwrap() += Duration::from_millis(100);
        dispatcher.enqueue(
            burst_id,
            AutomationInvocation::FolderWatch,
            &[tmp.path().join(format!("burst-{i}.png"))],
            false,
        );
    }
    assert_eq!(
        run_counter.load(Ordering::SeqCst),
        AutomationEventLimits::BURST_LIMIT as u64
    );
    assert!(dispatcher.is_paused(burst_id));
    assert_eq!(*paused_notified.lock().unwrap(), vec![burst_id]);

    monitor.record_burst_pause(&store, burst_id);
    assert!(monitor.reconcile(&store).is_empty());
    assert!(dispatcher.is_paused(burst_id));

    burst_auto.name = "Burst Watcher Edited".into();
    store.update(burst_auto);
    let active_after_edit = monitor.reconcile(&store);
    assert!(!dispatcher.is_paused(burst_id));
    assert_eq!(active_after_edit.len(), 1);
}

// =============================================================================
// Capture-sourced launches must never block the caller forever (audit F-038)
// =============================================================================

/// Capture starter that only remembers the routing it was given, like the app until the capture
/// flow reports back.
#[derive(Default)]
struct RoutingCapture {
    routing: Mutex<Option<PostCaptureRouting>>,
}

impl AutomationCaptureStarter for RoutingCapture {
    fn automation_capture_blocker(&self) -> Option<AutomationLaunchRejection> {
        None
    }

    fn start_automation_capture(&self, _spec: AutomationCaptureSpec, routing: PostCaptureRouting) {
        *self.routing.lock().unwrap() = Some(routing);
    }
}

fn capture_launch_fixture() -> (
    TempDir,
    Arc<AutomationRunner>,
    Arc<RoutingCapture>,
    AutomationStore,
    Uuid,
) {
    let tmp = TempDir::new().unwrap();
    let paths = make_test_paths(&tmp);
    let env = Arc::new(RecordingEnvironment::new(Arc::new(
        AutomationRunLog::in_memory(),
    )));
    let runner = Arc::new(AutomationRunner::new(paths, env));
    let starter = Arc::new(RoutingCapture::default());
    let mut store = AutomationStore::in_memory(false, None);
    let mut a = new_blank("Capture then notify");
    a.steps = vec![AutomationStep::new(AutomationStepAction::Notify)];
    a.triggers = vec![AutomationTrigger::MenuBar];
    let id = a.id;
    assert!(store.add(a));
    (tmp, runner, starter, store, id)
}

#[test]
fn capture_sourced_launch_is_deferred_and_completes_when_the_capture_finishes() {
    let (tmp, runner, starter, store, id) = capture_launch_fixture();
    let launcher = AutomationLauncher::new(Arc::clone(&runner))
        .with_capture_starter(Arc::clone(&starter) as Arc<dyn AutomationCaptureStarter>);

    let AutomationLaunchStart::Pending(pending) = launcher.launch_deferred(
        &store,
        AutomationRef::Id(id),
        AutomationInvocation::MenuBar,
        None,
    ) else {
        panic!("a capture-sourced automation must be pending");
    };
    // The caller regained control without waiting, so it can drop locks before waiting.
    let routing = starter
        .routing
        .lock()
        .unwrap()
        .expect("capture was started");
    assert_eq!(routing, pending.routing());

    let shot = tmp.path().join("shot.png");
    write_sample_png(&shot, 8, 8);
    let PostCaptureRouting::Automation { run_id } = routing else {
        panic!("expected automation routing");
    };
    let waiter = std::thread::spawn(move || pending.wait_timeout(Duration::from_secs(10)));
    assert!(runner.complete(run_id, &[shot]).is_some());
    assert!(matches!(
        waiter.join().unwrap(),
        AutomationLaunchOutcome::Finished(_)
    ));
}

#[test]
fn abandoning_or_timing_out_a_pending_capture_cancels_instead_of_hanging() {
    let (_tmp, runner, starter, store, id) = capture_launch_fixture();
    let launcher = AutomationLauncher::new(Arc::clone(&runner))
        .with_capture_starter(Arc::clone(&starter) as Arc<dyn AutomationCaptureStarter>);

    // Abandoned by the capture flow (user pressed Escape).
    let AutomationLaunchStart::Pending(pending) = launcher.launch_deferred(
        &store,
        AutomationRef::Id(id),
        AutomationInvocation::MenuBar,
        None,
    ) else {
        panic!("pending expected");
    };
    let routing = pending.routing();
    let waiter = std::thread::spawn(move || pending.wait_timeout(Duration::from_secs(10)));
    runner.abandon(routing);
    assert_eq!(waiter.join().unwrap(), AutomationLaunchOutcome::Cancelled);

    // Nobody ever reports back: the safety net gives up and frees the pending run.
    let AutomationLaunchStart::Pending(pending) = launcher.launch_deferred(
        &store,
        AutomationRef::Id(id),
        AutomationInvocation::MenuBar,
        None,
    ) else {
        panic!("pending expected");
    };
    let routing = pending.routing();
    assert!(runner.pending_automation(routing).is_some());
    let started = Instant::now();
    assert_eq!(
        pending.wait_timeout(Duration::from_millis(150)),
        AutomationLaunchOutcome::Cancelled
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        runner.pending_automation(routing).is_none(),
        "a timed-out run must not stay pending"
    );
}

#[test]
fn store_snapshot_is_detached_from_later_changes() {
    let mut store = AutomationStore::in_memory(false, None);
    let a = new_blank("Original");
    let id = a.id;
    assert!(store.add(a));
    let snapshot = store.snapshot();
    store.delete(id);
    assert!(store.automation(id).is_none());
    assert!(snapshot.automation(id).is_some());
    assert_eq!(snapshot.automations().len(), 1);
}
