use serde::Serialize;
use serde_json::{Map, Value};
use snapshotty_proto::{
    CliAppList, CliAutomationList, CliAutomationRunResult, CliAutomationRunState, CliCaptureResult,
    CliCapturedFile, CliDisplayList, CliError, CliErrorCode, CliRecordingInfo, CliRecordingOutput,
    CliRecordingResult, CliRecordingState, CliRecordingStatus, CliRect, CliStatus, CliWindowList,
    StatusAuthorization, StatusPermission,
};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Json { pretty: bool },
    Human,
}

pub trait HumanReadable {
    fn human_description(&self) -> String;
}

#[derive(Debug, Clone, Copy)]
pub struct OutputRenderer {
    pub mode: OutputMode,
}

impl OutputRenderer {
    pub fn mode(json_flag: bool, stdout_is_terminal: bool) -> OutputMode {
        if !stdout_is_terminal {
            OutputMode::Json { pretty: false }
        } else if json_flag {
            OutputMode::Json { pretty: true }
        } else {
            OutputMode::Human
        }
    }

    pub fn new(mode: OutputMode) -> Self {
        Self { mode }
    }

    pub fn render<T: Serialize + HumanReadable>(&self, value: &T) -> Result<String, CliError> {
        match self.mode {
            OutputMode::Json { pretty } => Ok(format!("{}\n", Self::json(value, pretty)?)),
            OutputMode::Human => Ok(format!("{}\n", value.human_description())),
        }
    }

    pub fn render_error(&self, error: &CliError) -> String {
        match self.mode {
            OutputMode::Json { pretty } => {
                #[derive(Serialize)]
                struct ErrorDoc<'a> {
                    error: &'a CliError,
                }
                let encoded = Self::json(&ErrorDoc { error }, pretty).unwrap_or_else(|_| {
                    r#"{"error":{"code":"internal","message":"Could not encode error"}}"#
                        .to_string()
                });
                format!("{encoded}\n")
            }
            OutputMode::Human => {
                let mut text = format!("error: {}\n", error.message);
                if let Some(hint) = &error.hint {
                    text.push_str(&format!("hint: {hint}\n"));
                }
                text
            }
        }
    }

    pub fn json<T: Serialize>(value: &T, pretty: bool) -> Result<String, CliError> {
        let raw = serde_json::to_value(value).map_err(|e| {
            CliError::new(
                CliErrorCode::Internal,
                format!("Could not encode JSON: {e}"),
            )
        })?;
        let sorted = sort_json_value(raw);
        let text = if pretty {
            serde_json::to_string_pretty(&sorted)
        } else {
            serde_json::to_string(&sorted)
        };
        text.map_err(|e| {
            CliError::new(
                CliErrorCode::Internal,
                format!("Could not encode JSON: {e}"),
            )
        })
    }
}

pub fn sort_json_value(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(sort_json_value).collect()),
        Value::Object(map) => {
            let mut btree = BTreeMap::new();
            for (k, v) in map {
                btree.insert(k, sort_json_value(v));
            }
            let mut sorted = Map::new();
            for (k, v) in btree {
                sorted.insert(k, v);
            }
            Value::Object(sorted)
        }
        other => other,
    }
}

pub fn format_clean_number(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    let normalized = if value == 0.0 { 0.0 } else { value };
    if normalized.fract() == 0.0 && normalized.abs() < 1e15 {
        return format!("{}", normalized as i64);
    }
    format!("{normalized}")
}

pub fn format_rect(rect: &CliRect) -> String {
    format!(
        "{},{},{},{}",
        format_clean_number(rect.x),
        format_clean_number(rect.y),
        format_clean_number(rect.width),
        format_clean_number(rect.height),
    )
}

