use crate::SnapshottyPaths;
use chrono::{Duration, Local, NaiveDate};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLogLevel {
    Dbg,
    Inf,
    Wrn,
    Err,
    Crs,
}

impl DiagnosticLogLevel {
    pub fn code(self) -> &'static str {
        match self {
            Self::Dbg => "DBG",
            Self::Inf => "INF",
            Self::Wrn => "WRN",
            Self::Err => "ERR",
            Self::Crs => "CRS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticLogCategory {
    System,
    Capture,
    Recording,
    Editor,
    Action,
    Ui,
    Lifecycle,
    Update,
    Annotate,
    Ocr,
    Clipboard,
    Export,
    Preferences,
    Cloud,
    History,
    FileAccess,
}

impl DiagnosticLogCategory {
    pub fn name(self) -> &'static str {
        match self {
            Self::System => "SYSTEM",
            Self::Capture => "CAPTURE",
            Self::Recording => "RECORDING",
            Self::Editor => "EDITOR",
            Self::Action => "ACTION",
            Self::Ui => "UI",
            Self::Lifecycle => "LIFECYCLE",
            Self::Update => "UPDATE",
            Self::Annotate => "ANNOTATE",
            Self::Ocr => "OCR",
            Self::Clipboard => "CLIPBOARD",
            Self::Export => "EXPORT",
            Self::Preferences => "PREFERENCES",
            Self::Cloud => "CLOUD",
            Self::History => "HISTORY",
            Self::FileAccess => "FILE_ACCESS",
        }
    }
}

pub struct DiagnosticLogger {
    logs_dir: PathBuf,
    enabled: Mutex<bool>,
    write_lock: Mutex<()>,
}

static GLOBAL_LOGGER: OnceLock<DiagnosticLogger> = OnceLock::new();

impl DiagnosticLogger {
    pub const DEFAULT_RETENTION_DAYS: u32 = 3;

    pub fn global() -> &'static Self {
        GLOBAL_LOGGER.get_or_init(|| Self::new(SnapshottyPaths::resolve().logs_dir(), true))
    }

    pub fn new(logs_dir: PathBuf, enabled: bool) -> Self {
        Self {
            logs_dir,
            enabled: Mutex::new(enabled),
            write_lock: Mutex::new(()),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Ok(mut guard) = self.enabled.lock() {
            *guard = enabled;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.lock().map(|g| *g).unwrap_or(true)
    }

    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    pub fn today_log_file(&self) -> PathBuf {
        let day = Local::now().format("%Y-%m-%d");
        self.logs_dir.join(format!("snapshotty_{day}.txt"))
    }

    pub fn start_session(&self, version: &str, previous_crash: bool) {
        let _ = fs::create_dir_all(&self.logs_dir);
        self.log(
            DiagnosticLogLevel::Inf,
            DiagnosticLogCategory::Lifecycle,
            &format!(
                "=== Snapshotty session started | version={version} | previous_crash={previous_crash} ==="
            ),
            None,
        );
    }

    pub fn log(
        &self,
        level: DiagnosticLogLevel,
        category: DiagnosticLogCategory,
        message: &str,
        context: Option<&str>,
    ) {
        if !self.is_enabled() && level != DiagnosticLogLevel::Crs {
            return;
        }
        let Ok(_guard) = self.write_lock.lock() else {
            return;
        };
        if fs::create_dir_all(&self.logs_dir).is_err() {
            return;
        }
        let path = self.today_log_file();
        let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
            return;
        };
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let ctx_suffix = context.map(|c| format!(" [{c}]")).unwrap_or_default();
        let _ = writeln!(
            file,
            "[{ts}] [{}] [{}] {message}{ctx_suffix}",
            level.code(),
            category.name()
        );
    }

    pub fn cleanup_old_logs(&self, retention_days: u32) -> usize {
        let clamped = retention_days.clamp(1, 30) as i64;
        let cutoff = Local::now().date_naive() - Duration::days(clamped);
        let Ok(entries) = fs::read_dir(&self.logs_dir) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if let Some(date_str) = s
                .strip_prefix("snapshotty_")
                .and_then(|r| r.strip_suffix(".txt"))
                && let Ok(file_date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
                && file_date < cutoff
                && fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        removed
    }

    pub fn list_retained_logs(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(&self.logs_dir) else {
            return Vec::new();
        };
        let mut out: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("snapshotty_") && s.ends_with(".txt"))
                    .unwrap_or(false)
            })
            .collect();
        out.sort();
        out
    }
}

