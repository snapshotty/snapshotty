use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use snapshotty_annotate::AnnotationSessionData;
use snapshotty_cloud::{CloudLinkFormat, CloudShareService, CloudUploadResult, mime_type_for_path};
use snapshotty_config::{AfterCaptureActions, AfterCaptureType, ImageFormatOption};
use snapshotty_core::{
    CaptureKind, CaptureNamingContext, CaptureOutputNaming, Rect, SnapshottyPaths,
};
use snapshotty_media::{
    GifConverter, ImageEncoder, ImageEncoderSupport, ImageOptimizer, OcrContentType,
    OcrProviderConfig, OcrQrPayloadComposer, OcrService, QrCodeService, SensitiveCategory,
    SensitiveDataDetector, VisualRedactionDetector,
};
use thiserror::Error;
use uuid::Uuid;

use crate::canvas_and_events::AutomationFileOriginTracker;
use crate::models::{
    Automation, AutomationAiAnnotateConfig, AutomationAskChoice, AutomationCaptureMode,
    AutomationCaptureSpec, AutomationConditionConfig, AutomationConditionMatch,
    AutomationConditionOtherwise, AutomationConflictPolicy, AutomationDimension,
    AutomationFailurePolicy, AutomationFileKind, AutomationFolderRef, AutomationGifConfig,
    AutomationInvocation, AutomationLinkStyle, AutomationLinkTemplate, AutomationOcrConfig,
    AutomationPayloadKind, AutomationPredicate, AutomationRedactCategory, AutomationRedactConfig,
    AutomationRedactStyle, AutomationRef, AutomationResizeConfig, AutomationResizeMode,
    AutomationRunScriptConfig, AutomationScriptOutput, AutomationScriptShell,
    AutomationShareService, AutomationShortcutInput, AutomationShortcutOutput, AutomationSource,
    AutomationStep, AutomationStepAction, AutomationStepKind, AutomationSystemDefault,
    AutomationUploadConfig, AutomationUploadDestination, AutomationWebhookBodyKind,
    AutomationWebhookConfig, OptimizeSettings,
};
use crate::store_and_toml::{
    AutomationLaunchRejection, AutomationSecretStore, AutomationStore, atomic_write,
};
use crate::validator_and_trust::{
    AutomationChainValidator, AutomationControlLimits, AutomationWebhookPolicy, step_accepts,
};

// =============================================================================
// Variables & Template Rendering (Single-Pass Secret Non-Recursion)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationEscape {
    #[default]
    None,
    Markdown,
    Html,
    Json,
    Url,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationVariables {
    values: BTreeMap<String, String>,
}

impl AutomationVariables {
    pub const SECRET_PREFIX: &'static str = "{secret:";

    pub const PAYLOAD_TOKENS: [&'static str; 12] = [
        "{link}",
        "{text}",
        "{file.name}",
        "{file.basename}",
        "{file.ext}",
        "{file.path}",
        "{width}",
        "{height}",
        "{saved.path}",
        "{saved.relativePath}",
        "{saved.relativeURL}",
        "{automation}",
    ];

    pub const CONTEXT_TOKENS: [&'static str; 5] = [
        "{app.name}",
        "{app.bundleID}",
        "{window.title}",
        "{capture.mode}",
        "{invocation}",
    ];

    pub const NAMING_TOKENS: [&'static str; 6] = [
        "{date}",
        "{time}",
        "{datetime}",
        "{appName}",
        "{windowTitle}",
        "{timestamp}",
    ];

    #[allow(clippy::too_many_arguments)]
    pub fn new(values: BTreeMap<String, String>) -> Self {
        Self { values }
    }

    pub fn from_run(
        context: &AutomationRunContext,
        payload: &AutomationPayload,
        pixel_size: Option<(u32, u32)>,
    ) -> Self {
        let capture_kind = match payload.files.first().map(|f| f.kind) {
            Some(AutomationFileKind::Image) | None => CaptureKind::Screenshot,
            Some(AutomationFileKind::Video) => CaptureKind::Recording,
            Some(AutomationFileKind::Gif) => CaptureKind::Gif,
        };
        let local_ts: DateTime<Local> = context.started_at.with_timezone(&Local);
        let naming_ctx = CaptureNamingContext {
            kind: Some(capture_kind),
            app_name: context.app_name.clone(),
            window_title: context.window_title.clone(),
            timestamp: Some(local_ts),
        };

        let mut values = BTreeMap::new();
        for (k, v) in CaptureOutputNaming::token_values(&naming_ctx) {
            values.insert(format!("{{{k}}}"), v);
        }

        values.insert("{automation}".into(), context.automation_name.clone());
        values.insert(
            "{app.name}".into(),
            context.app_name.clone().unwrap_or_default(),
        );
        values.insert(
            "{app.bundleID}".into(),
            context.bundle_id.clone().unwrap_or_default(),
        );
        if let Some(wt) = &context.window_title {
            values.insert("{window.title}".into(), wt.replace('/', "-"));
        } else {
            values.entry("{window.title}".into()).or_default();
        }
        values.insert(
            "{capture.mode}".into(),
            context
                .capture_mode
                .map(|m| m.raw_value().to_string())
                .unwrap_or_default(),
        );
        values.insert(
            "{invocation}".into(),
            context.invocation.raw_value().to_string(),
        );
        values.insert("{link}".into(), payload.link.clone().unwrap_or_default());
        values.insert("{text}".into(), payload.text.clone().unwrap_or_default());

        if let Some(first_file) = payload.files.first() {
            let p = &first_file.path;
            values.insert(
                "{file.name}".into(),
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            );
            values.insert(
                "{file.basename}".into(),
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            );
            values.insert(
                "{file.ext}".into(),
                p.extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            );
            values.insert("{file.path}".into(), p.to_string_lossy().into_owned());
        }

        if let Some((w, h)) = pixel_size {
            values.insert("{width}".into(), w.to_string());
            values.insert("{height}".into(), h.to_string());
        }

        if let Some(saved) = &payload.saved_file {
            values.insert("{saved.path}".into(), saved.to_string_lossy().into_owned());
            let rel = Self::relative_path(saved, payload.saved_folder.as_deref());
            values.insert("{saved.relativePath}".into(), rel.clone());
            values.insert(
                "{saved.relativeURL}".into(),
                Self::percent_encode_path(&rel),
            );
        }

        Self { values }
    }

    pub fn get(&self, token: &str) -> Option<&str> {
        self.values.get(token).map(String::as_str)
    }

    pub fn set(&mut self, token: impl Into<String>, value: impl Into<String>) {
        self.values.insert(token.into(), value.into());
    }

    /// Renders known `{token}` placeholders in a single pass.
    /// Unknown tokens and `{secret:...}` tokens stay literal.
    pub fn render(&self, template: &str, escape: AutomationEscape) -> String {
        let mut out = String::with_capacity(template.len());
        let mut idx = 0;
        while idx < template.len() {
            let rest = &template[idx..];
            if rest.starts_with('{')
                && let Some(close_rel) = rest.find('}')
            {
                let token = &rest[..=close_rel];
                if let Some(val) = self.values.get(token) {
                    out.push_str(&Self::escaped(val, escape));
                    idx += close_rel + 1;
                    continue;
                }
            }
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            idx += ch.len_utf8();
        }
        out
    }

