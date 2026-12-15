use serde::Serialize;
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::{CliError, CliErrorCode, CliStatus, StatusAuthorization, StatusPermission};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::client::{CliSocketClient, SessionOptions, is_executable_file, locate_app_binary};
use crate::output::{HumanReadable, OutputRenderer, write_stdout_str};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<CliErrorCode>,
}

impl DoctorCheck {
    pub fn pass(name: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ok: true,
            detail: detail.into(),
            hint: None,
            failure_code: None,
        }
    }

    pub fn fail(
        name: impl Into<String>,
        detail: impl Into<String>,
        hint: Option<String>,
        failure_code: Option<CliErrorCode>,
    ) -> Self {
        Self {
            name: name.into(),
            ok: false,
            detail: detail.into(),
            hint,
            failure_code,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn failure_code(&self) -> Option<CliErrorCode> {
        self.checks
            .iter()
            .find(|c| !c.ok && c.failure_code.is_some())
            .and_then(|c| c.failure_code)
    }
}

impl HumanReadable for DoctorReport {
    fn human_description(&self) -> String {
        self.checks
            .iter()
            .map(|c| {
                let mark = if c.ok { "✓" } else { "✗" };
                let mut line = format!("{mark} {}: {}", c.name, c.detail);
                if let Some(hint) = &c.hint {
                    line.push_str(&format!("\n    hint: {hint}"));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn install_hint(executable: Option<&Path>) -> String {
    let target = executable
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/local/bin/snapshotty".to_string());
    let quoted = format!("'{}'", target.replace('\'', "'\\''"));
    format!("ln -sfn {quoted} ~/.local/bin/snapshotty")
}

pub fn path_check(path_env: &str, executable: Option<&Path>) -> DoctorCheck {
    let found = std::env::split_paths(path_env)
        .map(|dir| dir.join("snapshotty"))
        .find(|candidate| is_executable_file(candidate));

    let Some(found) = found else {
        return DoctorCheck::fail(
            "path",
            "snapshotty is not on PATH",
            Some(install_hint(executable)),
            None,
        );
    };

    let resolved = std::fs::canonicalize(&found).unwrap_or_else(|_| found.clone());
    if let Some(exe) = executable {
        let exe_resolved = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        if resolved != exe_resolved {
            return DoctorCheck::fail(
                "path",
                format!(
                    "{} runs {}, not this snapshotty",
                    found.display(),
                    resolved.display()
                ),
                Some(format!(
                    "Point the link at the snapshotty binary you use: {}",
                    install_hint(executable)
                )),
                None,
            );
        }
    }

    DoctorCheck::pass(
        "path",
        format!("{} → {}", found.display(), resolved.display()),
    )
}

pub fn status_checks(status: &CliStatus) -> Vec<DoctorCheck> {
    let mut checks = Vec::with_capacity(4);

    if status.cli_enabled {
        checks.push(DoctorCheck::pass("command line access", "enabled"));
    } else {
        checks.push(DoctorCheck::fail(
            "command line access",
            "disabled",
            Some("Enable Settings → Command Line → Command line access".to_string()),
            Some(CliErrorCode::Disabled),
        ));
    }

    if status.onboarding_completed {
        checks.push(DoctorCheck::pass("onboarding", "completed"));
    } else {
        checks.push(DoctorCheck::fail(
            "onboarding",
            "not completed",
            Some("Open Snapshotty and finish setup".to_string()),
            Some(CliErrorCode::OnboardingIncomplete),
        ));
    }

    match status.screen_recording_permission {
        StatusPermission::Granted => {
            checks.push(DoctorCheck::pass("capture backend", "ready"));
        }
        StatusPermission::Denied => {
            checks.push(DoctorCheck::fail(
                "capture backend",
                "denied",
                Some("Allow screen sharing for Snapshotty when your desktop asks".to_string()),
                Some(CliErrorCode::PermissionDenied),
            ));
        }
        StatusPermission::Unavailable => {
            checks.push(DoctorCheck::fail(
                "capture backend",
                "no desktop portal or GNOME extension answered",
                Some(
                    "Install xdg-desktop-portal with a ScreenCast backend for your desktop, or \
                     install the Snapshotty GNOME extension (Settings → General), then relaunch Snapshotty"
                        .to_string(),
                ),
                Some(CliErrorCode::PermissionDenied),
            ));
        }
    }

    match status.authorization {
        StatusAuthorization::Allowed => {
            checks.push(DoctorCheck::pass("authorization", "this app is allowed"));
        }
        StatusAuthorization::Undetermined => {
            checks.push(DoctorCheck::pass(
                "authorization",
                "not asked yet; Snapshotty asks on the first capture",
            ));
        }
        StatusAuthorization::Denied => {
            checks.push(DoctorCheck::fail(
                "authorization",
                "this app was denied",
                Some(
                    "Remove it from Settings → Command Line → Allowed apps, then retry".to_string(),
                ),
                Some(CliErrorCode::NotAuthorized),
            ));
        }
    }

    checks
}

pub fn collect_doctor_report(
    cli_version: &str,
    request_timeout: Duration,
    launch_timeout: Duration,
    socket_path: &Path,
) -> DoctorReport {
    let mut checks = Vec::new();
    let executable: Option<PathBuf> = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    let exe_str = executable
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    checks.push(DoctorCheck::pass(
        "cli",
        format!("{cli_version} at {exe_str}"),
    ));

    let path_env = std::env::var("PATH").unwrap_or_default();
    checks.push(path_check(&path_env, executable.as_deref()));

    match locate_app_binary() {
        Ok(app_bin) => checks.push(DoctorCheck::pass("app", app_bin.to_string_lossy())),
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "app",
                err.message,
                err.hint,
                Some(err.code),
            ));
        }
    }

    // Doctor NEVER launches the daemon.
    let opts = SessionOptions::new(request_timeout, launch_timeout, false, cli_version);
    match CliSocketClient::open_at(socket_path, &opts) {
        Ok(mut client) => {
            checks.push(DoctorCheck::pass(
                "connection",
                format!(
                    "Snapshotty {} on {}",
                    client.hello().app_version,
                    socket_path.display()
                ),
            ));
            match client.call::<_, CliStatus>("system.status", &serde_json::json!({})) {
                Ok(status) => checks.extend(status_checks(&status)),
                Err(err) => {
                    checks.push(DoctorCheck::fail(
                        "status",
                        err.message,
                        err.hint,
                        Some(err.code),
                    ));
                }
            }
        }
        Err(err) if err.code == CliErrorCode::AppUnavailable => {
            checks.push(DoctorCheck::fail(
                "connection",
                format!(
                    "Snapshotty daemon is not running, so command line access, onboarding and permissions were not checked (socket: {})",
                    socket_path.display()
                ),
                Some("Start Snapshotty or run `snapshotty daemon`, then run `snapshotty doctor` again".to_string()),
                None,
            ));
        }
        Err(err) => {
            checks.push(DoctorCheck::fail(
                "connection",
                err.message,
                err.hint,
                Some(err.code),
            ));
        }
    }

    DoctorReport { checks }
}

pub fn run_doctor(
    cli_version: &str,
    request_timeout: Duration,
    launch_timeout: Duration,
    renderer: &OutputRenderer,
) -> Result<(), i32> {
    let socket_path = SnapshottyPaths::resolve().cli_socket_path();
    let report = collect_doctor_report(cli_version, request_timeout, launch_timeout, &socket_path);
    let rendered = match renderer.render(&report) {
        Ok(s) => s,
        Err(err) => {
            crate::output::write_stderr_str(&renderer.render_error(&err));
            return Err(err.code.exit_code());
        }
    };
    write_stdout_str(&rendered);

    if let Some(code) = report.failure_code() {
        return Err(code.exit_code());
    }
    Ok(())
}

#[allow(dead_code)]
fn _err_unused(_: CliError) {}

#[cfg(test)]
mod tests {
    use super::*;
    use snapshotty_proto::{
        HelloResponse, PROTOCOL_VERSION, WireRequest, WireResponse, read_frame, write_frame,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    fn make_executable(dir: &Path, rel: &str) -> PathBuf {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"#!/bin/sh\n").unwrap();
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        fs::canonicalize(p).unwrap()
    }

    #[test]
    fn doctor_path_check_and_status_checks() {
        let tmp = TempDir::new().unwrap();
        let exe = make_executable(tmp.path(), "opt/snapshotty");
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(&exe, bin.join("snapshotty")).unwrap();

        let ok = path_check(&format!("/nonexistent:{}", bin.display()), Some(&exe));
        assert!(ok.ok, "{}", ok.detail);

        let missing = path_check(&tmp.path().to_string_lossy(), Some(&exe));
        assert!(!missing.ok);
        assert!(missing.failure_code.is_none());
        assert!(missing.hint.is_some());

        let other = make_executable(tmp.path(), "other/snapshotty");
        let mismatch = path_check(&other.parent().unwrap().to_string_lossy(), Some(&exe));
        assert!(!mismatch.ok);
        assert!(mismatch.failure_code.is_none());

        let checks = status_checks(&CliStatus {
            app_version: "1.0.0".into(),
            cli_enabled: true,
            onboarding_completed: true,
            screen_recording_permission: StatusPermission::Denied,
            authorization: StatusAuthorization::Undetermined,
        });
        assert_eq!(checks.len(), 4);
        let report = DoctorReport { checks };
        assert_eq!(report.failure_code(), Some(CliErrorCode::PermissionDenied));
        assert!(
            report
                .human_description()
                .contains("✗ capture backend: denied")
        );
    }

    #[test]
    fn doctor_runs_against_mock_socket_without_launching() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("doc.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                while let Ok(req) = read_frame::<_, WireRequest>(&mut stream) {
                    let resp = match req.method.as_str() {
                        "hello" => WireResponse::ok(
                            req.id,
                            serde_json::to_value(HelloResponse {
                                protocol_version: PROTOCOL_VERSION.into(),
                                app_version: "1.0.0".into(),
                                app_build: None,
                            })
                            .unwrap(),
                        ),
                        "system.status" => WireResponse::ok(
                            req.id,
                            serde_json::to_value(CliStatus {
                                app_version: "1.0.0".into(),
                                cli_enabled: false,
                                onboarding_completed: true,
                                screen_recording_permission: StatusPermission::Granted,
                                authorization: StatusAuthorization::Allowed,
                            })
                            .unwrap(),
                        ),
                        _ => unreachable!(),
                    };
                    let _ = write_frame(&mut stream, &resp);
                }
            }
        });

        let report = collect_doctor_report(
            "1.0.0",
            Duration::from_secs(2),
            Duration::from_secs(1),
            &sock,
        );
        assert!(report.checks.iter().any(|c| c.name == "connection" && c.ok));
        assert!(report.checks.iter().any(|c| c.name == "command line access"
            && !c.ok
            && c.failure_code == Some(CliErrorCode::Disabled)));
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.name == "capture backend" && c.ok)
        );
    }
}