pub struct CrashSentinel {
    marker_path: PathBuf,
}

impl CrashSentinel {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            marker_path: state_dir.join(".session-active"),
        }
    }

    /// Checks whether a previous session left the active marker behind, then arms it for this run.
    pub fn check_and_arm(&self) -> bool {
        let crashed = if let Ok(raw) = fs::read_to_string(&self.marker_path) {
            let pid_alive = raw
                .lines()
                .next()
                .and_then(|line| line.trim().parse::<u32>().ok())
                .is_some_and(|pid| {
                    pid != std::process::id() && Path::new(&format!("/proc/{pid}")).exists()
                });
            !pid_alive
        } else {
            false
        };
        if let Some(parent) = self.marker_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = format!("{}\n{}", std::process::id(), Local::now().to_rfc3339());
        let _ = fs::write(&self.marker_path, payload);
        crashed
    }

    pub fn mark_terminated(&self) {
        let _ = fs::remove_file(&self.marker_path);
    }
}

pub struct ProblemReportArchive;

impl ProblemReportArchive {
    pub fn make_archive(
        logger: &DiagnosticLogger,
        out_dir: &Path,
        app_version: &str,
    ) -> anyhow::Result<PathBuf> {
        fs::create_dir_all(out_dir)?;
        // Clean older archives in temp report folder.
        if let Ok(entries) = fs::read_dir(out_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.starts_with("snapshotty-problem-report-") && s.ends_with(".zip"))
                    .unwrap_or(false)
                {
                    let _ = fs::remove_file(p);
                }
            }
        }

        let ts = Local::now().format("%Y%m%d-%H%M%S");
        let zip_path = out_dir.join(format!("snapshotty-problem-report-{ts}.zip"));
        let logs = logger.list_retained_logs();

        let file = fs::File::create(&zip_path)?;
        let mut zip = ZipWriter::new(file);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

        let readme = format!(
            "Snapshotty Problem Report\nGenerated: {}\nVersion: {}\nLog Count: {}\nLogs Dir: {}\nIssue Tracker: https://github.com/snapshotty/snapshotty/issues/new\n",
            Local::now().to_rfc3339(),
            app_version,
            logs.len(),
            logger.logs_dir().display()
        );
        zip.start_file("README.txt", opts)?;
        zip.write_all(readme.as_bytes())?;

        for log_path in logs {
            if let (Some(name), Ok(bytes)) = (
                log_path.file_name().and_then(|n| n.to_str()),
                fs::read(&log_path),
            ) {
                zip.start_file(format!("diagnostic-logs/{name}"), opts)?;
                zip.write_all(&bytes)?;
            }
        }
        zip.finish()?;
        Ok(zip_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problem_report_zip_includes_readme_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let logger = DiagnosticLogger::new(dir.path().join("logs"), true);
        logger.start_session("1.0.0", false);
        logger.log(
            DiagnosticLogLevel::Inf,
            DiagnosticLogCategory::Capture,
            "captured frame",
            None,
        );
        let zip_path =
            ProblemReportArchive::make_archive(&logger, &dir.path().join("out"), "1.0.0").unwrap();
        assert!(zip_path.exists());
        let file = fs::File::open(zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        assert!(archive.by_name("README.txt").is_ok());
        assert!(archive.len() >= 2);
    }

    #[test]
    fn crash_sentinel_detects_unclean_exit() {
        let dir = tempfile::tempdir().unwrap();
        let sentinel = CrashSentinel::new(dir.path());
        assert!(!sentinel.check_and_arm());
        assert!(sentinel.check_and_arm());
        sentinel.mark_terminated();
        assert!(!sentinel.check_and_arm());
    }
}