    /// Renders payload/context/naming tokens AND `{secret:NAME}` in the SAME single pass,
    /// guaranteeing that OCR text or file names containing `{secret:...}` remain literal.
    pub fn render_allowing_secrets<F>(
        &self,
        template: &str,
        escape: AutomationEscape,
        secret_escape: Option<AutomationEscape>,
        resolve_secret: F,
    ) -> Result<(String, Vec<String>), AutomationStepError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut out = String::with_capacity(template.len());
        let mut secrets = Vec::new();
        let mut idx = 0;
        while idx < template.len() {
            let rest = &template[idx..];
            if rest.starts_with('{')
                && let Some(close_rel) = rest.find('}')
            {
                let token = &rest[..=close_rel];
                if let Some(after_prefix) = token.strip_prefix(Self::SECRET_PREFIX) {
                    let name = &after_prefix[..after_prefix.len() - 1];
                    let val = resolve_secret(name)
                        .ok_or_else(|| AutomationStepError::SecretMissing(name.to_string()))?;
                    out.push_str(&Self::escaped(&val, secret_escape.unwrap_or(escape)));
                    secrets.push(val);
                    idx += close_rel + 1;
                    continue;
                } else if let Some(val) = self.values.get(token) {
                    out.push_str(&Self::escaped(val, escape));
                    idx += close_rel + 1;
                    continue;
                }
            }
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            idx += ch.len_utf8();
        }
        Ok((out, secrets))
    }

    pub fn escaped(value: &str, mode: AutomationEscape) -> String {
        match mode {
            AutomationEscape::None => value.to_string(),
            AutomationEscape::Markdown => {
                let mut out = String::with_capacity(value.len());
                for ch in value.chars() {
                    if matches!(ch, '\\' | '[' | ']' | '(' | ')') {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out
            }
            AutomationEscape::Html => CloudShareService::escape_html(value),
            AutomationEscape::Json => serde_json::to_string(value)
                .ok()
                .filter(|s| s.len() >= 2)
                .map(|s| s[1..s.len() - 1].to_string())
                .unwrap_or_else(|| value.to_string()),
            AutomationEscape::Url => Self::percent_encode_query_component(value),
        }
    }

    pub fn relative_path(file: &Path, folder: Option<&Path>) -> String {
        if let Some(folder) = folder {
            let norm_folder = normalize_lexical(folder);
            let norm_file = normalize_lexical(file);
            if let Ok(rel) = norm_file.strip_prefix(&norm_folder)
                && !rel.as_os_str().is_empty()
            {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
        file.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    }

    fn percent_encode_query_component(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for &b in value.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    fn percent_encode_path(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for &b in value.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// =============================================================================
// Payload, Context, Input, Outcomes & Routing
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationAppSnapshot {
    pub name: Option<String>,
    pub bundle_id: Option<String>,
    pub window_title: Option<String>,
}

impl AutomationAppSnapshot {
    pub fn merged(&self, capture: &Self) -> Self {
        let same_app = capture.bundle_id.is_none() || capture.bundle_id == self.bundle_id;
        Self {
            name: capture
                .name
                .clone()
                .or_else(|| if same_app { self.name.clone() } else { None }),
            bundle_id: capture.bundle_id.clone().or_else(|| self.bundle_id.clone()),
            window_title: capture.window_title.clone().or_else(|| {
                if same_app {
                    self.window_title.clone()
                } else {
                    None
                }
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationFile {
    pub path: PathBuf,
    pub kind: AutomationFileKind,
    pub original: PathBuf,
}

impl AutomationFile {
    #[allow(clippy::too_many_arguments)]
    pub fn new(path: PathBuf, kind: AutomationFileKind) -> Self {
        Self {
            original: path.clone(),
            path,
            kind,
        }
    }

    pub fn with_original(path: PathBuf, kind: AutomationFileKind, original: PathBuf) -> Self {
        Self {
            path,
            kind,
            original,
        }
    }

    pub fn is_working_copy(&self) -> bool {
        self.path != self.original
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AutomationPayload {
    pub files: Vec<AutomationFile>,
    pub text: Option<String>,
    pub link: Option<String>,
    pub saved_file: Option<PathBuf>,
    pub saved_folder: Option<PathBuf>,
}

impl AutomationPayload {
    #[allow(clippy::too_many_arguments)]
    pub fn new(files: Vec<AutomationFile>) -> Self {
        Self {
            files,
            text: None,
            link: None,
            saved_file: None,
            saved_folder: None,
        }
    }

    pub fn kinds(&self) -> BTreeSet<AutomationPayloadKind> {
        let mut set: BTreeSet<AutomationPayloadKind> =
            self.files.iter().map(|f| f.kind.into()).collect();
        if self.text.is_some() {
            set.insert(AutomationPayloadKind::Text);
        }
        if self.link.is_some() {
            set.insert(AutomationPayloadKind::Link);
        }
        set
    }
}

#[derive(Debug, Clone)]
pub struct AutomationRunContext {
    pub run_id: Uuid,
    pub automation_id: Uuid,
    pub automation_name: String,
    pub invocation: AutomationInvocation,
    pub started_at: DateTime<Utc>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    pub bundle_id: Option<String>,
    pub capture_mode: Option<AutomationCaptureMode>,
    pub working_directory: PathBuf,
}

impl AutomationRunContext {
    pub fn working_directory_for(paths: &SnapshottyPaths, run_id: Uuid) -> PathBuf {
        paths
            .automation_runs_dir()
            .join(run_id.hyphenated().to_string())
    }

    pub fn make_working_file(&self, base_name: &str, ext: &str) -> std::io::Result<PathBuf> {
        fs::create_dir_all(&self.working_directory)?;
        let stem = if base_name.trim().is_empty() {
            "Snapshotty"
        } else {
            base_name.trim()
        };
        let clean_ext = if ext.trim().is_empty() {
            "png"
        } else {
            ext.trim().trim_start_matches('.')
        };
        Ok(CaptureOutputNaming::make_unique_file_path(
            &self.working_directory,
            Path::new(stem),
            clean_ext,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationInput {
    pub files: Vec<PathBuf>,
    pub is_already_in_history: bool,
    pub source_quick_access_item_id: Option<Uuid>,
}

impl AutomationInput {
    #[allow(clippy::too_many_arguments)]
    pub fn new(files: Vec<PathBuf>, is_already_in_history: bool) -> Self {
        Self {
            files,
            is_already_in_history,
            source_quick_access_item_id: None,
        }
    }

    pub fn from_quick_access(files: Vec<PathBuf>, item_id: Uuid) -> Self {
        Self {
            files,
            is_already_in_history: true,
            source_quick_access_item_id: Some(item_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRunReport {
    pub run_id: Uuid,
    pub automation_id: Uuid,
    pub files: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    pub message: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub output_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationLaunchOutcome {
    Finished(AutomationRunReport),
    Cancelled,
    Rejected(AutomationLaunchRejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PostCaptureRouting {
    Standard,
    Automation { run_id: Uuid },
    CaptureToolbar { session_id: Uuid },
}

// =============================================================================
// Process Runner (`RunScript` / `RunShortcut` with Process Group & Zero Interpolation)
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRequest {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub current_directory: Option<PathBuf>,
    pub timeout: Duration,
    pub stdin_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutcome {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub truncated: bool,
}

impl ProcessOutcome {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

pub struct ProcessRunner;

impl ProcessRunner {
    pub const OUTPUT_CAP: usize = 1_048_576;
    pub const KILL_GRACE: Duration = Duration::from_millis(250);

    pub fn base_environment() -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".into(),
            "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into(),
        );
        env.insert(
            "LANG".into(),
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
        );
        for key in [
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "TMPDIR",
            "LC_ALL",
            "LC_CTYPE",
            "XDG_RUNTIME_DIR",
        ] {
            if let Ok(val) = std::env::var(key) {
                env.insert(key.to_string(), val);
            }
        }
        env
    }

    /// Spawns `request` in its own process group (`pgid = pid`), captures up to 1 MB of
    /// stdout/stderr without shell interpolation, and terminates the entire process group
    /// (`SIGTERM` -> `SIGKILL` to `-pid`) on timeout or cancellation.
    pub fn run(
        request: &ProcessRequest,
        cancel_flag: Option<&AtomicBool>,
    ) -> std::io::Result<ProcessOutcome> {
        let mut cmd = Command::new(&request.executable);
        cmd.args(&request.arguments)
            .env_clear()
            .envs(&request.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        if let Some(cwd) = &request.current_directory {
            cmd.current_dir(cwd);
        }

        let mut child = cmd.spawn()?;
        let pid = child.id() as i32;

        if let Some(mut stdin) = child.stdin.take() {
            let input = request.stdin_data.clone();
            thread::spawn(move || {
                if let Some(bytes) = input
                    && !bytes.is_empty()
                {
                    let _ = stdin.write_all(&bytes);
                }
            });
        }

        let out_pipe = child.stdout.take().expect("piped stdout");
        let err_pipe = child.stderr.take().expect("piped stderr");

        let out_handle = thread::spawn(move || read_capped(out_pipe, Self::OUTPUT_CAP));
        let err_handle = thread::spawn(move || read_capped(err_pipe, Self::OUTPUT_CAP));

        let deadline = Instant::now() + request.timeout.max(Duration::from_millis(50));
        let mut timed_out = false;

        let exit_status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let cancelled = cancel_flag.is_some_and(|f| f.load(Ordering::Relaxed));
            let now = Instant::now();
            if cancelled || now >= deadline {
                if !cancelled {
                    timed_out = true;
                }
                Self::terminate_process_group(pid, &mut child);
                break child.wait()?;
            }
            thread::sleep(Duration::from_millis(10));
        };

        // Ensure any backgrounded descendants in the process group are reaped so pipes close.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }

        let (stdout, out_trunc) = out_handle.join().unwrap_or_default();
        let (stderr, err_trunc) = err_handle.join().unwrap_or_default();

        let code = exit_status.code().unwrap_or_else(|| {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                exit_status.signal().map(|s| 128 + s).unwrap_or(1)
            }
            #[cfg(not(unix))]
            {
                1
            }
        });

        Ok(ProcessOutcome {
            status: code,
            stdout,
            stderr,
            timed_out,
            truncated: out_trunc || err_trunc,
        })
    }

    fn terminate_process_group(pid: i32, child: &mut std::process::Child) {
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        let grace_deadline = Instant::now() + Self::KILL_GRACE;
        while Instant::now() < grace_deadline {
            if let Ok(Some(_)) = child.try_wait() {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
}

fn read_capped<R: Read>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(out.len());
                if room == 0 {
                    truncated = true;
                } else if n > room {
                    out.extend_from_slice(&buf[..room]);
                    truncated = true;
                } else {
                    out.extend_from_slice(&buf[..n]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, truncated)
}

pub struct AutomationScriptInvocation;

impl AutomationScriptInvocation {
    /// Builds `SNAPSHOTTY_*` environment variables for `RunScript`.
    pub fn variables(state: &AutomationRunState) -> BTreeMap<String, String> {
        let mut vars = BTreeMap::new();
        vars.insert(
            "SNAPSHOTTY_AUTOMATION".into(),
            state.context.automation_name.clone(),
        );
        vars.insert(
            "SNAPSHOTTY_RUN_ID".into(),
            state.run_id.hyphenated().to_string(),
        );
        vars.insert(
            "SNAPSHOTTY_WORK_DIR".into(),
            state
                .context
                .working_directory
                .to_string_lossy()
                .into_owned(),
        );
        let files_joined: String = state
            .files()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        vars.insert("SNAPSHOTTY_FILES".into(), files_joined);

        if let Some(primary) = state.primary_file() {
            vars.insert(
                "SNAPSHOTTY_FILE".into(),
                primary.to_string_lossy().into_owned(),
            );
        }
        if let Some(link) = &state.payload.link {
            vars.insert("SNAPSHOTTY_LINK".into(), link.clone());
        }
        if let Some(text) = &state.payload.text {
            vars.insert("SNAPSHOTTY_TEXT".into(), text.clone());
        }
        if let Some(saved) = &state.payload.saved_file {
            vars.insert(
                "SNAPSHOTTY_SAVED_FILE".into(),
                saved.to_string_lossy().into_owned(),
            );
        }
        vars
    }

    pub fn request(
        config: &AutomationRunScriptConfig,
        files: &[PathBuf],
        variables: BTreeMap<String, String>,
        working_directory: &Path,
    ) -> ProcessRequest {
        let mut arguments = Vec::new();
        if config.use_login_shell {
            arguments.push("-l".to_string());
        } else {
            match config.shell {
                AutomationScriptShell::Zsh => arguments.push("-f".to_string()),
                AutomationScriptShell::Bash => {
                    arguments.push("--noprofile".to_string());
                    arguments.push("--norc".to_string());
                }
                AutomationScriptShell::Sh => {}
            }
        }
        arguments.push("-c".to_string());
        arguments.push(config.script.clone());
        arguments.push("snapshotty".to_string());
        for f in files {
            arguments.push(f.to_string_lossy().into_owned());
        }

        let mut env = ProcessRunner::base_environment();
        env.extend(variables);

        ProcessRequest {
            executable: config.shell.executable_path(),
            arguments,
            environment: env,
            current_directory: Some(working_directory.to_path_buf()),
            timeout: Duration::from_secs_f64(config.clamped_timeout()),
            stdin_data: None,
        }
    }

    pub fn check(outcome: &ProcessOutcome, timeout_secs: f64) -> Result<(), AutomationStepError> {
        if outcome.timed_out {
            return Err(AutomationStepError::TimedOut(timeout_secs as u64));
        }
        if outcome.status != 0 {
            let stderr = outcome.stderr_text();
            let trimmed = stderr.trim();
            let tail: String = trimmed
                .chars()
                .rev()
                .take(512)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return Err(AutomationStepError::ProcessFailed(outcome.status, tail));
        }
        Ok(())
    }

    /// Validates that a script's emitted file path is an existing regular file strictly
    /// inside `working_directory` or the user's home directory.
    pub fn output_file(
        line: &str,
        working_directory: &Path,
    ) -> Result<PathBuf, AutomationStepError> {
        let raw = crate::store_and_toml::AutomationTomlCodec::expand_home(line.trim());
        if raw.is_empty() {
            return Err(AutomationStepError::OutputFileInvalid);
        }
        let candidate = if Path::new(&raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            working_directory.join(raw)
        };
        let resolved = candidate
            .canonicalize()
            .map_err(|_| AutomationStepError::OutputFileInvalid)?;
        if !resolved.is_file() {
            return Err(AutomationStepError::OutputFileInvalid);
        }
        let work_root = working_directory
            .canonicalize()
            .unwrap_or_else(|_| working_directory.to_path_buf());
        let mut allowed_roots = vec![work_root];
        if let Some(home) = dirs::home_dir() {
            allowed_roots.push(home.canonicalize().unwrap_or(home));
        }
        if !allowed_roots.iter().any(|root| resolved.starts_with(root)) {
            return Err(AutomationStepError::OutputFileInvalid);
        }
        Ok(resolved)
    }

    pub fn adopt(file: PathBuf, state: &mut AutomationRunState) -> Result<(), AutomationStepError> {
        let kind = AutomationFileKind::of(&file).ok_or(AutomationStepError::OutputFileInvalid)?;
        if let Some(primary) = state.primary_file() {
            if primary != file {
                state.replace(&primary, file, kind);
            }
        } else {
            state.payload.files.push(AutomationFile::new(file, kind));
        }
        Ok(())
    }
}

// =============================================================================
// Pure Image Transforms (`resize`, `convert`, `stripMetadata`, `redact`)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationImageTransformResult {
    pub path: PathBuf,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub fell_back_to_png: bool,
    pub exceeds_file_size_limit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutomationRedactionRegion {
    pub category: AutomationRedactCategory,
    pub rect: Rect,
}

pub struct AutomationImageTransforms;

impl AutomationImageTransforms {
    pub fn target_size(width: u32, height: u32, config: &AutomationResizeConfig) -> (u32, u32) {
        let fraction = match config.mode {
            AutomationResizeMode::MaxDimension => {
                let longest = width.max(height);
                let max_dim = config.clamped_max_dimension();
                if longest > max_dim {
                    f64::from(max_dim) / f64::from(longest)
                } else {
                    1.0
                }
            }
            AutomationResizeMode::ScalePercent => f64::from(config.clamped_scale_percent()) / 100.0,
        };
        let nw = ((f64::from(width) * fraction).round() as u32).max(1);
        let nh = ((f64::from(height) * fraction).round() as u32).max(1);
        (nw, nh)
    }

    pub fn pixel_size(path: &Path) -> Option<(u32, u32)> {
        image::image_dimensions(path).ok()
    }

    fn resolve_encodable_format(ext: &str) -> (ImageFormatOption, &'static str, bool) {
        let lower = ext.trim_start_matches('.').to_ascii_lowercase();
        let Some(fmt) = ImageEncoderSupport::format_from_extension(&lower) else {
            return (ImageFormatOption::Png, "png", lower != "png");
        };
        if ImageEncoderSupport::can_encode(fmt) {
            let out_ext = match fmt {
                ImageFormatOption::Png => "png",
                ImageFormatOption::Jpeg => "jpg",
                ImageFormatOption::Webp => "webp",
                ImageFormatOption::Heic => "heic",
                ImageFormatOption::Avif => "avif",
            };
            (fmt, out_ext, false)
        } else {
            (ImageFormatOption::Png, "png", true)
        }
    }

    pub fn resize(
        source: &Path,
        config: &AutomationResizeConfig,
        directory: &Path,
        base_name: &str,
    ) -> Result<AutomationImageTransformResult, AutomationStepError> {
        let img = image::open(source).map_err(|_| AutomationStepError::NoFile)?;
        let (orig_w, orig_h) = img.dimensions();
        let (tw, th) = Self::target_size(orig_w, orig_h, config);
        let working = if tw != orig_w || th != orig_h {
            img.resize_exact(tw, th, image::imageops::FilterType::Lanczos3)
        } else {
            img
        };

        let orig_ext = source.extension().and_then(|e| e.to_str()).unwrap_or("png");
        let (fmt, out_ext, fell_back) = Self::resolve_encodable_format(orig_ext);
        let dest =
            CaptureOutputNaming::make_unique_file_path(directory, Path::new(base_name), out_ext);
        ImageEncoder::encode_to_file(&working, &dest, fmt, 0.9, 1.0, false)
            .map_err(|_| AutomationStepError::RenderFailed)?;

        Ok(AutomationImageTransformResult {
            path: dest,
            pixel_width: tw,
            pixel_height: th,
            fell_back_to_png: fell_back,
            exceeds_file_size_limit: false,
        })
    }

    pub fn convert(
        source: &Path,
        settings: &OptimizeSettings,
        directory: &Path,
        base_name: &str,
    ) -> Result<AutomationImageTransformResult, AutomationStepError> {
        let img = image::open(source).map_err(|_| AutomationStepError::NoFile)?;
        let orig_ext = source.extension().and_then(|e| e.to_str()).unwrap_or("png");
        let requested_ext = settings.format.extension_for_original(orig_ext);
        let (fmt, out_ext, fell_back) = Self::resolve_encodable_format(requested_ext);

        let max_kb = settings
            .max_file_size_bytes
            .map(|b| (b.saturating_add(1023)) / 1024);
        let scale_opt = if settings.scale_percent == 100 {
            None
        } else {
            Some(settings.scale_percent as f32)
        };
        let quality = (settings.quality_percent.clamp(1, 100) as f32) / 100.0;

        let (bytes, _) = ImageOptimizer::optimize(&img, fmt, quality, None, scale_opt, max_kb)
            .map_err(|_| AutomationStepError::RenderFailed)?;

        let exceeds = settings
            .max_file_size_bytes
            .is_some_and(|limit| (bytes.len() as u64) > limit);

        let dest =
            CaptureOutputNaming::make_unique_file_path(directory, Path::new(base_name), out_ext);
        atomic_write(&dest, &bytes).map_err(|_| AutomationStepError::RenderFailed)?;
        let (pw, ph) = Self::pixel_size(&dest).unwrap_or_else(|| img.dimensions());

        Ok(AutomationImageTransformResult {
            path: dest,
            pixel_width: pw,
            pixel_height: ph,
            fell_back_to_png: fell_back,
            exceeds_file_size_limit: exceeds,
        })
    }

    pub fn strip_metadata(
        source: &Path,
        directory: &Path,
        base_name: &str,
    ) -> Result<AutomationImageTransformResult, AutomationStepError> {
        let img = image::open(source).map_err(|_| AutomationStepError::NoFile)?;
        let (w, h) = img.dimensions();
        let orig_ext = source.extension().and_then(|e| e.to_str()).unwrap_or("png");
        let (fmt, out_ext, fell_back) = Self::resolve_encodable_format(orig_ext);
        let dest =
            CaptureOutputNaming::make_unique_file_path(directory, Path::new(base_name), out_ext);
        ImageEncoder::encode_to_file(&img, &dest, fmt, 0.95, 1.0, true)
            .map_err(|_| AutomationStepError::RenderFailed)?;

        Ok(AutomationImageTransformResult {
            path: dest,
            pixel_width: w,
            pixel_height: h,
            fell_back_to_png: fell_back,
            exceeds_file_size_limit: false,
        })
    }

    pub fn redact(
        source: &Path,
        regions: &[Rect],
        style: AutomationRedactStyle,
        directory: &Path,
        base_name: &str,
    ) -> Result<AutomationImageTransformResult, AutomationStepError> {
        let img = image::open(source).map_err(|_| AutomationStepError::NoFile)?;
        let mut rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let img_bounds = Rect::new(0.0, 0.0, f64::from(w), f64::from(h));

        for region in regions {
            let Some(clamped) = region.standardized().intersection(img_bounds) else {
                continue;
            };
            let x0 = (clamped.min_x().floor().max(0.0) as u32).min(w);
            let y0 = (clamped.min_y().floor().max(0.0) as u32).min(h);
            let x1 = (clamped.max_x().ceil().max(0.0) as u32).min(w);
            let y1 = (clamped.max_y().ceil().max(0.0) as u32).min(h);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }

            match style {
                AutomationRedactStyle::Solid => {
                    for y in y0..y1 {
                        for x in x0..x1 {
                            rgba.put_pixel(x, y, Rgba([0, 0, 0, 255]));
                        }
                    }
                }
                AutomationRedactStyle::Pixelate => {
                    let rw = x1 - x0;
                    let rh = y1 - y0;
                    let block = (rw.min(rh) / 3).max(8);
                    let mut by = y0;
                    while by < y1 {
                        let by_end = (by + block).min(y1);
                        let mut bx = x0;
                        while bx < x1 {
                            let bx_end = (bx + block).min(x1);
                            let (mut sr, mut sg, mut sb, mut sa, mut cnt) =
                                (0u64, 0u64, 0u64, 0u64, 0u64);
                            for py in by..by_end {
                                for px in bx..bx_end {
                                    let p = rgba.get_pixel(px, py);
                                    sr += u64::from(p[0]);
                                    sg += u64::from(p[1]);
                                    sb += u64::from(p[2]);
                                    sa += u64::from(p[3]);
                                    cnt += 1;
                                }
                            }
                            if let Some(r_avg) = sr.checked_div(cnt) {
                                let avg = Rgba([
                                    r_avg as u8,
                                    (sg / cnt) as u8,
                                    (sb / cnt) as u8,
                                    (sa / cnt) as u8,
                                ]);
                                for py in by..by_end {
                                    for px in bx..bx_end {
                                        rgba.put_pixel(px, py, avg);
                                    }
                                }
                            }
                            bx = bx_end;
                        }
                        by = by_end;
                    }
                }
                AutomationRedactStyle::Blur => {
                    let rw = x1 - x0;
                    let rh = y1 - y0;
                    let mut sub = RgbaImage::new(rw, rh);
                    for py in 0..rh {
                        for px in 0..rw {
                            sub.put_pixel(px, py, *rgba.get_pixel(x0 + px, y0 + py));
                        }
                    }
                    let blurred = image::imageops::blur(&sub, 12.0);
                    for py in 0..rh {
                        for px in 0..rw {
                            rgba.put_pixel(x0 + px, y0 + py, *blurred.get_pixel(px, py));
                        }
                    }
                }
            }
        }

        let orig_ext = source.extension().and_then(|e| e.to_str()).unwrap_or("png");
        let (fmt, out_ext, fell_back) = Self::resolve_encodable_format(orig_ext);
        let dest =
            CaptureOutputNaming::make_unique_file_path(directory, Path::new(base_name), out_ext);
        ImageEncoder::encode_to_file(&DynamicImage::ImageRgba8(rgba), &dest, fmt, 0.9, 1.0, false)
            .map_err(|_| AutomationStepError::RenderFailed)?;

        Ok(AutomationImageTransformResult {
            path: dest,
            pixel_width: w,
            pixel_height: h,
            fell_back_to_png: fell_back,
            exceeds_file_size_limit: false,
        })
    }
}

// =============================================================================
// JSON Path, Form Encoding & Multipart Body Helpers (Webhook)
// =============================================================================

pub struct AutomationJsonPath;

impl AutomationJsonPath {
    pub fn extract_string(path: &str, json_bytes: &[u8]) -> Option<String> {
        let root: serde_json::Value = serde_json::from_slice(json_bytes).ok()?;
        let mut current = &root;
        let mut buf = String::new();
        let chars: Vec<char> = path.trim().chars().collect();
        if chars.is_empty() {
            return None;
        }
        let mut idx = 0;
        while idx < chars.len() {
            match chars[idx] {
                '.' => {
                    if !buf.is_empty() {
                        current = current.as_object()?.get(&buf)?;
                        buf.clear();
                    }
                    idx += 1;
                }
                '[' => {
                    if !buf.is_empty() {
                        current = current.as_object()?.get(&buf)?;
                        buf.clear();
                    }
                    let close = chars[idx..].iter().position(|&c| c == ']')? + idx;
                    let idx_str: String = chars[idx + 1..close].iter().collect();
                    let arr_idx = idx_str.parse::<usize>().ok()?;
                    current = current.as_array()?.get(arr_idx)?;
                    idx = close + 1;
                }
                c => {
                    buf.push(c);
                    idx += 1;
                }
            }
        }
        if !buf.is_empty() {
            current = current.as_object()?.get(&buf)?;
        }
        match current {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
}

pub struct AutomationFormEncoding;

impl AutomationFormEncoding {
    pub fn encode(pairs: &[(String, String)]) -> String {
        pairs
            .iter()
            .map(|(k, v)| format!("{}={}", Self::component(k), Self::component(v)))
            .collect::<Vec<_>>()
            .join("&")
    }

    fn component(val: &str) -> String {
        let mut out = String::with_capacity(val.len());
        for &b in val.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'*') {
                out.push(b as char);
            } else if b == b' ' {
                out.push('+');
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }
}

pub struct AutomationMultipartBody;

impl AutomationMultipartBody {
    pub fn write(
        fields: &[(String, String)],
        file_field: &str,
        file: &Path,
        context: &AutomationRunContext,
    ) -> std::io::Result<(PathBuf, String)> {
        let boundary = format!("SnapshottyBoundary-{}", Uuid::new_v4().hyphenated());
        let body_path = context.make_working_file("webhook-body", "multipart")?;
        let mut out = fs::File::create(&body_path)?;

        for (name, val) in fields {
            write!(
                out,
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{val}\r\n",
                Self::quoted(name)
            )?;
        }

        let file_name = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("capture.png");
        let mime = mime_type_for_path(file);
        write!(
            out,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {mime}\r\n\r\n",
            Self::quoted(file_field),
            Self::quoted(file_name)
        )?;
        let mut src = fs::File::open(file)?;
        std::io::copy(&mut src, &mut out)?;
        write!(out, "\r\n--{boundary}--\r\n")?;
        out.flush()?;

        Ok((
            body_path,
            format!("multipart/form-data; boundary={boundary}"),
        ))
    }

    fn quoted(val: &str) -> String {
        val.replace('"', "%22").replace(['\r', '\n'], "")
    }
}

// =============================================================================
// Activity Run Log (`automation-runs.json`, 100-item Ring Buffer)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationRunOutcome {
    Succeeded,
    Partial,
    Failed,
    Cancelled,
}

impl AutomationRunOutcome {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationStepStatus {
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationStepRecord {
    pub kind: String,
    pub duration_ms: u64,
    pub status: AutomationStepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<AutomationStepRecord>>,
}

impl AutomationStepRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(kind: impl Into<String>, duration_ms: u64, status: AutomationStepStatus) -> Self {
        Self {
            kind: kind.into(),
            duration_ms,
            status,
            error: None,
            detail: None,
            children: None,
        }
    }

    pub fn flattened(&self) -> Vec<AutomationStepRecord> {
        let mut out = vec![self.clone()];
        if let Some(children) = &self.children {
            for child in children {
                out.extend(child.flattened());
            }
        }
        out
    }

    pub fn leaves(&self) -> Vec<AutomationStepRecord> {
        if let Some(children) = &self.children
            && !children.is_empty()
        {
            return children.iter().flat_map(Self::leaves).collect();
        }
        vec![self.clone()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRunRecord {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub automation_name: String,
    pub invocation: String,
    pub started_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub outcome: AutomationRunOutcome,
    pub steps: Vec<AutomationStepRecord>,
    pub input_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub saved_paths: Vec<String>,
    pub warnings: Vec<String>,
}

impl AutomationRunRecord {
    pub const MAX_TEXT_LENGTH: usize = 200;

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: Uuid,
        automation_id: Uuid,
        automation_name: String,
        invocation: String,
        started_at: DateTime<Utc>,
        duration_ms: u64,
        outcome: AutomationRunOutcome,
        steps: Vec<AutomationStepRecord>,
        input_files: Vec<String>,
        link: Option<String>,
        text: Option<String>,
        saved_paths: Vec<String>,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            id,
            automation_id,
            automation_name,
            invocation,
            started_at,
            duration_ms,
            outcome,
            steps,
            input_files,
            link,
            text: text.map(|t| Self::truncated(&t)),
            saved_paths,
            warnings,
        }
    }

    pub fn truncated(text: &str) -> String {
        if text.chars().count() > Self::MAX_TEXT_LENGTH {
            let prefix: String = text.chars().take(Self::MAX_TEXT_LENGTH).collect();
            format!("{prefix}…")
        } else {
            text.to_string()
        }
    }
}

pub struct AutomationRunLog {
    file_path: Option<PathBuf>,
    enabled: AtomicBool,
    records: Mutex<Vec<AutomationRunRecord>>,
}

impl AutomationRunLog {
    pub const CAPACITY: usize = 100;

    #[allow(clippy::too_many_arguments)]
    pub fn new(paths: &SnapshottyPaths) -> Self {
        Self::with_file(paths.automation_runs_log())
    }

    pub fn with_file(file_path: PathBuf) -> Self {
        let records = fs::read(&file_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<AutomationRunRecord>>(&b).ok())
            .map(|mut v| {
                v.truncate(Self::CAPACITY);
                v
            })
            .unwrap_or_default();
        Self {
            file_path: Some(file_path),
            enabled: AtomicBool::new(true),
            records: Mutex::new(records),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            file_path: None,
            enabled: AtomicBool::new(true),
            records: Mutex::new(Vec::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn records(&self) -> Vec<AutomationRunRecord> {
        self.records.lock().unwrap().clone()
    }

    pub fn append(&self, record: AutomationRunRecord) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.records.lock().unwrap();
        guard.insert(0, record);
        if guard.len() > Self::CAPACITY {
            guard.truncate(Self::CAPACITY);
        }
        self.write_locked(&guard);
    }

    pub fn clear(&self) {
        let mut guard = self.records.lock().unwrap();
        guard.clear();
        self.write_locked(&guard);
    }

    pub fn flush(&self) {
        let guard = self.records.lock().unwrap();
        self.write_locked(&guard);
    }

    fn write_locked(&self, records: &[AutomationRunRecord]) {
        if let Some(path) = &self.file_path
            && let Ok(bytes) = serde_json::to_vec_pretty(records)
        {
            let _ = atomic_write(path, &bytes);
        }
    }
}

// =============================================================================
// Run Environment Trait & Supporting Types
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationRunUpdate {
    Started { run_id: Uuid, name: String },
    Step { run_id: Uuid, title: String },
    Finished { run_id: Uuid },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationNotificationOutcome {
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationNotificationContext {
    pub outcome: AutomationNotificationOutcome,
    pub automation_id: Uuid,
    pub input_files: Vec<PathBuf>,
    pub link: Option<String>,
    pub saved_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AutomationPickerChoiceValue {
    Automation(Uuid),
    ContinueRun,
    StopRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationPickerChoice {
    pub value: AutomationPickerChoiceValue,
    pub title: String,
    pub symbol: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationShareItem {
    File(PathBuf),
    Link(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutomationHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub body_file: Option<PathBuf>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationHttpResponse {
    pub status_code: u16,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AutomationStepError {
    #[error("Cloud storage is not configured")]
    CloudNotConfigured,
    #[error("No input file available")]
    NoFile,
    #[error("No text available")]
    NoText,
    #[error("No link available")]
    NoLink,
    #[error("No text found")]
    NoTextFound,
    #[error("Canvas preset was not found")]
    CanvasPresetMissing,
    #[error("Image rendering failed")]
    RenderFailed,
    #[error("Destination folder is unavailable")]
    FolderUnavailable,
    #[error("Translation unavailable: {0}")]
    TranslationUnavailable(String),
    #[error("Custom uploader was not found")]
    UploaderMissing,
    #[error("Script and desktop action steps are disabled")]
    CodeStepsDisabled,
    #[error("Secret not found: {0}")]
    SecretMissing(String),
    #[error("Invalid webhook URL (must use https:// or http://localhost)")]
    InvalidUrl,
    #[error("{}", if .1.is_empty() { format!("HTTP {}", .0) } else { format!("HTTP {}: {}", .0, .1) })]
    HttpStatus(u16, String),
    #[error("Timed out after {0}s")]
    TimedOut(u64),
    #[error("{}", if .1.is_empty() { format!("Exited with status {}", .0) } else { format!("Exited with status {}: {}", .0, .1) })]
    ProcessFailed(i32, String),
    #[error("Couldn't find the shortcut \"{0}\"")]
    ShortcutNotFound(String),
    #[error("Share service is unavailable")]
    ShareServiceUnavailable,
    #[error("Application not found: {0}")]
    AppNotFound(String),
    #[error("Script did not produce a valid file")]
    OutputFileInvalid,
    #[error("Automation unavailable: {0}")]
    AutomationUnavailable(String),
    #[error("Maximum automation nesting depth exceeded")]
    RecursionLimit,
    #[error("No choices available")]
    NoChoices,
    #[error("Step cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

/// Pluggable seam for capture initiation from `AutomationLauncher`.
pub trait AutomationCaptureStarter: Send + Sync {
    fn automation_capture_blocker(&self) -> Option<AutomationLaunchRejection>;
    fn start_automation_capture(&self, spec: AutomationCaptureSpec, routing: PostCaptureRouting);
}

/// Pluggable service seam for `AutomationRunner` and all step handlers.
pub trait AutomationRunEnvironment: Send + Sync {
    fn prepare_screenshot(&self, _path: &Path) -> Option<AnnotationSessionData> {
        None
    }

    fn copy_images(&self, _paths: &[PathBuf]) -> u64 {
        0
    }

    fn copy_media(&self, _path: &Path) -> u64 {
        0
    }

    fn copy_text(&self, _text: &str) -> u64 {
        0
    }

    fn pasteboard_change_count(&self) -> u64 {
        0
    }

    fn is_upload_configured(&self, _destination: AutomationUploadDestination) -> bool {
        false
    }

    fn upload(
        &self,
        _path: &Path,
        _destination: AutomationUploadDestination,
    ) -> Result<CloudUploadResult, AutomationStepError> {
        Err(AutomationStepError::CloudNotConfigured)
    }

    fn show_quick_access(
        &self,
        _path: &Path,
        _kind: AutomationFileKind,
        _session_data: Option<&AnnotationSessionData>,
    ) -> Option<Uuid> {
        None
    }

    fn set_cloud_link(&self, _quick_access_item_id: Uuid, _result: &CloudUploadResult) {}

    fn open_annotate(
        &self,
        _path: &Path,
        _quick_access_item_id: Option<Uuid>,
        _session_data: Option<&AnnotationSessionData>,
    ) {
    }

    fn pin(&self, _path: &Path) -> bool {
        true
    }

    fn reveal(&self, _paths: &[PathBuf]) {}

    fn apply_canvas_preset(
        &self,
        _preset_id: Option<Uuid>,
        _source: &Path,
        _destination: &Path,
    ) -> Result<Option<AnnotationSessionData>, AutomationStepError> {
        Ok(None)
    }

    /// Settings of a named optimize preset. The preset table is shared with Quick Access, so no
    /// environment needs to override this.
    fn optimize_settings(&self, preset: &str) -> Option<OptimizeSettings> {
        snapshotty_media::find_optimize_preset(preset).map(OptimizeSettings::from_preset)
    }

    fn recognize_text(
        &self,
        path: &Path,
        config: &AutomationOcrConfig,
    ) -> Result<String, AutomationStepError> {
        let img = image::open(path).map_err(|_| AutomationStepError::NoFile)?;
        let ocr_res = OcrService::recognize_with_content_type(
            &img,
            config.language_identifier.as_deref(),
            OcrContentType::InterfaceText,
            &OcrProviderConfig::default(),
            false,
        )
        .ok();
        let recognized = ocr_res.map(|r| r.text).filter(|t| !t.trim().is_empty());

        if !config.include_qr {
            return recognized.ok_or(AutomationStepError::NoTextFound);
        }
        let qr = QrCodeService::detect(&img);
        OcrQrPayloadComposer::compose(recognized.as_deref(), &qr, "QR Codes")
            .ok_or(AutomationStepError::NoTextFound)
    }

    fn translate(
        &self,
        _text: &str,
        _target_language: Option<&str>,
    ) -> Result<String, AutomationStepError> {
        Err(AutomationStepError::TranslationUnavailable(
            "No translation engine configured".to_string(),
        ))
    }

    fn convert_to_gif(
        &self,
        video_path: &Path,
        config: &AutomationGifConfig,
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
        _folder_ref: AutomationFolderRef,
    ) -> Result<PathBuf, AutomationStepError> {
        Err(AutomationStepError::FolderUnavailable)
    }

    fn secret_value(&self, _name: &str) -> Option<String> {
        None
    }

    fn allows_code_steps(&self) -> bool {
        false
    }

    fn send_http(
        &self,
        request: &AutomationHttpRequest,
    ) -> Result<AutomationHttpResponse, AutomationStepError> {
        let agent = snapshotty_core::http::agent_builder()
            .timeout(request.timeout)
            .build();
        let mut req = agent.request(&request.method, &request.url);
        for (k, v) in &request.headers {
            req = req.set(k, v);
        }
        let result = if let Some(body_file) = &request.body_file {
            let file = fs::File::open(body_file).map_err(|_| AutomationStepError::NoFile)?;
            req.send(file)
        } else if let Some(bytes) = &request.body {
            req.send_bytes(bytes)
        } else {
            req.call()
        };

        match result {
            Ok(resp) => {
                let status_code = resp.status();
                let mut body = Vec::new();
                let _ = resp.into_reader().take(1_048_576).read_to_end(&mut body);
                Ok(AutomationHttpResponse { status_code, body })
            }
            Err(ureq::Error::Status(status_code, resp)) => {
                let mut body = Vec::new();
                let _ = resp.into_reader().take(1_048_576).read_to_end(&mut body);
                Ok(AutomationHttpResponse { status_code, body })
            }
            Err(ureq::Error::Transport(t)) => Err(AutomationStepError::Failed(t.to_string())),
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

    fn share(
        &self,
        _items: &[AutomationShareItem],
        _service: &AutomationShareService,
    ) -> Result<(), AutomationStepError> {
        Ok(())
    }

    fn open_in_app(
        &self,
        _items: &[String],
        _app_bundle_id: &str,
        _app_name: &str,
    ) -> Result<(), AutomationStepError> {
        Ok(())
    }

    fn automation(&self, _id: Uuid) -> Option<Automation> {
        None
    }

    fn pick(
        &self,
        _title: &str,
        _thumbnail: Option<&Path>,
        _choices: &[AutomationPickerChoice],
    ) -> Option<AutomationPickerChoice> {
        None
    }

    fn detect_sensitive_regions(
        &self,
        path: &Path,
        config: &AutomationRedactConfig,
    ) -> Result<Vec<AutomationRedactionRegion>, AutomationStepError> {
        let img = image::open(path).map_err(|_| AutomationStepError::NoFile)?;
        let mut regions = Vec::new();

        let text_cats: Vec<SensitiveCategory> = config
            .text_categories()
            .into_iter()
            .map(AutomationRedactCategory::to_sensitive_category)
            .collect();
        if !text_cats.is_empty()
            && let Ok(ocr_res) = OcrService::recognize_with_content_type(
                &img,
                None,
                OcrContentType::InterfaceText,
                &OcrProviderConfig::default(),
                false,
            )
        {
            for r in
                SensitiveDataDetector::detect_from_ocr(&ocr_res.words, &ocr_res.lines, &text_cats)
            {
                regions.push(AutomationRedactionRegion {
                    category: AutomationRedactCategory::from_sensitive_category(r.category),
                    rect: r.rect,
                });
            }
        }

        let mut visual_targets = Vec::new();
        if config.detects_faces() {
            visual_targets.push(SensitiveCategory::Faces);
        }
        if config.detects_people() {
            visual_targets.push(SensitiveCategory::People);
        }
        if !visual_targets.is_empty() {
            for r in VisualRedactionDetector::detect_visual(&img, &visual_targets, None) {
                regions.push(AutomationRedactionRegion {
                    category: AutomationRedactCategory::from_sensitive_category(r.category),
                    rect: r.rect,
                });
            }
        }

        Ok(regions)
    }

    fn describe_image(
        &self,
        _path: &Path,
        _config: &AutomationAiAnnotateConfig,
        _interactive: bool,
    ) -> Result<String, AutomationStepError> {
        Err(AutomationStepError::Failed(
            "No AI provider can look at images".to_string(),
        ))
    }

    fn record_history(&self, _path: &Path, _kind: AutomationFileKind) {}

    fn notify(
        &self,
        _title: &str,
        _body: &str,
        _is_error: bool,
        _context: Option<&AutomationNotificationContext>,
    ) {
    }

    fn run_did_update(&self, _update: AutomationRunUpdate) {}

    fn record_run(&self, _record: AutomationRunRecord) {}
}

// =============================================================================
// Run State, Condition Evaluator & Pasteboard Guard
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationDelivery {
    ImageCopied,
    FileCopied,
    LinkCopied,
    LinkReady,
    TextCopied,
    Saved(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationUploadFailure {
    NotConfigured,
    Failed(String),
}

pub struct AutomationRunState {
    pub run_id: Uuid,
    pub automation: Automation,
    pub context: AutomationRunContext,
    pub input_files: Vec<PathBuf>,
    pub payload: AutomationPayload,
    pub session_data: HashMap<PathBuf, AnnotationSessionData>,
    pub quick_access_item_ids: HashMap<PathBuf, Uuid>,
    pub did_copy_image: bool,
    pub own_pasteboard_change_count: Option<u64>,
    pub upload_result: Option<CloudUploadResult>,
    pub link_text: Option<String>,
    pub did_copy_link: bool,
    pub did_copy_text: bool,
    pub upload_failure: Option<AutomationUploadFailure>,
    pub wants_notification: bool,
    pub last_delivery: Option<AutomationDelivery>,
    pub retained_files: BTreeSet<PathBuf>,
    pub warnings: Vec<String>,
    pub secret_values: BTreeSet<String>,
    pub step_detail: Option<String>,
}

impl AutomationRunState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: Uuid,
        automation: Automation,
        files: Vec<AutomationFile>,
        context: AutomationRunContext,
    ) -> Self {
        let input_files = files.iter().map(|f| f.original.clone()).collect();
        Self {
            run_id,
            automation,
            context,
            input_files,
            payload: AutomationPayload::new(files),
            session_data: HashMap::new(),
            quick_access_item_ids: HashMap::new(),
            did_copy_image: false,
            own_pasteboard_change_count: None,
            upload_result: None,
            link_text: None,
            did_copy_link: false,
            did_copy_text: false,
            upload_failure: None,
            wants_notification: false,
            last_delivery: None,
            retained_files: BTreeSet::new(),
            warnings: Vec::new(),
            secret_values: BTreeSet::new(),
            step_detail: None,
        }
    }

    pub fn files(&self) -> Vec<PathBuf> {
        self.payload.files.iter().map(|f| f.path.clone()).collect()
    }

    pub fn primary_file(&self) -> Option<PathBuf> {
        self.payload.files.first().map(|f| f.path.clone())
    }

    pub fn kind_of(&self, path: &Path) -> AutomationFileKind {
        self.payload
            .files
            .iter()
            .find(|f| f.path == path)
            .map(|f| f.kind)
            .unwrap_or(AutomationFileKind::Image)
    }

    pub fn is_image_only(&self) -> bool {
        self.payload
            .files
            .iter()
            .all(|f| f.kind == AutomationFileKind::Image)
    }

    pub fn working_base_name(&self, path: &Path) -> String {
        let orig = self
            .payload
            .files
            .iter()
            .find(|f| f.path == path)
            .map(|f| f.original.as_path())
            .unwrap_or(path);
        orig.file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("Snapshotty")
            .to_string()
    }

    pub fn replace(&mut self, old_path: &Path, new_path: PathBuf, kind: AutomationFileKind) {
        if let Some(entry) = self.payload.files.iter_mut().find(|f| f.path == old_path) {
            let original = entry.original.clone();
            *entry = AutomationFile::with_original(new_path.clone(), kind, original);
            if let Some(qa_id) = self.quick_access_item_ids.remove(old_path) {
                self.quick_access_item_ids.insert(new_path, qa_id);
            }
            self.session_data.remove(old_path);
        }
    }

    pub fn retain(&mut self, paths: &[PathBuf]) {
        for p in paths {
            if self
                .payload
                .files
                .iter()
                .any(|f| &f.path == p && f.is_working_copy())
            {
                self.retained_files.insert(p.clone());
            }
        }
    }

    pub fn variables(&self) -> AutomationVariables {
        let px = self.payload.files.first().and_then(|f| {
            if f.kind == AutomationFileKind::Image {
                AutomationImageTransforms::pixel_size(&f.path)
            } else {
                None
            }
        });
        AutomationVariables::from_run(&self.context, &self.payload, px)
    }
}

pub struct AutomationConditionEvaluator;

impl AutomationConditionEvaluator {
    pub fn evaluate(config: &AutomationConditionConfig, state: &AutomationRunState) -> bool {
        if config.predicates.is_empty() {
            return true;
        }
        match config.match_mode {
            AutomationConditionMatch::All => config
                .predicates
                .iter()
                .all(|p| Self::evaluate_predicate(p, state)),
            AutomationConditionMatch::Any => config
                .predicates
                .iter()
                .any(|p| Self::evaluate_predicate(p, state)),
        }
    }

    pub fn evaluate_predicate(predicate: &AutomationPredicate, state: &AutomationRunState) -> bool {
        let ctx = &state.context;
        let first_file = state.payload.files.first();

        match predicate {
            AutomationPredicate::FrontmostApp { bundle_ids, negate } => {
                let wanted: BTreeSet<String> =
                    bundle_ids.iter().map(|s| s.to_ascii_lowercase()).collect();
                let matched = ctx
                    .bundle_id
                    .as_ref()
                    .is_some_and(|b| wanted.contains(&b.to_ascii_lowercase()));
                if *negate { !matched } else { matched }
            }
            AutomationPredicate::CaptureMode(modes) => {
                ctx.capture_mode.is_some_and(|m| modes.contains(&m))
            }
            AutomationPredicate::Invocation(invocations) => invocations.contains(&ctx.invocation),
            AutomationPredicate::FileKind(kinds) => {
                first_file.is_some_and(|f| kinds.contains(&f.kind))
            }
            AutomationPredicate::PixelSize {
                dimension,
                comparison,
                value,
            } => {
                let Some(f) = first_file else {
                    return false;
                };
                if f.kind != AutomationFileKind::Image {
                    return false;
                }
                let Some((w, h)) = AutomationImageTransforms::pixel_size(&f.path) else {
                    return false;
                };
                let measured = match dimension {
                    AutomationDimension::Width => w,
                    AutomationDimension::Height => h,
                    AutomationDimension::Longest => w.max(h),
                };
                comparison.holds(u64::from(measured), u64::from(*value))
            }
            AutomationPredicate::FileSize { comparison, bytes } => {
                let Some(f) = first_file else {
                    return false;
                };
                let Ok(meta) = fs::metadata(&f.path) else {
                    return false;
                };
                comparison.holds(meta.len(), *bytes)
            }
            AutomationPredicate::HasText { contains } => {
                let Some(text) = state.payload.text.as_deref().filter(|t| !t.is_empty()) else {
                    return false;
                };
                match contains.as_deref().filter(|c| !c.is_empty()) {
                    None => true,
                    Some(needle) => text.to_lowercase().contains(&needle.to_lowercase()),
                }
            }
            AutomationPredicate::Unsupported(_) => false,
        }
    }
}

struct AutomationStepCopy;

impl AutomationStepCopy {
    fn copy_files(
        files: &[PathBuf],
        state: &AutomationRunState,
        env: &dyn AutomationRunEnvironment,
    ) -> u64 {
        if files.len() == 1
            && let Some(first) = files.first()
            && state.kind_of(first) != AutomationFileKind::Image
        {
            return env.copy_media(first);
        }
        env.copy_images(files)
    }

    fn copy_text_guarded(
        text: &str,
        state: &mut AutomationRunState,
        env: &dyn AutomationRunEnvironment,
    ) -> bool {
        let untouched = state
            .own_pasteboard_change_count
            .is_none_or(|c| c == env.pasteboard_change_count());
        if !untouched {
            return false;
        }
        state.own_pasteboard_change_count = Some(env.copy_text(text));
        true
    }
}

// =============================================================================
// Automation Runner
// =============================================================================

pub struct AutomationRunResult {
    pub state: AutomationRunState,
    pub steps: Vec<AutomationStepRecord>,
    pub message: String,
    pub is_error: bool,
    pub outcome: AutomationRunOutcome,
}

impl AutomationRunResult {
    pub fn report(&self) -> AutomationRunReport {
        let output_files = self
            .state
            .payload
            .saved_file
            .as_ref()
            .map(|p| vec![p.clone()])
            .unwrap_or_else(|| self.state.files());
        AutomationRunReport {
            run_id: self.state.run_id,
            automation_id: self.state.automation.id,
            files: self.state.input_files.clone(),
            link: self.state.link_text.clone(),
            message: self.message.clone(),
            is_error: self.is_error,
            text: self.state.payload.text.clone(),
            output_files,
        }
    }
}

type FinishCallback = Box<dyn FnOnce(AutomationLaunchOutcome) + Send>;

struct PendingRun {
    automation: Automation,
    invocation: AutomationInvocation,
    expires_at: Option<DateTime<Utc>>,
    app: AutomationAppSnapshot,
    on_finish: Option<FinishCallback>,
}

enum RunSource<'a> {
    Capture,
    StandardCapture,
    Input(&'a AutomationInput),
}

enum ControlFlow {
    Next,
    Skip(usize),
    Stop,
    Cancel,
}

struct StepLoopResult {
    state: AutomationRunState,
    steps: Vec<AutomationStepRecord>,
    cancelled: bool,
    aborted: bool,
}

pub struct AutomationRunner {
    paths: SnapshottyPaths,
    environment: Arc<dyn AutomationRunEnvironment>,
    origin_tracker: Arc<AutomationFileOriginTracker>,
    pending_runs: Mutex<HashMap<Uuid, PendingRun>>,
    cancel_flags: Mutex<HashMap<Uuid, Arc<AtomicBool>>>,
    now_fn: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    frontmost_app_fn: Arc<dyn Fn() -> AutomationAppSnapshot + Send + Sync>,
}

impl AutomationRunner {
    pub const PENDING_LIFETIME_SECS: i64 = 30 * 60;

    #[allow(clippy::too_many_arguments)]
    pub fn new(paths: SnapshottyPaths, environment: Arc<dyn AutomationRunEnvironment>) -> Self {
        Self {
            paths,
            environment,
            origin_tracker: Arc::new(AutomationFileOriginTracker::default()),
            pending_runs: Mutex::new(HashMap::new()),
            cancel_flags: Mutex::new(HashMap::new()),
            now_fn: Arc::new(Utc::now),
            frontmost_app_fn: Arc::new(AutomationAppSnapshot::default),
        }
    }

    pub fn with_origin_tracker(mut self, tracker: Arc<AutomationFileOriginTracker>) -> Self {
        self.origin_tracker = tracker;
        self
    }

    pub fn with_clock<F>(mut self, now_fn: F) -> Self
    where
        F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
    {
        self.now_fn = Arc::new(now_fn);
        self
    }

    pub fn with_frontmost_app<F>(mut self, app_fn: F) -> Self
    where
        F: Fn() -> AutomationAppSnapshot + Send + Sync + 'static,
    {
        self.frontmost_app_fn = Arc::new(app_fn);
        self
    }

    pub fn origin_tracker(&self) -> &Arc<AutomationFileOriginTracker> {
        &self.origin_tracker
    }

    pub fn cancel(&self, run_id: Uuid) {
        if let Some(flag) = self.cancel_flags.lock().unwrap().get(&run_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn has_running_runs(&self) -> bool {
        !self.cancel_flags.lock().unwrap().is_empty()
    }

    // --- Capture-Sourced Lifecycle (`begin` / `note_capture_context` / `complete` / `abandon`) ---

    pub fn begin(
        &self,
        automation: Automation,
        invocation: AutomationInvocation,
        on_finish: Option<FinishCallback>,
    ) -> PostCaptureRouting {
        self.prune_stale_runs();
        let run_id = Uuid::new_v4();
        let started_at = (self.now_fn)();
        let is_recording = automation
            .capture_spec()
            .is_some_and(|s| s.mode.is_recording());
        let expires_at = if is_recording {
            None
        } else {
            Some(started_at + chrono::Duration::seconds(Self::PENDING_LIFETIME_SECS))
        };

        self.pending_runs.lock().unwrap().insert(
            run_id,
            PendingRun {
                automation,
                invocation,
                expires_at,
                app: (self.frontmost_app_fn)(),
                on_finish,
            },
        );
        PostCaptureRouting::Automation { run_id }
    }

    pub fn note_capture_context(
        &self,
        routing: PostCaptureRouting,
        capture_app: &AutomationAppSnapshot,
    ) {
        if let PostCaptureRouting::Automation { run_id } = routing
            && let Some(pending) = self.pending_runs.lock().unwrap().get_mut(&run_id)
        {
            pending.app = pending.app.merged(capture_app);
        }
    }

    pub fn abandon(&self, routing: PostCaptureRouting) {
        if let PostCaptureRouting::Automation { run_id } = routing
            && let Some(mut pending) = self.pending_runs.lock().unwrap().remove(&run_id)
            && let Some(cb) = pending.on_finish.take()
        {
            cb(AutomationLaunchOutcome::Cancelled);
        }
    }

    pub fn save_to_export_override(&self, routing: PostCaptureRouting) -> Option<bool> {
        let PostCaptureRouting::Automation { run_id } = routing else {
            return None;
        };
        self.pending_runs
            .lock()
            .unwrap()
            .get(&run_id)
            .and_then(|p| {
                p.automation
                    .capture_spec()
                    .map(|s| s.save_to_export_directory)
            })
    }

    pub fn pending_automation(&self, routing: PostCaptureRouting) -> Option<Automation> {
        let PostCaptureRouting::Automation { run_id } = routing else {
            return None;
        };
        self.pending_runs
            .lock()
            .unwrap()
            .get(&run_id)
            .map(|p| p.automation.clone())
    }

    pub fn complete(
        &self,
        run_id: Uuid,
        captured_paths: &[PathBuf],
    ) -> Option<AutomationRunResult> {
        self.origin_tracker.mark_written(captured_paths);
        let pending = self.pending_runs.lock().unwrap().remove(&run_id)?;
        let res = self.execute(
            &pending.automation,
            captured_paths,
            RunSource::Capture,
            run_id,
            pending.invocation,
            pending.app,
            false,
            None,
        );
        if let Some(cb) = pending.on_finish {
            match &res {
                Some(r) => cb(AutomationLaunchOutcome::Finished(r.report())),
                None => cb(AutomationLaunchOutcome::Cancelled),
            }
        }
        res
    }

    pub fn prune_stale_runs(&self) {
        let now = (self.now_fn)();
        let mut stale_callbacks = Vec::new();
        {
            let mut guard = self.pending_runs.lock().unwrap();
            let expired_ids: Vec<Uuid> = guard
                .iter()
                .filter(|(_, p)| p.expires_at.is_some_and(|exp| exp < now))
                .map(|(id, _)| *id)
                .collect();
            for id in expired_ids {
                if let Some(mut p) = guard.remove(&id)
                    && let Some(cb) = p.on_finish.take()
                {
                    stale_callbacks.push(cb);
                }
            }
        }
        for cb in stale_callbacks {
            cb(AutomationLaunchOutcome::Cancelled);
        }
    }

    // --- Direct & Input Runs ---

    pub fn run_capture(
        &self,
        automation: &Automation,
        files: &[PathBuf],
        invocation: AutomationInvocation,
        quiet: bool,
    ) -> Option<AutomationRunResult> {
        self.execute(
            automation,
            files,
            RunSource::Capture,
            Uuid::new_v4(),
            invocation,
            (self.frontmost_app_fn)(),
            quiet,
            None,
        )
    }

    pub fn run_input(
        &self,
        automation: &Automation,
        input: &AutomationInput,
        invocation: AutomationInvocation,
    ) -> Option<AutomationRunResult> {
        let front = (self.frontmost_app_fn)();
        let app = AutomationAppSnapshot {
            name: front.name,
            bundle_id: None,
            window_title: None,
        };
        self.execute(
            automation,
            &input.files,
            RunSource::Input(input),
            Uuid::new_v4(),
            invocation,
            app,
            false,
            None,
        )
    }

    /// Runs an M6 system default after-capture automation (`invocation = AfterCapture`).
    pub fn run_default(
        &self,
        automation: &Automation,
        capture_type: AfterCaptureType,
        files: &[PathBuf],
        pin_to_screen: bool,
        skip_quick_access: bool,
        environment_override: Option<&dyn AutomationRunEnvironment>,
    ) -> Option<AutomationRunResult> {
        let mut runtime = automation.migrated();
        if automation.needs_review {
            let matrix = AutomationSystemDefault::lenient_matrix(automation, capture_type);
            runtime = AutomationSystemDefault::make(capture_type, &matrix, Some(automation));
        }
        let quiet = !runtime.is_customized_system_default();
        runtime.steps = AutomationSystemDefault::runtime_steps(
            &runtime.steps,
            capture_type,
            pin_to_screen,
            skip_quick_access,
        );
        self.execute(
            &runtime,
            files,
            RunSource::StandardCapture,
            Uuid::new_v4(),
            AutomationInvocation::AfterCapture,
            (self.frontmost_app_fn)(),
            quiet,
            environment_override,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute(
        &self,
        snapshot: &Automation,
        files: &[PathBuf],
        source: RunSource<'_>,
        run_id: Uuid,
        invocation: AutomationInvocation,
        app: AutomationAppSnapshot,
        quiet: bool,
        env_override: Option<&dyn AutomationRunEnvironment>,
    ) -> Option<AutomationRunResult> {
        let env: &dyn AutomationRunEnvironment = env_override.unwrap_or(&*self.environment);
        let automation = snapshot.migrated();
        let existing: Vec<PathBuf> = files.iter().filter(|p| p.exists()).cloned().collect();
        if existing.is_empty() {
            return None;
        }

        let started_at = (self.now_fn)();
        let context = AutomationRunContext {
            run_id,
            automation_id: automation.id,
            automation_name: automation.display_name().to_string(),
            invocation,
            started_at,
            app_name: app.name,
            window_title: app.window_title,
            bundle_id: app.bundle_id,
            capture_mode: match source {
                RunSource::Capture => automation.capture_spec().map(|s| s.mode),
                _ => None,
            },
            working_directory: AutomationRunContext::working_directory_for(&self.paths, run_id),
        };

        let input_files: Vec<AutomationFile> = existing
            .iter()
            .map(|p| {
                AutomationFile::new(
                    p.clone(),
                    AutomationFileKind::of(p).unwrap_or(AutomationFileKind::Image),
                )
            })
            .collect();

        let mut state =
            AutomationRunState::new(run_id, automation.clone(), input_files.clone(), context);

        let records_history = match source {
            RunSource::Capture | RunSource::StandardCapture => {
                if !automation.contains_step(AutomationStepKind::ApplyCanvasPreset) {
                    for file in &input_files {
                        if file.kind == AutomationFileKind::Image
                            && let Some(sd) = env.prepare_screenshot(&file.path)
                        {
                            state.session_data.insert(file.path.clone(), sd);
                        }
                    }
                }
                true
            }
            RunSource::Input(input) => {
                if let Some(qa_id) = input.source_quick_access_item_id
                    && let Some(primary) = state.primary_file()
                {
                    state.quick_access_item_ids.insert(primary, qa_id);
                }
                !input.is_already_in_history
            }
        };

        if !quiet {
            env.run_did_update(AutomationRunUpdate::Started {
                run_id,
                name: automation.display_name().to_string(),
            });
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.cancel_flags
            .lock()
            .unwrap()
            .insert(run_id, Arc::clone(&cancel_flag));

        let finished = self.run_steps(
            &automation.steps,
            state,
            &[automation.id],
            env,
            &cancel_flag,
        );

        self.cancel_flags.lock().unwrap().remove(&run_id);

        let mut state = finished.state;
        let steps = finished.steps;

        if records_history {
            for file in &input_files {
                env.record_history(&file.path, file.kind);
            }
        }

        if invocation.is_external() && state.payload.saved_file.is_none() {
            let final_files = state.files();
            state.retain(&final_files);
        }
        Self::clean_up_working_directory(&state);

        let leaves: Vec<AutomationStepRecord> = steps
            .iter()
            .flat_map(AutomationStepRecord::leaves)
            .collect();
        let outcome = Self::compute_outcome(&leaves, finished.cancelled);
        let (message, is_error) = Self::outcome_message(&state, &leaves, finished.cancelled);

        if !finished.cancelled && (state.wants_notification || is_error) {
            let notif_ctx = AutomationNotificationContext {
                outcome: if is_error {
                    AutomationNotificationOutcome::Failed
                } else {
                    AutomationNotificationOutcome::Succeeded
                },
                automation_id: automation.id,
                input_files: state.input_files.clone(),
                link: state.payload.link.clone(),
                saved_file: state.payload.saved_file.clone(),
            };
            env.notify(
                automation.display_name(),
                &message,
                is_error,
                Some(&notif_ctx),
            );
        }

        if !quiet {
            env.run_did_update(AutomationRunUpdate::Finished { run_id });
        }

        let duration_ms = ((self.now_fn)() - started_at).num_milliseconds().max(0) as u64;

        let secret_refs: Vec<&str> = state.secret_values.iter().map(String::as_str).collect();
        let masked_steps: Vec<AutomationStepRecord> = steps
            .into_iter()
            .map(|mut s| {
                if let Some(err) = &s.error {
                    s.error = Some(AutomationSecretStore::mask(
                        err,
                        secret_refs.iter().copied(),
                    ));
                }
                s
            })
            .collect();
        let masked_message = AutomationSecretStore::mask(&message, secret_refs.iter().copied());

        if !quiet || outcome != AutomationRunOutcome::Succeeded {
            let masked_warnings = state
                .warnings
                .iter()
                .map(|w| AutomationSecretStore::mask(w, secret_refs.iter().copied()))
                .collect();
            let masked_text = state
                .payload
                .text
                .as_deref()
                .map(|t| AutomationSecretStore::mask(t, secret_refs.iter().copied()));
            let masked_link = state
                .payload
                .link
                .as_deref()
                .map(|l| AutomationSecretStore::mask(l, secret_refs.iter().copied()));

            env.record_run(AutomationRunRecord::new(
                run_id,
                automation.id,
                automation.display_name().to_string(),
                invocation.raw_value().to_string(),
                started_at,
                duration_ms,
                outcome,
                masked_steps.clone(),
                state
                    .input_files
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                masked_link,
                masked_text,
                state
                    .payload
                    .saved_file
                    .as_ref()
                    .map(|p| vec![p.to_string_lossy().into_owned()])
                    .unwrap_or_default(),
                masked_warnings,
            ));
        }

        Some(AutomationRunResult {
            state,
            steps: masked_steps,
            message: masked_message,
            is_error,
            outcome,
        })
    }

    fn run_steps(
        &self,
        steps: &[AutomationStep],
        mut state: AutomationRunState,
        chain: &[Uuid],
        env: &dyn AutomationRunEnvironment,
        cancel_flag: &AtomicBool,
    ) -> StepLoopResult {
        let mut records = Vec::new();
        let mut cancelled = false;
        let mut aborted = false;
        let run_id = state.run_id;
        let mut skip_through: Option<usize> = None;

        for (index, step) in steps.iter().enumerate() {
            if !step.enabled {
                continue;
            }
            if cancel_flag.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            if skip_through.is_some_and(|st| index <= st) {
                let mut rec =
                    AutomationStepRecord::new(step.kind_label(), 0, AutomationStepStatus::Skipped);
                rec.detail = Some("Skipped by condition".to_string());
                records.push(rec);
                continue;
            }
            let Some(action) = step.action() else {
                records.push(AutomationStepRecord::new(
                    step.kind_label(),
                    0,
                    AutomationStepStatus::Skipped,
                ));
                continue;
            };

            if action.kind().is_control() {
                env.run_did_update(AutomationRunUpdate::Step {
                    run_id,
                    title: action.kind().display_name().to_string(),
                });
                let step_start = (self.now_fn)();
                let (mut record, flow) =
                    match self.run_control(action, &mut state, chain, env, cancel_flag) {
                        Ok(pair) => pair,
                        Err(err) => {
                            let secrets: Vec<&str> =
                                state.secret_values.iter().map(String::as_str).collect();
                            let masked = AutomationSecretStore::mask(&err.to_string(), secrets);
                            let mut rec = AutomationStepRecord::new(
                                action.kind().raw_value(),
                                0,
                                AutomationStepStatus::Failed,
                            );
                            rec.error = Some(masked);
                            (rec, ControlFlow::Next)
                        }
                    };
                record.duration_ms =
                    ((self.now_fn)() - step_start).num_milliseconds().max(0) as u64;
                let failed = record.status == AutomationStepStatus::Failed;
                records.push(record);

                if matches!(flow, ControlFlow::Cancel) {
                    cancelled = true;
                    break;
                }
                if failed && step.on_failure == AutomationFailurePolicy::Stop {
                    aborted = true;
                    break;
                }
                match flow {
                    ControlFlow::Stop => break,
                    ControlFlow::Skip(count) => skip_through = Some(index + count),
                    ControlFlow::Next | ControlFlow::Cancel => {}
                }
                continue;
            }

            let accepted = step_accepts(action);
            let step_files: Vec<PathBuf> = state
                .payload
                .files
                .iter()
                .filter(|f| accepted.contains(&AutomationPayloadKind::from(f.kind)))
                .map(|f| f.path.clone())
                .collect();
            let non_file_kinds: BTreeSet<AutomationPayloadKind> = state
                .payload
                .kinds()
                .difference(&AutomationPayloadKind::files())
                .copied()
                .collect();
            let has_other_input = !accepted.is_disjoint(&non_file_kinds);

            if step_files.is_empty() && !has_other_input {
                records.push(AutomationStepRecord::new(
                    action.kind().raw_value(),
                    0,
                    AutomationStepStatus::Skipped,
                ));
                continue;
            }

            env.run_did_update(AutomationRunUpdate::Step {
                run_id,
                title: action.kind().display_name().to_string(),
            });
            let step_start = (self.now_fn)();
            state.step_detail = None;

            match self.execute_action(action, &step_files, &mut state, env, cancel_flag) {
                Ok(()) => {
                    let dur = ((self.now_fn)() - step_start).num_milliseconds().max(0) as u64;
                    let mut rec = AutomationStepRecord::new(
                        action.kind().raw_value(),
                        dur,
                        AutomationStepStatus::Succeeded,
                    );
                    rec.detail = state.step_detail.take();
                    records.push(rec);
                }
                Err(err) => {
                    let dur = ((self.now_fn)() - step_start).num_milliseconds().max(0) as u64;
                    if err == AutomationStepError::Cancelled || cancel_flag.load(Ordering::Relaxed)
                    {
                        cancelled = true;
                        records.push(AutomationStepRecord::new(
                            action.kind().raw_value(),
                            dur,
                            AutomationStepStatus::Skipped,
                        ));
                        break;
                    }
                    let secrets: Vec<&str> =
                        state.secret_values.iter().map(String::as_str).collect();
                    let masked = AutomationSecretStore::mask(&err.to_string(), secrets);
                    let mut rec = AutomationStepRecord::new(
                        action.kind().raw_value(),
                        dur,
                        AutomationStepStatus::Failed,
                    );
                    rec.error = Some(masked.clone());
                    records.push(rec);

                    if matches!(
                        action.kind(),
                        AutomationStepKind::Upload | AutomationStepKind::UploadAndCopyLink
                    ) {
                        state.upload_failure =
                            Some(if err == AutomationStepError::CloudNotConfigured {
                                AutomationUploadFailure::NotConfigured
                            } else {
                                AutomationUploadFailure::Failed(masked)
                            });
                        Self::apply_upload_fallback(&mut state, env);
                    }
                    if step.on_failure == AutomationFailurePolicy::Stop {
                        aborted = true;
                        break;
                    }
                }
            }
        }

        StepLoopResult {
            state,
            steps: records,
            cancelled,
            aborted,
        }
    }

    fn run_control(
        &self,
        action: &AutomationStepAction,
        state: &mut AutomationRunState,
        chain: &[Uuid],
        env: &dyn AutomationRunEnvironment,
        cancel_flag: &AtomicBool,
    ) -> Result<(AutomationStepRecord, ControlFlow), AutomationStepError> {
        let kind_str = action.kind().raw_value();
        match action {
            AutomationStepAction::Condition(cfg) => {
                if AutomationConditionEvaluator::evaluate(cfg, state) {
                    let mut rec =
                        AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded);
                    rec.detail = Some("Condition met".to_string());
                    return Ok((rec, ControlFlow::Next));
                }
                let mut rec =
                    AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded);
                rec.detail = Some("Condition not met".to_string());
                match cfg.otherwise {
                    AutomationConditionOtherwise::Stop => Ok((rec, ControlFlow::Stop)),
                    AutomationConditionOtherwise::Skip(n) => Ok((rec, ControlFlow::Skip(n))),
                }
            }
            AutomationStepAction::Stop => Ok((
                AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded),
                ControlFlow::Stop,
            )),
            AutomationStepAction::RunAutomation(cfg) => {
                let target_id = cfg.automation_id.ok_or_else(|| {
                    AutomationStepError::AutomationUnavailable("Unknown Automation".into())
                })?;
                self.run_nested(
                    target_id,
                    kind_str,
                    state,
                    chain,
                    env,
                    cancel_flag,
                    ControlFlow::Next,
                )
            }
            AutomationStepAction::Ask(cfg) => {
                let mut choices = Vec::new();
                for choice in &cfg.choices {
                    match choice {
                        AutomationAskChoice::Automation(id) => {
                            let Some(target) = env.automation(*id) else {
                                continue;
                            };
                            if !target.enabled
                                || target.needs_review
                                || target.has_unsupported_source()
                                || chain.contains(id)
                            {
                                continue;
                            }
                            choices.push(AutomationPickerChoice {
                                value: AutomationPickerChoiceValue::Automation(*id),
                                title: target.display_name().to_string(),
                                symbol: target.symbol.clone().unwrap_or_else(|| "bolt".to_string()),
                            });
                        }
                        AutomationAskChoice::ContinueRun => {
                            choices.push(AutomationPickerChoice {
                                value: AutomationPickerChoiceValue::ContinueRun,
                                title: "Continue".to_string(),
                                symbol: "arrow.down.circle".to_string(),
                            });
                        }
                        AutomationAskChoice::StopRun => {
                            choices.push(AutomationPickerChoice {
                                value: AutomationPickerChoiceValue::StopRun,
                                title: "Stop Here".to_string(),
                                symbol: "stop.circle".to_string(),
                            });
                        }
                    }
                }
                if choices.is_empty() {
                    return Err(AutomationStepError::NoChoices);
                }
                let title = if cfg.prompt.trim().is_empty() {
                    state.context.automation_name.clone()
                } else {
                    cfg.prompt.clone()
                };
                let thumb = state
                    .payload
                    .files
                    .iter()
                    .find(|f| f.kind == AutomationFileKind::Image)
                    .map(|f| f.path.clone());

                let Some(picked) = env.pick(&title, thumb.as_deref(), &choices) else {
                    // Never lose a fresh capture when the user cancels the Ask picker.
                    if (state.context.capture_mode.is_some()
                        || state.context.invocation == AutomationInvocation::AfterCapture)
                        && state.quick_access_item_ids.is_empty()
                        && !state.did_copy_image
                        && let Some(orig) = state.input_files.first().cloned()
                        && let Some(qa_id) = env.show_quick_access(
                            &orig,
                            AutomationFileKind::of(&orig).unwrap_or(AutomationFileKind::Image),
                            state.session_data.get(&orig),
                        )
                    {
                        state.quick_access_item_ids.insert(orig, qa_id);
                    }
                    let mut rec =
                        AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Skipped);
                    rec.detail = Some("Choice cancelled".to_string());
                    return Ok((rec, ControlFlow::Cancel));
                };

                match picked.value {
                    AutomationPickerChoiceValue::ContinueRun => {
                        let mut rec =
                            AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded);
                        rec.detail = Some(picked.title);
                        Ok((rec, ControlFlow::Next))
                    }
                    AutomationPickerChoiceValue::StopRun => {
                        let mut rec =
                            AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded);
                        rec.detail = Some(picked.title);
                        Ok((rec, ControlFlow::Stop))
                    }
                    AutomationPickerChoiceValue::Automation(id) => self.run_nested(
                        id,
                        kind_str,
                        state,
                        chain,
                        env,
                        cancel_flag,
                        ControlFlow::Stop,
                    ),
                }
            }
            _ => Ok((
                AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Skipped),
                ControlFlow::Next,
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_nested(
        &self,
        target_id: Uuid,
        kind_str: &str,
        state: &mut AutomationRunState,
        chain: &[Uuid],
        env: &dyn AutomationRunEnvironment,
        cancel_flag: &AtomicBool,
        then_flow: ControlFlow,
    ) -> Result<(AutomationStepRecord, ControlFlow), AutomationStepError> {
        let target = env.automation(target_id).ok_or_else(|| {
            AutomationStepError::AutomationUnavailable("Unknown Automation".into())
        })?;
        if !target.enabled || target.needs_review || target.has_unsupported_source() {
            return Err(AutomationStepError::AutomationUnavailable(
                target.display_name().to_string(),
            ));
        }
        if chain.contains(&target_id) || chain.len() > AutomationControlLimits::MAX_DEPTH {
            return Err(AutomationStepError::RecursionLimit);
        }
        if target.contains_code_steps() {
            if !env.allows_code_steps() {
                return Err(AutomationStepError::CodeStepsDisabled);
            }
            let inv = state.context.invocation;
            if matches!(
                inv,
                AutomationInvocation::UrlScheme | AutomationInvocation::AppIntent
            ) && !state.automation.allow_external_code
            {
                return Err(AutomationStepError::CodeStepsDisabled);
            }
            if inv.hands_in_foreign_content() {
                return Err(AutomationStepError::CodeStepsDisabled);
            }
        }

        let mut next_chain = chain.to_vec();
        next_chain.push(target_id);
        let taken_state = std::mem::replace(
            state,
            AutomationRunState::new(
                Uuid::nil(),
                target.clone(),
                Vec::new(),
                AutomationRunContext {
                    run_id: Uuid::nil(),
                    automation_id: Uuid::nil(),
                    automation_name: String::new(),
                    invocation: AutomationInvocation::Hotkey,
                    started_at: Utc::now(),
                    app_name: None,
                    window_title: None,
                    bundle_id: None,
                    capture_mode: None,
                    working_directory: PathBuf::new(),
                },
            ),
        );

        let nested = self.run_steps(
            &target.migrated().steps,
            taken_state,
            &next_chain,
            env,
            cancel_flag,
        );
        *state = nested.state;

        let target_name = target.display_name().to_string();
        if nested.cancelled {
            let mut rec = AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Skipped);
            rec.detail = Some(target_name);
            rec.children = Some(nested.steps);
            return Ok((rec, ControlFlow::Cancel));
        }
        if nested.aborted {
            let err_msg = nested
                .steps
                .iter()
                .flat_map(AutomationStepRecord::leaves)
                .find(|r| r.status == AutomationStepStatus::Failed)
                .and_then(|r| r.error);
            let mut rec = AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Failed);
            rec.error = err_msg;
            rec.detail = Some(target_name);
            rec.children = Some(nested.steps);
            return Ok((rec, then_flow));
        }

        let mut rec = AutomationStepRecord::new(kind_str, 0, AutomationStepStatus::Succeeded);
        rec.detail = Some(target_name);
        rec.children = Some(nested.steps);
        Ok((rec, then_flow))
    }

    fn execute_action(
        &self,
        action: &AutomationStepAction,
        files: &[PathBuf],
        state: &mut AutomationRunState,
        env: &dyn AutomationRunEnvironment,
        cancel_flag: &AtomicBool,
    ) -> Result<(), AutomationStepError> {
        match action {
            AutomationStepAction::CopyImage | AutomationStepAction::CopyFile => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                state.own_pasteboard_change_count =
                    Some(AutomationStepCopy::copy_files(files, state, env));
                state.did_copy_image = true;
                state.retain(files);
                let all_img = files
                    .iter()
                    .all(|f| state.kind_of(f) == AutomationFileKind::Image);
                state.last_delivery = Some(if all_img {
                    AutomationDelivery::ImageCopied
                } else {
                    AutomationDelivery::FileCopied
                });
                Ok(())
            }

            AutomationStepAction::ShowQuickAccess => {
                for file in files {
                    if state.quick_access_item_ids.contains_key(file) {
                        continue;
                    }
                    let kind = state.kind_of(file);
                    let sd = state.session_data.get(file);
                    if let Some(item_id) = env.show_quick_access(file, kind, sd) {
                        state.quick_access_item_ids.insert(file.clone(), item_id);
                        state.retain(std::slice::from_ref(file));
                        if state.primary_file().as_ref() == Some(file)
                            && let Some(res) = &state.upload_result
                        {
                            env.set_cloud_link(item_id, res);
                        }
                    }
                }
                Ok(())
            }

            AutomationStepAction::OpenAnnotate => {
                let file = files.first().ok_or(AutomationStepError::NoFile)?;
                state.retain(std::slice::from_ref(file));
                env.open_annotate(
                    file,
                    state.quick_access_item_ids.get(file).copied(),
                    state.session_data.get(file),
                );
                Ok(())
            }

            AutomationStepAction::Notify => {
                state.wants_notification = true;
                Ok(())
            }

            AutomationStepAction::UploadAndCopyLink(fmt) => {
                self.execute_action(
                    &AutomationStepAction::Upload(AutomationUploadConfig::default()),
                    files,
                    state,
                    env,
                    cancel_flag,
                )?;
                self.execute_action(
                    &AutomationStepAction::CopyLink(AutomationLinkTemplate::from_legacy(*fmt)),
                    files,
                    state,
                    env,
                    cancel_flag,
                )
            }

            AutomationStepAction::ApplyCanvasPreset(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                for file in files {
                    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("png");
                    let dest = state
                        .context
                        .make_working_file(&state.working_base_name(file), ext)
                        .map_err(|_| AutomationStepError::RenderFailed)?;
                    let session = env.apply_canvas_preset(cfg.preset_id, file, &dest)?;
                    if dest.exists() {
                        state.replace(file, dest.clone(), AutomationFileKind::Image);
                        if let Some(sd) = session {
                            state.session_data.insert(dest, sd);
                        }
                    }
                }
                Ok(())
            }

            AutomationStepAction::Resize(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                fs::create_dir_all(&state.context.working_directory)
                    .map_err(|_| AutomationStepError::RenderFailed)?;
                for file in files {
                    let base = state.working_base_name(file);
                    let res = AutomationImageTransforms::resize(
                        file,
                        cfg,
                        &state.context.working_directory,
                        &base,
                    )?;
                    state.replace(file, res.path, AutomationFileKind::Image);
                    if res.fell_back_to_png {
                        state
                            .warnings
                            .push("Requested format unavailable; wrote PNG instead".to_string());
                    }
                }
                Ok(())
            }

            AutomationStepAction::Convert(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                let settings = if let Some(name) = &cfg.optimize_preset {
                    env.optimize_settings(name).ok_or_else(|| {
                        AutomationStepError::Failed(format!(
                            "Optimize preset \"{name}\" does not exist"
                        ))
                    })?
                } else {
                    cfg.optimize_settings()
                };
                fs::create_dir_all(&state.context.working_directory)
                    .map_err(|_| AutomationStepError::RenderFailed)?;
                for file in files {
                    let base = state.working_base_name(file);
                    let res = AutomationImageTransforms::convert(
                        file,
                        &settings,
                        &state.context.working_directory,
                        &base,
                    )?;
                    if cancel_flag.load(Ordering::Relaxed) {
                        return Err(AutomationStepError::Cancelled);
                    }
                    state.replace(file, res.path, AutomationFileKind::Image);
                    if res.fell_back_to_png {
                        state
                            .warnings
                            .push("Requested format unavailable; wrote PNG instead".to_string());
                    }
                    if res.exceeds_file_size_limit {
                        state
                            .warnings
                            .push("Converted image still exceeds target file size".to_string());
                    }
                }
                Ok(())
            }

            AutomationStepAction::StripMetadata => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                fs::create_dir_all(&state.context.working_directory)
                    .map_err(|_| AutomationStepError::RenderFailed)?;
                for file in files {
                    let base = state.working_base_name(file);
                    let res = AutomationImageTransforms::strip_metadata(
                        file,
                        &state.context.working_directory,
                        &base,
                    )?;
                    state.replace(file, res.path, AutomationFileKind::Image);
                }
                Ok(())
            }

            AutomationStepAction::Ocr(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                let mut texts = Vec::new();
                for file in files {
                    let text = env.recognize_text(file, cfg)?;
                    if cancel_flag.load(Ordering::Relaxed) {
                        return Err(AutomationStepError::Cancelled);
                    }
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                }
                if texts.is_empty() {
                    return Err(AutomationStepError::NoTextFound);
                }
                state.payload.text = Some(texts.join("\n\n"));
                Ok(())
            }

            AutomationStepAction::Translate(cfg) => {
                let text = state
                    .payload
                    .text
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .ok_or(AutomationStepError::NoText)?
                    .to_string();
                let translated = env.translate(&text, cfg.target_language.as_deref())?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(AutomationStepError::Cancelled);
                }
                state.payload.text = Some(translated);
                Ok(())
            }

            AutomationStepAction::ConvertToGif(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                for file in files {
                    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
                    let clone = state
                        .context
                        .make_working_file(&state.working_base_name(file), ext)
                        .map_err(|_| AutomationStepError::RenderFailed)?;
                    fs::copy(file, &clone).map_err(|_| AutomationStepError::NoFile)?;
                    let gif_res = env.convert_to_gif(&clone, cfg);
                    let _ = fs::remove_file(&clone);
                    let gif_path = gif_res?;
                    if cancel_flag.load(Ordering::Relaxed) {
                        return Err(AutomationStepError::Cancelled);
                    }
                    state.replace(file, gif_path, AutomationFileKind::Gif);
                }
                Ok(())
            }

            AutomationStepAction::Upload(cfg) => {
                if !env.is_upload_configured(cfg.destination) {
                    return Err(if cfg.destination == AutomationUploadDestination::Default {
                        AutomationStepError::CloudNotConfigured
                    } else {
                        AutomationStepError::UploaderMissing
                    });
                }
                let file = files.first().ok_or(AutomationStepError::NoFile)?;
                let res = env.upload(file, cfg.destination)?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(AutomationStepError::Cancelled);
                }
                state.payload.link = Some(res.public_url.clone());
                state.link_text = Some(res.public_url.clone());
                state.last_delivery = Some(AutomationDelivery::LinkReady);
                if let Some(&qa_id) = state.quick_access_item_ids.get(file) {
                    env.set_cloud_link(qa_id, &res);
                }
                state.upload_result = Some(res);
                Ok(())
            }

            AutomationStepAction::CopyLink(tpl) => {
                let link = state
                    .payload
                    .link
                    .as_ref()
                    .ok_or(AutomationStepError::NoLink)?
                    .clone();
                let formatted = match tpl.style {
                    AutomationLinkStyle::Url => link,
                    AutomationLinkStyle::Markdown => {
                        if let Some(primary) = state.primary_file() {
                            let fname = primary
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("capture.png");
                            let is_img = state.kind_of(&primary) != AutomationFileKind::Video;
                            CloudShareService::format_link_with_media_kind(
                                &CloudLinkFormat::Markdown,
                                &link,
                                fname,
                                is_img,
                            )
                        } else {
                            format!("[link]({link})")
                        }
                    }
                    AutomationLinkStyle::Html => state
                        .variables()
                        .render(tpl.template(), AutomationEscape::Html),
                    AutomationLinkStyle::Bbcode | AutomationLinkStyle::Custom => state
                        .variables()
                        .render(tpl.template(), AutomationEscape::None),
                };
                state.link_text = Some(formatted.clone());
                if AutomationStepCopy::copy_text_guarded(&formatted, state, env) {
                    state.did_copy_link = true;
                    state.last_delivery = Some(AutomationDelivery::LinkCopied);
                } else {
                    state.last_delivery = Some(AutomationDelivery::LinkReady);
                }
                Ok(())
            }

            AutomationStepAction::CopyText(tpl) => {
                if tpl.uses_text() && state.payload.text.is_none() {
                    return Err(AutomationStepError::NoText);
                }
                let rendered = state
                    .variables()
                    .render(&tpl.template, AutomationEscape::None);
                if AutomationStepCopy::copy_text_guarded(&rendered, state, env) {
                    state.did_copy_text = true;
                    state.last_delivery = Some(AutomationDelivery::TextCopied);
                }
                Ok(())
            }

            AutomationStepAction::SaveToFolder(cfg) => {
                let f_ref = cfg.folder.ok_or(AutomationStepError::FolderUnavailable)?;
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                let folder = env.resolve_folder(f_ref)?;
                let protected: BTreeSet<PathBuf> = state
                    .payload
                    .files
                    .iter()
                    .map(|f| normalize_lexical(&f.original))
                    .chain(state.input_files.iter().map(|p| normalize_lexical(p)))
                    .collect();

                let mut last_saved: Option<PathBuf> = None;
                for (index, file) in files.iter().enumerate() {
                    let mut vars = state.variables();
                    vars.set(
                        "{file.name}",
                        file.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                    );
                    vars.set(
                        "{file.basename}",
                        file.file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                    );
                    vars.set(
                        "{file.ext}",
                        file.extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default(),
                    );

                    let raw_rendered = vars.render(&cfg.name_template, AutomationEscape::None);
                    let mut stem = sanitize_relative_stem(&raw_rendered).unwrap_or_else(|| {
                        PathBuf::from(
                            file.file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Snapshotty"),
                        )
                    });
                    if files.len() > 1 {
                        let s_name = stem
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Snapshotty");
                        let suffixed = format!("{s_name}_{}", index + 1);
                        if let Some(parent) = stem.parent().filter(|p| !p.as_os_str().is_empty()) {
                            stem = parent.join(suffixed);
                        } else {
                            stem = PathBuf::from(suffixed);
                        }
                    }

                    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("png");
                    let direct_target = folder.join(format!("{}.{ext}", stem.display()));
                    let norm_folder = normalize_lexical(&folder);
                    let norm_target = normalize_lexical(&direct_target);
                    if !norm_target.starts_with(&norm_folder) {
                        return Err(AutomationStepError::FolderUnavailable);
                    }

                    let mut conflict = cfg.conflict;
                    if conflict == AutomationConflictPolicy::Overwrite
                        && protected.contains(&norm_target)
                    {
                        conflict = AutomationConflictPolicy::Uniquify;
                    }

                    let destination = match conflict {
                        AutomationConflictPolicy::Overwrite => {
                            if let Some(parent) = direct_target.parent() {
                                fs::create_dir_all(parent)
                                    .map_err(|_| AutomationStepError::FolderUnavailable)?;
                            }
                            direct_target
                        }
                        AutomationConflictPolicy::Uniquify => {
                            let dest =
                                CaptureOutputNaming::make_unique_file_path(&folder, &stem, ext);
                            if let Some(parent) = dest.parent() {
                                fs::create_dir_all(parent)
                                    .map_err(|_| AutomationStepError::FolderUnavailable)?;
                            }
                            dest
                        }
                    };

                    // Mark BEFORE writing so `folderWatch` never loops on Snapshotty's own output!
                    self.origin_tracker
                        .mark_written(std::slice::from_ref(&destination));

                    if conflict == AutomationConflictPolicy::Overwrite && destination.exists() {
                        let staging = destination.with_file_name(format!(
                            ".snapshotty-{}-{}",
                            Uuid::new_v4(),
                            destination
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("tmp")
                        ));
                        fs::copy(file, &staging).map_err(|e| {
                            AutomationStepError::Failed(format!("Failed to stage copy: {e}"))
                        })?;
                        fs::rename(&staging, &destination).map_err(|e| {
                            let _ = fs::remove_file(&staging);
                            AutomationStepError::Failed(format!("Failed to replace file: {e}"))
                        })?;
                    } else {
                        fs::copy(file, &destination).map_err(|e| {
                            AutomationStepError::Failed(format!("Failed to copy file: {e}"))
                        })?;
                    }
                    last_saved = Some(destination);
                }

                if let Some(saved) = last_saved {
                    state.payload.saved_file = Some(saved.clone());
                    state.payload.saved_folder = Some(folder);
                    state.last_delivery = Some(AutomationDelivery::Saved(saved));
                }
                Ok(())
            }

            AutomationStepAction::Reveal => {
                if let Some(saved) = &state.payload.saved_file {
                    env.reveal(std::slice::from_ref(saved));
                    return Ok(());
                }
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                let originals: Vec<PathBuf> = files
                    .iter()
                    .map(|f| {
                        state
                            .payload
                            .files
                            .iter()
                            .find(|pf| &pf.path == f)
                            .map(|pf| pf.original.clone())
                            .unwrap_or_else(|| f.clone())
                    })
                    .collect();
                env.reveal(&originals);
                Ok(())
            }

            AutomationStepAction::Pin => {
                let file = files.first().ok_or(AutomationStepError::NoFile)?;
                if !env.pin(file) {
                    return Err(AutomationStepError::Failed(
                        "Could not pin screenshot".into(),
                    ));
                }
                state.retain(std::slice::from_ref(file));
                Ok(())
            }

            AutomationStepAction::Webhook(cfg) => {
                self.run_webhook(cfg, files, state, env, cancel_flag)
            }

            AutomationStepAction::RunScript(cfg) => {
                if !env.allows_code_steps() {
                    return Err(AutomationStepError::CodeStepsDisabled);
                }
                if cfg.script.trim().is_empty() {
                    return Err(AutomationStepError::Failed("Script is empty".into()));
                }
                fs::create_dir_all(&state.context.working_directory)
                    .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                let req = AutomationScriptInvocation::request(
                    cfg,
                    &state.files(),
                    AutomationScriptInvocation::variables(state),
                    &state.context.working_directory,
                );
                let outcome = env.run_process(&req, Some(cancel_flag))?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(AutomationStepError::Cancelled);
                }
                AutomationScriptInvocation::check(&outcome, cfg.clamped_timeout())?;

                match cfg.output {
                    AutomationScriptOutput::Ignore => {}
                    AutomationScriptOutput::Text => {
                        let out_txt = outcome.stdout_text();
                        let trimmed = out_txt.trim();
                        if trimmed.is_empty() {
                            return Err(AutomationStepError::NoTextFound);
                        }
                        state.payload.text = Some(trimmed.to_string());
                    }
                    AutomationScriptOutput::Link => {
                        let out_txt = outcome.stdout_text();
                        let line = out_txt.lines().next().unwrap_or("").trim();
                        if !AutomationWebhookPolicy::is_web_url(line) {
                            return Err(AutomationStepError::NoLink);
                        }
                        state.payload.link = Some(line.to_string());
                        state.link_text = Some(line.to_string());
                        state.last_delivery = Some(AutomationDelivery::LinkReady);
                    }
                    AutomationScriptOutput::File => {
                        let out_txt = outcome.stdout_text();
                        let line = out_txt.lines().last().unwrap_or("");
                        let out_file = AutomationScriptInvocation::output_file(
                            line,
                            &state.context.working_directory,
                        )?;
                        AutomationScriptInvocation::adopt(out_file, state)?;
                    }
                }
                Ok(())
            }

            AutomationStepAction::RunShortcut(cfg) => {
                if !env.allows_code_steps() {
                    return Err(AutomationStepError::CodeStepsDisabled);
                }
                let name = cfg.trimmed_name();
                if name.is_empty() {
                    return Err(AutomationStepError::ShortcutNotFound(String::new()));
                }
                fs::create_dir_all(&state.context.working_directory)
                    .map_err(|e| AutomationStepError::Failed(e.to_string()))?;

                let mut args = vec!["run".to_string(), name.to_string()];
                match cfg.input {
                    AutomationShortcutInput::File => {
                        let f = files.first().ok_or(AutomationStepError::NoFile)?;
                        args.push("--input-path".into());
                        args.push(f.to_string_lossy().into_owned());
                    }
                    AutomationShortcutInput::Text => {
                        let txt = state
                            .payload
                            .text
                            .as_ref()
                            .ok_or(AutomationStepError::NoText)?;
                        let in_path = state
                            .context
                            .make_working_file("shortcut-input", "txt")
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        fs::write(&in_path, txt.as_bytes())
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        args.push("--input-path".into());
                        args.push(in_path.to_string_lossy().into_owned());
                    }
                    AutomationShortcutInput::Link => {
                        let lnk = state
                            .payload
                            .link
                            .as_ref()
                            .ok_or(AutomationStepError::NoLink)?;
                        let in_path = state
                            .context
                            .make_working_file("shortcut-input", "txt")
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        fs::write(&in_path, lnk.as_bytes())
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        args.push("--input-path".into());
                        args.push(in_path.to_string_lossy().into_owned());
                    }
                    AutomationShortcutInput::None => {}
                }

                let mut output_path: Option<PathBuf> = None;
                match cfg.output {
                    AutomationShortcutOutput::Ignore => {}
                    AutomationShortcutOutput::Text => {
                        let out_p = state
                            .context
                            .make_working_file("shortcut-output", "txt")
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        args.push("--output-path".into());
                        args.push(out_p.to_string_lossy().into_owned());
                        output_path = Some(out_p);
                    }
                    AutomationShortcutOutput::File => {
                        let ext = state
                            .primary_file()
                            .and_then(|p| {
                                p.extension()
                                    .and_then(|e| e.to_str())
                                    .map(ToString::to_string)
                            })
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "png".to_string());
                        let out_p = state
                            .context
                            .make_working_file("shortcut-output", &ext)
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                        args.push("--output-path".into());
                        args.push(out_p.to_string_lossy().into_owned());
                        output_path = Some(out_p);
                    }
                }

                let req = ProcessRequest {
                    executable: PathBuf::from("/usr/bin/shortcuts"),
                    arguments: args,
                    environment: ProcessRunner::base_environment(),
                    current_directory: Some(state.context.working_directory.clone()),
                    timeout: Duration::from_secs_f64(cfg.clamped_timeout()),
                    stdin_data: None,
                };
                let outcome = env.run_process(&req, Some(cancel_flag))?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(AutomationStepError::Cancelled);
                }
                if outcome.timed_out {
                    return Err(AutomationStepError::TimedOut(cfg.clamped_timeout() as u64));
                }
                if outcome.status != 0 {
                    let stderr = outcome.stderr_text();
                    let lower = stderr.to_lowercase();
                    if lower.contains("not found")
                        || lower.contains("couldn't find")
                        || lower.contains("couldn’t find")
                        || lower.contains("no shortcut")
                    {
                        return Err(AutomationStepError::ShortcutNotFound(name.to_string()));
                    }
                    let tail: String = stderr
                        .trim()
                        .chars()
                        .rev()
                        .take(512)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    return Err(AutomationStepError::ProcessFailed(outcome.status, tail));
                }

                match cfg.output {
                    AutomationShortcutOutput::Ignore => {}
                    AutomationShortcutOutput::Text => {
                        let txt = output_path
                            .and_then(|p| fs::read_to_string(p).ok())
                            .unwrap_or_default();
                        let trimmed = txt.trim();
                        if trimmed.is_empty() {
                            return Err(AutomationStepError::NoTextFound);
                        }
                        state.payload.text = Some(trimmed.to_string());
                    }
                    AutomationShortcutOutput::File => {
                        let out_p = output_path.ok_or(AutomationStepError::OutputFileInvalid)?;
                        let len = fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
                        if len == 0 {
                            return Err(AutomationStepError::OutputFileInvalid);
                        }
                        AutomationScriptInvocation::adopt(out_p, state)?;
                    }
                }
                Ok(())
            }

            AutomationStepAction::ShareSheet(cfg) => {
                let items: Vec<AutomationShareItem> = if !files.is_empty() {
                    files
                        .iter()
                        .cloned()
                        .map(AutomationShareItem::File)
                        .collect()
                } else if let Some(link) = &state.payload.link {
                    vec![AutomationShareItem::Link(link.clone())]
                } else if let Some(text) = state.payload.text.as_ref().filter(|t| !t.is_empty()) {
                    vec![AutomationShareItem::Text(text.clone())]
                } else {
                    return Err(AutomationStepError::NoFile);
                };
                state.retain(files);
                env.share(&items, &cfg.service)
            }

            AutomationStepAction::OpenInApp(cfg) => {
                let bundle_id = cfg.trimmed_bundle_id();
                if bundle_id.is_empty() {
                    return Err(AutomationStepError::AppNotFound(cfg.app_name.clone()));
                }
                let targets: Vec<String> = if !files.is_empty() {
                    state.retain(files);
                    files
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect()
                } else if let Some(link) = &state.payload.link {
                    vec![link.clone()]
                } else {
                    return Err(AutomationStepError::NoFile);
                };
                env.open_in_app(&targets, bundle_id, &cfg.app_name)
            }

            AutomationStepAction::Redact(cfg) => {
                if files.is_empty() {
                    return Err(AutomationStepError::NoFile);
                }
                if cfg.categories.is_empty() {
                    state.step_detail = Some("0 areas covered".to_string());
                    return Ok(());
                }
                let mut total = 0usize;
                for file in files {
                    let regions = env.detect_sensitive_regions(file, cfg)?;
                    if cancel_flag.load(Ordering::Relaxed) {
                        return Err(AutomationStepError::Cancelled);
                    }
                    if regions.is_empty() {
                        continue;
                    }
                    total += regions.len();
                    fs::create_dir_all(&state.context.working_directory)
                        .map_err(|_| AutomationStepError::RenderFailed)?;
                    let base = state.working_base_name(file);
                    let rects: Vec<Rect> = regions.iter().map(|r| r.rect).collect();
                    let res = AutomationImageTransforms::redact(
                        file,
                        &rects,
                        cfg.style,
                        &state.context.working_directory,
                        &base,
                    )?;
                    state.replace(file, res.path, AutomationFileKind::Image);
                    if res.fell_back_to_png {
                        state
                            .warnings
                            .push("Requested format unavailable; wrote PNG instead".to_string());
                    }
                }
                state.step_detail = Some(format!("{total} areas covered"));
                Ok(())
            }

            AutomationStepAction::AiAnnotate(cfg) => {
                let file = files.first().ok_or(AutomationStepError::NoFile)?;
                let prompt = cfg.trimmed_prompt();
                if prompt.is_empty() {
                    return Err(AutomationStepError::NoText);
                }
                let interactive = !state.context.invocation.is_external();
                let reply = env.describe_image(file, cfg, interactive)?;
                if cancel_flag.load(Ordering::Relaxed) {
                    return Err(AutomationStepError::Cancelled);
                }
                let trimmed = reply.trim();
                if trimmed.is_empty() {
                    return Err(AutomationStepError::NoTextFound);
                }
                state.payload.text = Some(trimmed.to_string());
                Ok(())
            }

            AutomationStepAction::Condition(_)
            | AutomationStepAction::Stop
            | AutomationStepAction::RunAutomation(_)
            | AutomationStepAction::Ask(_) => Ok(()),
        }
    }

    fn run_webhook(
        &self,
        cfg: &AutomationWebhookConfig,
        files: &[PathBuf],
        state: &mut AutomationRunState,
        env: &dyn AutomationRunEnvironment,
        cancel_flag: &AtomicBool,
    ) -> Result<(), AutomationStepError> {
        let vars = state.variables();
        let mut render = |tpl: &str,
                          esc: AutomationEscape,
                          sec_esc: Option<AutomationEscape>|
         -> Result<String, AutomationStepError> {
            let (rendered, used_secrets) =
                vars.render_allowing_secrets(tpl, esc, sec_esc, |name| env.secret_value(name))?;
            // Immediately record resolved secrets on `state` so any subsequent failure masks them!
            for s in used_secrets {
                state.secret_values.insert(s);
            }
            Ok(rendered)
        };

        let url_rendered = render(
            &cfg.url,
            AutomationEscape::Url,
            Some(AutomationEscape::None),
        )?;
        let validated_url = AutomationWebhookPolicy::validated_url(&url_rendered)
            .ok_or(AutomationStepError::InvalidUrl)?;

        let mut headers = vec![("User-Agent".to_string(), "Snapshotty".to_string())];
        let mut body: Option<Vec<u8>> = None;
        let mut body_file: Option<PathBuf> = None;

        if cfg.method.has_body() {
            match cfg.body_kind {
                AutomationWebhookBodyKind::None => {}
                AutomationWebhookBodyKind::Json => {
                    let json_body = render(&cfg.json_template, AutomationEscape::Json, None)?;
                    body = Some(json_body.into_bytes());
                    headers.push(("Content-Type".into(), "application/json".into()));
                }
                AutomationWebhookBodyKind::Form => {
                    let mut pairs = Vec::new();
                    for f in cfg.fields.iter().filter(|kv| !kv.name.is_empty()) {
                        let val = render(&f.value, AutomationEscape::None, None)?;
                        pairs.push((f.name.clone(), val));
                    }
                    body = Some(AutomationFormEncoding::encode(&pairs).into_bytes());
                    headers.push((
                        "Content-Type".into(),
                        "application/x-www-form-urlencoded".into(),
                    ));
                }
                AutomationWebhookBodyKind::Multipart => {
                    let file = files.first().ok_or(AutomationStepError::NoFile)?;
                    let mut pairs = Vec::new();
                    for f in cfg.fields.iter().filter(|kv| !kv.name.is_empty()) {
                        let val = render(&f.value, AutomationEscape::None, None)?;
                        pairs.push((f.name.clone(), val));
                    }
                    let ff = if cfg.file_field.is_empty() {
                        "file"
                    } else {
                        &cfg.file_field
                    };
                    let (mp_path, content_type) =
                        AutomationMultipartBody::write(&pairs, ff, file, &state.context)
                            .map_err(|e| AutomationStepError::Failed(e.to_string()))?;
                    body_file = Some(mp_path);
                    headers.push(("Content-Type".into(), content_type));
                }
            }
        }

        for h in &cfg.headers {
            let name = h.name.trim();
            if !AutomationWebhookPolicy::is_valid_header_name(name) {
                continue;
            }
            let val = render(&h.value, AutomationEscape::None, None)?.replace(['\r', '\n'], "");
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
            headers.push((name.to_string(), val));
        }

        let req = AutomationHttpRequest {
            method: cfg.method.raw_value().to_string(),
            url: validated_url,
            headers,
            body,
            body_file: body_file.clone(),
            timeout: Duration::from_secs_f64(cfg.clamped_timeout()),
        };

        let resp_res = env.send_http(&req);
        if let Some(mp) = body_file {
            let _ = fs::remove_file(mp);
        }
        let resp = resp_res?;

        if cancel_flag.load(Ordering::Relaxed) {
            return Err(AutomationStepError::Cancelled);
        }

        let secrets_vec: Vec<&str> = state.secret_values.iter().map(String::as_str).collect();
        if !(200..300).contains(&resp.status_code) {
            let raw_snip = String::from_utf8_lossy(&resp.body);
            let snippet: String = raw_snip.trim().chars().take(200).collect();
            let masked = AutomationSecretStore::mask(&snippet, secrets_vec);
            return Err(AutomationStepError::HttpStatus(resp.status_code, masked));
        }

        if cfg.response_to_text {
            let capped = &resp.body[..resp
                .body
                .len()
                .min(AutomationWebhookConfig::MAX_RESPONSE_TEXT_BYTES)];
            let txt = String::from_utf8_lossy(capped);
            state.payload.text = Some(AutomationSecretStore::mask(
                &txt,
                secrets_vec.iter().copied(),
            ));
        }

        if let Some(path) = cfg.trimmed_response_link_path() {
            let extracted = AutomationJsonPath::extract_string(path, &resp.body)
                .map(|s| s.trim().to_string())
                .filter(|s| AutomationWebhookPolicy::is_web_url(s))
                .ok_or_else(|| {
                    AutomationStepError::Failed(format!(
                        "Webhook response contained no web link at \"{path}\""
                    ))
                })?;
            state.payload.link = Some(extracted.clone());
            state.link_text = Some(extracted);
            state.last_delivery = Some(AutomationDelivery::LinkReady);
        }

        Ok(())
    }

    fn apply_upload_fallback(state: &mut AutomationRunState, env: &dyn AutomationRunEnvironment) {
        if !state.did_copy_image {
            let files = state.files();
            state.own_pasteboard_change_count =
                Some(AutomationStepCopy::copy_files(&files, state, env));
            state.did_copy_image = true;
            state.retain(&files);
        }
        if state.quick_access_item_ids.is_empty()
            && let Some(primary) = state.primary_file()
            && let Some(item_id) = env.show_quick_access(
                &primary,
                state.kind_of(&primary),
                state.session_data.get(&primary),
            )
        {
            state.quick_access_item_ids.insert(primary.clone(), item_id);
            state.retain(std::slice::from_ref(&primary));
        }
    }

    fn clean_up_working_directory(state: &AutomationRunState) {
        let dir = &state.context.working_directory;
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let retained_norm: BTreeSet<PathBuf> = state
            .retained_files
            .iter()
            .map(|p| normalize_lexical(p))
            .collect();
        for entry in entries.flatten() {
            let p = entry.path();
            if !retained_norm.contains(&normalize_lexical(&p)) {
                let _ = if p.is_dir() {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
            }
        }
        if fs::read_dir(dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(true)
        {
            let _ = fs::remove_dir(dir);
        }
    }

    fn compute_outcome(leaves: &[AutomationStepRecord], cancelled: bool) -> AutomationRunOutcome {
        if cancelled {
            return AutomationRunOutcome::Cancelled;
        }
        let Some(failed_idx) = leaves
            .iter()
            .position(|r| r.status == AutomationStepStatus::Failed)
        else {
            return AutomationRunOutcome::Succeeded;
        };
        if leaves[failed_idx + 1..]
            .iter()
            .any(|r| r.status == AutomationStepStatus::Succeeded)
        {
            AutomationRunOutcome::Partial
        } else {
            AutomationRunOutcome::Failed
        }
    }

    fn outcome_message(
        state: &AutomationRunState,
        leaves: &[AutomationStepRecord],
        cancelled: bool,
    ) -> (String, bool) {
        if cancelled {
            return ("Cancelled".to_string(), false);
        }
        match &state.upload_failure {
            Some(AutomationUploadFailure::NotConfigured) => {
                return ("Cloud storage is not configured".to_string(), true);
            }
            Some(AutomationUploadFailure::Failed(_)) => {
                return ("Upload failed; image copied to clipboard".to_string(), true);
            }
            None => {}
        }
        if let Some(failed) = leaves
            .iter()
            .find(|r| r.status == AutomationStepStatus::Failed)
        {
            let title = AutomationStepKind::from_raw(&failed.kind)
                .map(AutomationStepKind::display_name)
                .unwrap_or(&failed.kind);
            let reason = failed.error.as_deref().unwrap_or("unknown error");
            return (format!("{title} failed: {reason}"), true);
        }
        match &state.last_delivery {
            Some(AutomationDelivery::LinkCopied) => ("Link copied".to_string(), false),
            Some(AutomationDelivery::LinkReady) => (
                if state.did_copy_link {
                    "Link copied".to_string()
                } else {
                    "Link ready".to_string()
                },
                false,
            ),
            Some(AutomationDelivery::TextCopied) => ("Text copied".to_string(), false),
            Some(AutomationDelivery::Saved(p)) => {
                let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("file");
                (format!("Saved {fname}"), false)
            }
            Some(AutomationDelivery::ImageCopied) => ("Image copied".to_string(), false),
            Some(AutomationDelivery::FileCopied) => (
                if state.is_image_only() {
                    "Image copied".to_string()
                } else {
                    "File copied".to_string()
                },
                false,
            ),
            None => ("Capture saved".to_string(), false),
        }
    }
}

fn sanitize_relative_stem(rendered: &str) -> Option<PathBuf> {
    let mut cleaned = rendered.trim().to_string();
    for ext in [
        ".png", ".jpg", ".jpeg", ".webp", ".heic", ".avif", ".mp4", ".mov", ".gif",
    ] {
        if cleaned.to_ascii_lowercase().ends_with(ext) {
            cleaned.truncate(cleaned.len() - ext.len());
            break;
        }
    }
    let segments: Vec<String> = cleaned
        .split(['/', '\\'])
        .filter_map(|seg| {
            let t = seg.trim();
            if t.is_empty() || t == "." || t == ".." {
                return None;
            }
            let s = CaptureOutputNaming::sanitize_component(t);
            let s = s.trim_matches(|c: char| c.is_whitespace());
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        })
        .collect();
    if segments.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for seg in segments {
        out.push(seg);
    }
    Some(out)
}

// =============================================================================
// Automation Launcher (Exact Gate Order)
// =============================================================================

pub struct AutomationLauncher {
    runner: Arc<AutomationRunner>,
    capture_starter: Option<Arc<dyn AutomationCaptureStarter>>,
    is_url_scheme_enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    read_clipboard_image: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    allows_code_steps: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl AutomationLauncher {
    #[allow(clippy::too_many_arguments)]
    pub fn new(runner: Arc<AutomationRunner>) -> Self {
        Self {
            runner,
            capture_starter: None,
            is_url_scheme_enabled: Arc::new(|| true),
            read_clipboard_image: Arc::new(|| None),
            allows_code_steps: Arc::new(|| false),
        }
    }

    pub fn with_capture_starter(mut self, starter: Arc<dyn AutomationCaptureStarter>) -> Self {
        self.capture_starter = Some(starter);
        self
    }

    pub fn with_url_scheme_enabled<F>(mut self, f: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.is_url_scheme_enabled = Arc::new(f);
        self
    }

    pub fn with_read_clipboard_image<F>(mut self, f: F) -> Self
    where
        F: Fn() -> Option<PathBuf> + Send + Sync + 'static,
    {
        self.read_clipboard_image = Arc::new(f);
        self
    }

    pub fn with_allows_code_steps<F>(mut self, f: F) -> Self
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        self.allows_code_steps = Arc::new(f);
        self
    }

    /// Evaluates all static launch gates in exact precedence order.
    pub fn gate(
        &self,
        store: &AutomationStore,
        automation: &Automation,
        invocation: AutomationInvocation,
        input: Option<&AutomationInput>,
    ) -> Option<AutomationLaunchRejection> {
        if !automation.enabled {
            return Some(AutomationLaunchRejection::Disabled);
        }

        let reachable = automation.reachable_automations(|id| store.automation(id));
        if automation.needs_review || reachable.iter().skip(1).any(|a| a.needs_review) {
            return Some(AutomationLaunchRejection::NeedsReview);
        }

        if invocation.is_external() && !automation.external_invocation {
            return Some(AutomationLaunchRejection::ExternalNotAllowed);
        }

        if invocation == AutomationInvocation::UrlScheme && !(self.is_url_scheme_enabled)() {
            return Some(AutomationLaunchRejection::UrlSchemeDisabled);
        }

        if reachable.iter().any(Automation::contains_code_steps) {
            if !(self.allows_code_steps)() {
                return Some(AutomationLaunchRejection::CodeStepsDisabled);
            }
            if matches!(
                invocation,
                AutomationInvocation::UrlScheme | AutomationInvocation::AppIntent
            ) && !automation.allow_external_code
            {
                return Some(AutomationLaunchRejection::ExternalCodeNotAllowed);
            }
            if invocation.hands_in_foreign_content() {
                return Some(AutomationLaunchRejection::EventCodeNotAllowed);
            }
        }

        if automation.has_unsupported_source() {
            return Some(AutomationLaunchRejection::UnsupportedSource);
        }

        if !AutomationChainValidator::blocking_issues(&automation.migrated(), |id| {
            store.automation(id).cloned()
        })
        .is_empty()
        {
            return Some(AutomationLaunchRejection::InvalidChain);
        }

        let files = input.map(|i| i.files.as_slice()).unwrap_or(&[]);
        if files.is_empty() {
            return if automation.runs_without_input() {
                None
            } else {
                Some(AutomationLaunchRejection::NeedsFile)
            };
        }

        for file in files {
            let fname = file
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            if !file.exists() {
                return Some(AutomationLaunchRejection::FileMissing(fname));
            }
            let Some(kind) = AutomationFileKind::of(file) else {
                return Some(AutomationLaunchRejection::UnsupportedFile(fname));
            };
            if !automation.accepts_file(kind) {
                return Some(AutomationLaunchRejection::NoStepAcceptsFile(kind));
            }
        }

        None
    }

    /// Launches and, for capture-sourced automations, waits for the capture flow to complete or
    /// abandon the run. Prefer [`Self::launch_deferred`] when the caller holds locks.
    pub fn launch(
        &self,
        store: &AutomationStore,
        reference: impl Into<AutomationRef>,
        invocation: AutomationInvocation,
        input: Option<&AutomationInput>,
    ) -> AutomationLaunchOutcome {
        match self.launch_deferred(store, reference, invocation, input) {
            AutomationLaunchStart::Ready(outcome) => outcome,
            AutomationLaunchStart::Pending(pending) => pending.wait(),
        }
    }

    /// Like [`Self::launch`], but a capture-sourced automation returns as soon as its capture was
    /// started so the caller can release the store (and any other lock) before waiting.
    pub fn launch_deferred(
        &self,
        store: &AutomationStore,
        reference: impl Into<AutomationRef>,
        invocation: AutomationInvocation,
        input: Option<&AutomationInput>,
    ) -> AutomationLaunchStart {
        use AutomationLaunchStart::Ready;
        let automation = match store.resolve_ref(&reference.into()) {
            Ok(a) => a.clone(),
            Err(rej) => return Ready(AutomationLaunchOutcome::Rejected(rej)),
        };

        if let Some(rej) = self.gate(store, &automation, invocation, input) {
            return Ready(AutomationLaunchOutcome::Rejected(rej));
        }

        if let Some(inp) = input
            && !inp.files.is_empty()
        {
            return Ready(match self.runner.run_input(&automation, inp, invocation) {
                Some(res) => AutomationLaunchOutcome::Finished(res.report()),
                None => AutomationLaunchOutcome::Cancelled,
            });
        }

        if automation.source == AutomationSource::ClipboardImage {
            let Some(clip_file) = (self.read_clipboard_image)() else {
                return Ready(AutomationLaunchOutcome::Rejected(
                    AutomationLaunchRejection::ClipboardEmpty,
                ));
            };
            let clip_input = AutomationInput::new(vec![clip_file], false);
            return Ready(
                match self.runner.run_input(&automation, &clip_input, invocation) {
                    Some(res) => AutomationLaunchOutcome::Finished(res.report()),
                    None => AutomationLaunchOutcome::Cancelled,
                },
            );
        }

        let Some(spec) = automation.capture_spec() else {
            return Ready(AutomationLaunchOutcome::Rejected(
                AutomationLaunchRejection::NeedsFile,
            ));
        };
        let Some(starter) = &self.capture_starter else {
            return Ready(AutomationLaunchOutcome::Rejected(
                AutomationLaunchRejection::CaptureInProgress,
            ));
        };
        if let Some(blocker) = starter.automation_capture_blocker() {
            return Ready(AutomationLaunchOutcome::Rejected(blocker));
        }

        let is_recording = spec.mode.is_recording();
        let (tx, rx) = std::sync::mpsc::channel();
        let routing = self.runner.begin(
            automation,
            invocation,
            Some(Box::new(move |outcome| {
                let _ = tx.send(outcome);
            })),
        );
        starter.start_automation_capture(spec, routing);
        AutomationLaunchStart::Pending(PendingAutomationLaunch {
            rx,
            runner: Arc::clone(&self.runner),
            routing,
            is_recording,
        })
    }
}

/// Result of [`AutomationLauncher::launch_deferred`].
pub enum AutomationLaunchStart {
    /// Rejected, cancelled, or already finished (input and clipboard runs).
    Ready(AutomationLaunchOutcome),
    /// A capture was started; the run ends when the capture flow completes or abandons it.
    Pending(PendingAutomationLaunch),
}

/// A capture-sourced run waiting for its capture to finish.
pub struct PendingAutomationLaunch {
    rx: std::sync::mpsc::Receiver<AutomationLaunchOutcome>,
    runner: Arc<AutomationRunner>,
    routing: PostCaptureRouting,
    is_recording: bool,
}

impl PendingAutomationLaunch {
    /// Routing handle the capture flow must pass to `complete` / `abandon`.
    pub fn routing(&self) -> PostCaptureRouting {
        self.routing
    }

    /// Waits for the run to finish. Screenshot captures give up after the pending-run lifetime
    /// (the run is abandoned so nothing waits forever); recordings may legitimately take longer
    /// and wait until they end.
    pub fn wait(self) -> AutomationLaunchOutcome {
        if self.is_recording {
            self.rx.recv().unwrap_or(AutomationLaunchOutcome::Cancelled)
        } else {
            let lifetime = u64::try_from(AutomationRunner::PENDING_LIFETIME_SECS).unwrap_or(1800);
            self.wait_timeout(Duration::from_secs(lifetime + 5))
        }
    }

    /// Waits at most `timeout`, then abandons the run and reports it as cancelled.
    pub fn wait_timeout(self, timeout: Duration) -> AutomationLaunchOutcome {
        match self.rx.recv_timeout(timeout) {
            Ok(outcome) => outcome,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.runner.abandon(self.routing);
                AutomationLaunchOutcome::Cancelled
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                AutomationLaunchOutcome::Cancelled
            }
        }
    }
}

// =============================================================================
// Post-Capture Action Handler & 16-Matrix Parity Verifier (M6)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostCaptureParityReport {
    pub capture_type: AfterCaptureType,
    pub legacy_effects: Vec<AutomationStepKind>,
    pub automation_effects: Vec<AutomationStepKind>,
    pub is_custom_pipeline: bool,
    pub matches: bool,
}

pub struct PostCaptureActionHandler {
    runner: Arc<AutomationRunner>,
}

impl PostCaptureActionHandler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(runner: Arc<AutomationRunner>) -> Self {
        Self { runner }
    }

    pub fn runner(&self) -> &Arc<AutomationRunner> {
        &self.runner
    }

    /// Evaluates parity between the legacy after-capture matrix executor and `automation`'s
    /// effective runtime steps for `pin_to_screen` and `skip_quick_access`.
    pub fn check_parity(
        automation: &Automation,
        capture_type: AfterCaptureType,
        matrix: &AfterCaptureActions,
        pin_to_screen: bool,
        skip_quick_access: bool,
    ) -> PostCaptureParityReport {
        let legacy_effects = AutomationSystemDefault::legacy_effects(
            capture_type,
            matrix,
            pin_to_screen,
            skip_quick_access,
        );
        let runtime = AutomationSystemDefault::runtime_steps(
            &automation.steps,
            capture_type,
            pin_to_screen,
            skip_quick_access,
        );
        let automation_effects = AutomationSystemDefault::effects(&runtime);
        let matches = legacy_effects == automation_effects;
        PostCaptureParityReport {
            capture_type,
            legacy_effects,
            automation_effects,
            is_custom_pipeline: automation.is_customized_system_default(),
            matches,
        }
    }

    /// Generates all 16 boolean combinations of `AfterCaptureActions` (`save`, `copy_file`,
    /// `quick_access`, `open_annotate`).
    pub fn all_16_matrix_combinations() -> Vec<AfterCaptureActions> {
        let mut all = Vec::with_capacity(16);
        for bits in 0u8..16 {
            all.push(AfterCaptureActions {
                save: (bits & 1) != 0,
                copy_file: (bits & 2) != 0,
                quick_access: (bits & 4) != 0,
                open_annotate: (bits & 8) != 0,
            });
        }
        all
    }

    /// Runs the standard post-capture flow for a screenshot (`routing == Standard`),
    /// or completes an automation-routed capture (`routing == Automation`).
    pub fn handle_screenshot_capture(
        &self,
        store: &AutomationStore,
        path: &Path,
        pin_to_screen: bool,
        routing: PostCaptureRouting,
        env_override: Option<&dyn AutomationRunEnvironment>,
    ) -> Option<AutomationRunResult> {
        self.runner
            .origin_tracker()
            .mark_written(std::slice::from_ref(&path.to_path_buf()));
        match routing {
            PostCaptureRouting::Automation { run_id } => {
                self.runner.complete(run_id, &[path.to_path_buf()])
            }
            PostCaptureRouting::CaptureToolbar { .. } => None,
            PostCaptureRouting::Standard => {
                let default_auto = store.default_automation(AfterCaptureType::Screenshot);
                self.runner.run_default(
                    &default_auto,
                    AfterCaptureType::Screenshot,
                    &[path.to_path_buf()],
                    pin_to_screen,
                    false,
                    env_override,
                )
            }
        }
    }

    pub fn handle_video_capture(
        &self,
        store: &AutomationStore,
        path: &Path,
        skip_quick_access: bool,
        env_override: Option<&dyn AutomationRunEnvironment>,
    ) -> Option<AutomationRunResult> {
        self.runner
            .origin_tracker()
            .mark_written(std::slice::from_ref(&path.to_path_buf()));
        let default_auto = store.default_automation(AfterCaptureType::Recording);
        self.runner.run_default(
            &default_auto,
            AfterCaptureType::Recording,
            &[path.to_path_buf()],
            false,
            skip_quick_access,
            env_override,
        )
    }

    /// Reference legacy matrix executor used when no default automation is injected and for side-by-side tests.
    pub fn execute_legacy_actions(
        capture_type: AfterCaptureType,
        matrix: &AfterCaptureActions,
        path: &Path,
        pin_to_screen: bool,
        skip_quick_access: bool,
        env: &dyn AutomationRunEnvironment,
    ) -> Option<Uuid> {
        if !path.exists() {
            return None;
        }
        let session_data = if capture_type == AfterCaptureType::Screenshot {
            env.prepare_screenshot(path)
        } else {
            None
        };

        if matrix.copy_file {
            if capture_type == AfterCaptureType::Recording {
                env.copy_media(path);
            } else {
                env.copy_images(&[path.to_path_buf()]);
            }
        }

        let file_kind = if capture_type == AfterCaptureType::Screenshot {
            AutomationFileKind::Image
        } else {
            AutomationFileKind::of(path).unwrap_or(AutomationFileKind::Video)
        };

        let mut qa_item_id = None;
        if !skip_quick_access && matrix.quick_access {
            qa_item_id = env.show_quick_access(path, file_kind, session_data.as_ref());
        }

        if capture_type == AfterCaptureType::Screenshot && pin_to_screen {
            env.pin(path);
        }

        if capture_type == AfterCaptureType::Screenshot && matrix.open_annotate {
            env.open_annotate(path, qa_item_id, session_data.as_ref());
        }

        env.record_history(path, file_kind);
        qa_item_id
    }
}