pub fn format_scale_label(scale: f64) -> String {
    if scale.fract() == 0.0 && scale.abs() < 1e15 {
        format!("{}", scale as i64)
    } else {
        format!("{scale:.2}")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1_000 {
        format!("{bytes} bytes")
    } else if bytes < 1_000_000 {
        let kb = bytes as f64 / 1_000.0;
        if (kb * 10.0).round() % 10.0 == 0.0 {
            format!("{} KB", kb.round() as u64)
        } else {
            format!("{kb:.1} KB")
        }
    } else if bytes < 1_000_000_000 {
        let mb = bytes as f64 / 1_000_000.0;
        format!("{mb:.1} MB")
    } else {
        let gb = bytes as f64 / 1_000_000_000.0;
        format!("{gb:.2} GB")
    }
}

pub fn format_duration_text(seconds: f64) -> String {
    if seconds < 60.0 {
        if (seconds - seconds.round()).abs() < 1e-9 {
            format!("{}s", seconds as i64)
        } else {
            format!("{seconds:.1}s")
        }
    } else {
        let whole = seconds.round() as i64;
        if whole % 60 == 0 {
            format!("{}m", whole / 60)
        } else {
            format!("{}m {}s", whole / 60, whole % 60)
        }
    }
}

fn format_clock(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

impl HumanReadable for CliStatus {
    fn human_description(&self) -> String {
        let perm = match self.screen_recording_permission {
            StatusPermission::Granted => "ready",
            StatusPermission::Denied => "denied",
            StatusPermission::Unavailable => "unavailable (no desktop portal or GNOME extension)",
        };
        let auth = match self.authorization {
            StatusAuthorization::Allowed => "allowed",
            StatusAuthorization::Denied => "denied",
            StatusAuthorization::Undetermined => "undetermined",
        };
        [
            format!("Snapshotty {}", self.app_version),
            format!(
                "Command line access: {}",
                if self.cli_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            format!(
                "Onboarding: {}",
                if self.onboarding_completed {
                    "completed"
                } else {
                    "not completed"
                }
            ),
            format!("Capture backend: {perm}"),
            format!("This app: {auth}"),
        ]
        .join("\n")
    }
}

impl HumanReadable for CliDisplayList {
    fn human_description(&self) -> String {
        if self.displays.is_empty() {
            return "No displays.".to_string();
        }
        self.displays
            .iter()
            .map(|d| {
                let mut line = format!(
                    "{}  {}  {}  @{}x",
                    d.id,
                    d.name,
                    format_rect(&d.frame),
                    format_scale_label(d.scale)
                );
                if d.is_main {
                    line.push_str("  main");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl HumanReadable for CliWindowList {
    fn human_description(&self) -> String {
        if self.windows.is_empty() {
            return "No windows.".to_string();
        }
        self.windows
            .iter()
            .map(|w| {
                let title = w
                    .title
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .map(|t| format!(" — {t}"))
                    .unwrap_or_default();
                let mut line =
                    format!("{}  {}{title}  {}", w.id, w.app.name, format_rect(&w.frame));
                if !w.is_on_screen {
                    line.push_str("  off-screen");
                }
                if w.is_active {
                    line.push_str("  active");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl HumanReadable for CliAppList {
    fn human_description(&self) -> String {
        if self.apps.is_empty() {
            return "No apps with windows.".to_string();
        }
        self.apps
            .iter()
            .map(|a| {
                let bundle = a
                    .bundle_id
                    .as_deref()
                    .map(|b| format!(" ({b})"))
                    .unwrap_or_default();
                let windows = if a.window_count == 1 {
                    "1 window".to_string()
                } else {
                    format!("{} windows", a.window_count)
                };
                let active = if a.is_active { "  active" } else { "" };
                format!("{}{bundle}  pid {}  {windows}{active}", a.name, a.pid)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl HumanReadable for CliCaptureResult {
    fn human_description(&self) -> String {
        self.files
            .iter()
            .map(|f| {
                format!(
                    "{}  {}x{} @{}x  {}",
                    f.path,
                    f.width,
                    f.height,
                    format_scale_label(f.scale),
                    format_bytes(f.bytes)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl HumanReadable for CliRecordingInfo {
    fn human_description(&self) -> String {
        let state = match self.state {
            CliRecordingState::Paused => "paused",
            CliRecordingState::Stopping => "stopping",
            CliRecordingState::Recording => "recording",
        };
        let mut line = format!(
            "{}  {state}  {}  {}",
            self.id,
            format_clock(self.elapsed_seconds),
            format_rect(&self.rect)
        );
        if let Some(window) = &self.window {
            let title = window
                .title
                .as_deref()
                .filter(|t| !t.is_empty())
                .map(|t| format!(" — {t}"))
                .unwrap_or_default();
            line.push_str(&format!("  {}{title}", window.app.name));
        } else if let Some(display_id) = self.display_id {
            line.push_str(&format!("  display {display_id}"));
        }
        if let Some(output) = &self.output {
            line.push_str(&format!("  → {}", output.path));
        }
        line
    }
}

impl HumanReadable for CliRecordingStatus {
    fn human_description(&self) -> String {
        if let Some(recording) = &self.recording {
            return recording.human_description();
        }
        if self.interactive_recording_active {
            "No snapshotty recording. Snapshotty is recording from its own toolbar.".to_string()
        } else {
            "No snapshotty recording.".to_string()
        }
    }
}

impl HumanReadable for CliRecordingResult {
    fn human_description(&self) -> String {
        format!(
            "{}  {}x{}  {}  {}",
            self.file.path,
            self.file.width,
            self.file.height,
            format_duration_text(self.file.duration_seconds),
            format_bytes(self.file.bytes)
        )
    }
}

impl HumanReadable for CliAutomationList {
    fn human_description(&self) -> String {
        if self.automations.is_empty() {
            return "No automations.".to_string();
        }
        self.automations
            .iter()
            .map(|a| {
                let mut line = format!("{}  {}  {}", a.id, a.name, a.source);
                if !a.steps.is_empty() {
                    line.push_str(&format!(" → {}", a.steps.join(", ")));
                }
                if !a.enabled {
                    line.push_str("  disabled");
                }
                if !a.external {
                    line.push_str("  not allowed from the command line");
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl HumanReadable for CliAutomationRunResult {
    fn human_description(&self) -> String {
        if self.state != CliAutomationRunState::Finished {
            return "Cancelled.".to_string();
        }
        let summary = if self.message.is_empty() {
            if self.is_error { "Failed" } else { "Done" }
        } else {
            self.message.as_str()
        };
        let mut lines = vec![match &self.link {
            Some(link) => format!("{summary}: {link}"),
            None => summary.to_string(),
        }];
        if let Some(text) = &self.text
            && !text.is_empty()
        {
            lines.push(text.clone());
        }
        lines.extend(self.files.iter().cloned());
        lines.join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputDestination {
    Staging,
    StandardOutput,
    Directory(PathBuf),
    File(PathBuf),
}

impl OutputDestination {
    pub fn resolve(argument: Option<&str>, current_dir: &Path) -> Self {
        let Some(raw) = argument else {
            return Self::Staging;
        };
        if raw.is_empty() {
            return Self::Staging;
        }
        if raw == "-" {
            return Self::StandardOutput;
        }

        let expanded = expand_tilde(raw);
        let joined = if expanded.is_absolute() {
            expanded
        } else {
            current_dir.join(expanded)
        };
        let normalized = normalize_lexical_path(&joined);

        if raw.ends_with('/') || (normalized.exists() && normalized.is_dir()) {
            Self::Directory(normalized)
        } else {
            Self::File(normalized)
        }
    }

    pub fn to_recording_output(&self, force: bool) -> Option<CliRecordingOutput> {
        match self {
            Self::Staging | Self::StandardOutput => None,
            Self::Directory(dir) => {
                let mut s = dir.to_string_lossy().into_owned();
                if !s.ends_with('/') {
                    s.push('/');
                }
                Some(CliRecordingOutput { path: s, force })
            }
            Self::File(file) => Some(CliRecordingOutput {
                path: file.to_string_lossy().into_owned(),
                force,
            }),
        }
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            _ => stack.push(comp),
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        stack.into_iter().collect()
    }
}

pub fn preflight_output(dest: &OutputDestination, force: bool) -> Result<(), CliError> {
    if !force
        && let OutputDestination::File(path) = dest
        && path.exists()
    {
        return Err(CliError::new(
            CliErrorCode::InvalidArguments,
            format!("{} already exists", path.display()),
        )
        .with_hint("Pass --force to overwrite"));
    }
    Ok(())
}

pub fn target_urls_for_capture(
    files: &[CliCapturedFile],
    dest: &OutputDestination,
) -> Vec<PathBuf> {
    match dest {
        OutputDestination::Staging | OutputDestination::StandardOutput => {
            files.iter().map(|f| PathBuf::from(&f.path)).collect()
        }
        OutputDestination::Directory(dir) => files
            .iter()
            .map(|f| {
                let name = Path::new(&f.path)
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("capture.png"));
                dir.join(name)
            })
            .collect(),
        OutputDestination::File(path) => {
            if files.len() <= 1 {
                return vec![path.clone()];
            }
            let parent = path.parent().unwrap_or_else(|| Path::new(""));
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("capture");
            let ext = path.extension().and_then(|e| e.to_str());
            (0..files.len())
                .map(|i| {
                    let file_name = match ext {
                        Some(ext) if !ext.is_empty() => format!("{stem}-{}.{}", i + 1, ext),
                        _ => format!("{stem}-{}", i + 1),
                    };
                    parent.join(file_name)
                })
                .collect()
        }
    }
}

pub fn move_staged_to_output<F>(
    mut result: CliCaptureResult,
    dest: &OutputDestination,
    force: bool,
    mut write_stdout: F,
) -> Result<CliCaptureResult, CliError>
where
    F: FnMut(&[u8]) -> Result<(), CliError>,
{
    match dest {
        OutputDestination::Staging => Ok(result),
        OutputDestination::StandardOutput => {
            if result.files.len() != 1 {
                return Err(CliError::new(
                    CliErrorCode::InvalidArguments,
                    format!("Cannot stream {} captures to stdout", result.files.len()),
                )
                .with_hint(
                    "Pass a directory or file path to --output, or capture a single display",
                ));
            }
            let staged_path = result.files[0].path.clone();
            let data = fs::read(&staged_path).map_err(|e| {
                CliError::new(
                    CliErrorCode::Internal,
                    format!("Could not read {staged_path}: {e}"),
                )
            })?;
            let _ = fs::remove_file(&staged_path);
            write_stdout(&data)?;
            result.files[0].path = "-".to_string();
            Ok(result)
        }
        OutputDestination::Directory(_) | OutputDestination::File(_) => {
            let targets = target_urls_for_capture(&result.files, dest);
            if !force && let Some(existing) = targets.iter().find(|p| p.exists()) {
                return Err(CliError::new(
                    CliErrorCode::InvalidArguments,
                    format!("{} already exists", existing.display()),
                )
                .with_hint(staged_files_hint(
                    &result,
                    Some("Pass --force to overwrite"),
                )));
            }

            for (idx, target) in targets.iter().enumerate() {
                let source = PathBuf::from(&result.files[idx].path);
                if let Err(err) = atomic_copy_into_place(&source, target) {
                    return Err(CliError::new(
                        CliErrorCode::Internal,
                        format!("Could not write {}: {err}", target.display()),
                    )
                    .with_hint(staged_files_hint(&result, None)));
                }
                let _ = fs::remove_file(&source);
                result.files[idx].path = target.to_string_lossy().into_owned();
            }
            Ok(result)
        }
    }
}

pub fn deliver_recording(
    staged_path: &str,
    dest: &OutputDestination,
    force: bool,
) -> Result<String, CliError> {
    let source = Path::new(staged_path);
    let target = match dest {
        OutputDestination::Staging => return Ok(staged_path.to_string()),
        OutputDestination::StandardOutput => {
            return Err(CliError::new(
                CliErrorCode::InvalidArguments,
                "Cannot stream a recording to stdout",
            )
            .with_hint("Pass a file or directory to --output"));
        }
        OutputDestination::Directory(dir) => {
            let name = source
                .file_name()
                .unwrap_or_else(|| std::ffi::OsStr::new("recording.mov"));
            dir.join(name)
        }
        OutputDestination::File(file) => file.clone(),
    };

    let staged_hint = format!("The recording is still at {staged_path}");
    if source == target
        || (source.exists()
            && target.exists()
            && fs::canonicalize(source).ok() == fs::canonicalize(&target).ok())
    {
        return Ok(target.to_string_lossy().into_owned());
    }
    if !force && target.exists() {
        return Err(CliError::new(
            CliErrorCode::InvalidArguments,
            format!("{} already exists", target.display()),
        )
        .with_hint(format!("Pass --force to overwrite. {staged_hint}")));
    }

    if let Err(err) = atomic_copy_into_place(source, &target) {
        return Err(CliError::new(
            CliErrorCode::Internal,
            format!("Could not write {}: {err}", target.display()),
        )
        .with_hint(staged_hint));
    }
    let _ = fs::remove_file(source);
    Ok(target.to_string_lossy().into_owned())
}

fn atomic_copy_into_place(source: &Path, target: &Path) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output");
    let temp_path = parent.join(format!(".{file_name}.snapshotty-{}", Uuid::new_v4()));

    let copy_result = (|| -> std::io::Result<()> {
        let mut src = fs::File::open(source)?;
        let mut dst = fs::File::create(&temp_path)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        Ok(())
    })();

    if let Err(err) = copy_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&temp_path, target) {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    Ok(())
}

fn staged_files_hint(result: &CliCaptureResult, prefix: Option<&str>) -> String {
    let paths = result
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let staged = format!("The capture is still at {paths}");
    match prefix {
        Some(p) => format!("{p}. {staged}"),
        None => staged,
    }
}

pub fn write_stdout_str(s: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

pub fn write_stderr_str(s: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(s.as_bytes());
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_proto::{CliImageFormat, CliWindow, CliWindowOwner};
    use tempfile::TempDir;

    fn staged_capture(dir: &Path, count: usize) -> CliCaptureResult {
        let staging = dir.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let files = (0..count)
            .map(|i| {
                let p = staging.join(format!("snapshotty-cli-{i}.png"));
                fs::write(&p, format!("image-{i}").as_bytes()).unwrap();
                CliCapturedFile {
                    path: p.to_string_lossy().into_owned(),
                    format: CliImageFormat::Png,
                    width: 10,
                    height: 10,
                    scale: 1.0,
                    bytes: 7,
                    display_id: None,
                    window: None,
                    matched_candidates: None,
                }
            })
            .collect();
        CliCaptureResult {
            files,
            duration_ms: 1,
        }
    }

    #[test]
    fn output_renderer_mode_and_errors() {
        assert_eq!(
            OutputRenderer::mode(false, false),
            OutputMode::Json { pretty: false }
        );
        assert_eq!(
            OutputRenderer::mode(true, false),
            OutputMode::Json { pretty: false }
        );
        assert_eq!(
            OutputRenderer::mode(true, true),
            OutputMode::Json { pretty: true }
        );
        assert_eq!(OutputRenderer::mode(false, true), OutputMode::Human);

        let err = CliError::new(CliErrorCode::NotAuthorized, "Terminal is not allowed")
            .with_hint("Approve it in Snapshotty");
        assert_eq!(
            OutputRenderer::new(OutputMode::Json { pretty: false }).render_error(&err),
            "{\"error\":{\"code\":\"notAuthorized\",\"hint\":\"Approve it in Snapshotty\",\"message\":\"Terminal is not allowed\"}}\n"
        );
        assert_eq!(
            OutputRenderer::new(OutputMode::Human).render_error(&err),
            "error: Terminal is not allowed\nhint: Approve it in Snapshotty\n"
        );
    }

    #[test]
    fn human_window_list_formatting() {
        let list = CliWindowList {
            windows: vec![CliWindow {
                id: 42,
                title: Some("README.md".into()),
                app: CliWindowOwner {
                    name: "Code".into(),
                    bundle_id: Some("com.example.code".into()),
                    pid: 7,
                },
                frame: CliRect::new(0.0, 25.0, 1200.0, 800.0),
                display_id: Some(1),
                is_on_screen: true,
                is_active: true,
            }],
        };
        assert_eq!(
            OutputRenderer::new(OutputMode::Human)
                .render(&list)
                .unwrap(),
            "42  Code — README.md  0,25,1200,800  active\n"
        );
    }

    #[test]
    fn destination_resolution_and_preflight() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        assert_eq!(
            OutputDestination::resolve(None, dir),
            OutputDestination::Staging
        );
        assert_eq!(
            OutputDestination::resolve(Some("-"), dir),
            OutputDestination::StandardOutput
        );
        assert_eq!(
            OutputDestination::resolve(Some("out/"), dir),
            OutputDestination::Directory(dir.join("out"))
        );
        assert_eq!(
            OutputDestination::resolve(Some(&dir.to_string_lossy()), Path::new("/")),
            OutputDestination::Directory(dir.to_path_buf())
        );
        assert_eq!(
            OutputDestination::resolve(Some("a/b.png"), dir),
            OutputDestination::File(dir.join("a/b.png"))
        );

        let existing = dir.join("shot.png");
        fs::write(&existing, b"old").unwrap();
        let dest = OutputDestination::File(existing);
        assert_eq!(
            preflight_output(&dest, false).unwrap_err().code,
            CliErrorCode::InvalidArguments
        );
        assert!(preflight_output(&dest, true).is_ok());
    }

    #[test]
    fn move_staged_to_output_handles_collision_force_multi_and_stdout() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        // Single file move creates parents
        let res = staged_capture(dir, 1);
        let dest = OutputDestination::resolve(Some("nested/dir/shot.png"), dir);
        let written = move_staged_to_output(res, &dest, false, |_| unreachable!()).unwrap();
        let target = dir.join("nested/dir/shot.png");
        assert_eq!(written.files[0].path, target.to_string_lossy());
        assert_eq!(fs::read(&target).unwrap(), b"image-0");

        // Collision without --force fails & hint names staged file
        let res2 = staged_capture(dir, 2);
        let multi_dest = OutputDestination::resolve(Some("multi.png"), dir);
        fs::write(dir.join("multi-2.png"), b"old").unwrap();
        let err = move_staged_to_output(res2.clone(), &multi_dest, false, |_| unreachable!())
            .unwrap_err();
        assert_eq!(err.code, CliErrorCode::InvalidArguments);
        let hint = err.hint.unwrap();
        assert!(hint.contains("--force"));
        assert!(hint.contains(&res2.files[1].path));

        // --force overwrites without leaving temp files
        let written_force =
            move_staged_to_output(res2, &multi_dest, true, |_| unreachable!()).unwrap();
        assert_eq!(
            written_force
                .files
                .iter()
                .map(|f| Path::new(&f.path).file_name().unwrap().to_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["multi-1.png", "multi-2.png"]
        );
        assert_eq!(fs::read(dir.join("multi-2.png")).unwrap(), b"image-1");
        let leftovers: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".snapshotty-"))
            .collect();
        assert!(leftovers.is_empty());

        // Directory keeps staging names
        let res3 = staged_capture(dir, 2);
        let dir_dest = OutputDestination::resolve(Some("out/"), dir);
        let written_dir =
            move_staged_to_output(res3, &dir_dest, false, |_| unreachable!()).unwrap();
        assert_eq!(
            written_dir.files[0].path,
            dir.join("out/snapshotty-cli-0.png").to_string_lossy()
        );
        assert_eq!(
            written_dir.files[1].path,
            dir.join("out/snapshotty-cli-1.png").to_string_lossy()
        );

        // Stdout '-' streams single file and deletes staged copy
        let res4 = staged_capture(dir, 1);
        let staged_path = res4.files[0].path.clone();
        let mut streamed = Vec::new();
        let written_stdout =
            move_staged_to_output(res4, &OutputDestination::StandardOutput, false, |bytes| {
                streamed.extend_from_slice(bytes);
                Ok(())
            })
            .unwrap();
        assert_eq!(streamed, b"image-0");
        assert_eq!(written_stdout.files[0].path, "-");
        assert!(!Path::new(&staged_path).exists());

        // Stdout '-' rejects multi-file capture
        let res5 = staged_capture(dir, 2);
        let err_multi = move_staged_to_output(
            res5,
            &OutputDestination::StandardOutput,
            false,
            |_| unreachable!(),
        )
        .unwrap_err();
        assert_eq!(err_multi.code, CliErrorCode::InvalidArguments);
    }

    #[test]
    fn deliver_recording_respects_force_and_rejects_stdout() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let staged = dir.join("rec.mov");
        fs::write(&staged, b"video").unwrap();

        let err_stdout = deliver_recording(
            &staged.to_string_lossy(),
            &OutputDestination::StandardOutput,
            false,
        )
        .unwrap_err();
        assert_eq!(err_stdout.code, CliErrorCode::InvalidArguments);

        let target = dir.join("out.mov");
        fs::write(&target, b"old").unwrap();
        let err_exists = deliver_recording(
            &staged.to_string_lossy(),
            &OutputDestination::File(target.clone()),
            false,
        )
        .unwrap_err();
        assert_eq!(err_exists.code, CliErrorCode::InvalidArguments);
        assert!(err_exists.hint.unwrap().contains("--force"));

        let final_path = deliver_recording(
            &staged.to_string_lossy(),
            &OutputDestination::File(target.clone()),
            true,
        )
        .unwrap();
        assert_eq!(final_path, target.to_string_lossy());
        assert_eq!(fs::read(&target).unwrap(), b"video");
        assert!(!staged.exists());
    }
}
