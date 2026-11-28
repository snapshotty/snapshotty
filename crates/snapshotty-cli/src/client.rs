use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use snapshotty_core::SnapshottyPaths;
use snapshotty_proto::{
    CliError, CliErrorCode, HelloRequest, HelloResponse, PROTOCOL_VERSION, WireRequest,
    WireResponse, read_frame, write_frame,
};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::output::expand_tilde;

pub const APP_PATH_ENV_KEY: &str = "SNAPSHOTTY_APP_PATH";
pub const MAX_SOCKET_PATH_BYTES: usize = 107;
pub const HANDSHAKE_MAX_TIMEOUT: Duration = Duration::from_secs(5);
pub const LAUNCH_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub request_timeout: Duration,
    pub launch_timeout: Duration,
    pub allows_launch: bool,
    pub cli_version: String,
}

impl SessionOptions {
    pub fn new(
        request_timeout: Duration,
        launch_timeout: Duration,
        allows_launch: bool,
        cli_version: impl Into<String>,
    ) -> Self {
        Self {
            request_timeout,
            launch_timeout,
            allows_launch,
            cli_version: cli_version.into(),
        }
    }
}

#[derive(Debug)]
pub struct CliSocketClient {
    stream: UnixStream,
    hello: HelloResponse,
    request_timeout: Duration,
    next_id: u64,
}

impl CliSocketClient {
    pub fn open(options: &SessionOptions) -> Result<Self, CliError> {
        let socket_path = SnapshottyPaths::resolve().cli_socket_path();
        Self::open_at(&socket_path, options)
    }

    pub fn open_at(socket_path: &Path, options: &SessionOptions) -> Result<Self, CliError> {
        Self::open_with_launcher(socket_path, options, spawn_daemon)
    }

    pub fn open_with_launcher<F>(
        socket_path: &Path,
        options: &SessionOptions,
        launch_fn: F,
    ) -> Result<Self, CliError>
    where
        F: FnOnce(&Path) -> Result<(), CliError>,
    {
        let byte_len = socket_path.as_os_str().len();
        if byte_len > MAX_SOCKET_PATH_BYTES {
            return Err(CliError::new(
                CliErrorCode::AppUnavailable,
                format!("Socket path is too long: {}", socket_path.display()),
            )
            .with_hint(
                "Set SNAPSHOTTY_SOCKET to a shorter path in both the daemon and CLI environment",
            ));
        }

        let stream = match UnixStream::connect(socket_path) {
            Ok(stream) => stream,
            Err(err) if is_not_listening(&err) => {
                if !options.allows_launch {
                    return Err(CliError::new(
                        CliErrorCode::AppUnavailable,
                        "Snapshotty is not running",
                    )
                    .with_hint("Start Snapshotty, or drop --no-launch"));
                }

                let app_bin = locate_app_binary()?;
                launch_fn(&app_bin)?;
                poll_socket_connect(socket_path, options.launch_timeout)?
            }
            Err(err) => {
                return Err(CliError::new(
                    CliErrorCode::AppUnavailable,
                    format!("Could not connect to Snapshotty: {err}"),
                ));
            }
        };

        Self::from_stream(stream, &options.cli_version, options.request_timeout)
    }

    pub fn from_stream(
        stream: UnixStream,
        cli_version: &str,
        request_timeout: Duration,
    ) -> Result<Self, CliError> {
        let mut client = Self {
            stream,
            hello: HelloResponse {
                protocol_version: PROTOCOL_VERSION.to_string(),
                app_version: String::new(),
                app_build: None,
            },
            request_timeout,
            next_id: 1,
        };

        let handshake_timeout = request_timeout.min(HANDSHAKE_MAX_TIMEOUT);
        let params = HelloRequest {
            protocol_version: PROTOCOL_VERSION.to_string(),
            client_pid: std::process::id(),
            client_name: Some(format!("snapshotty/{cli_version}")),
        };
        let hello: HelloResponse = client.call_with_timeout("hello", &params, handshake_timeout)?;
        if !protocol_major_compatible(&hello.protocol_version, PROTOCOL_VERSION) {
            return Err(CliError::new(
                CliErrorCode::VersionMismatch,
                format!(
                    "Snapshotty speaks CLI protocol {}, this snapshotty command speaks {PROTOCOL_VERSION}",
                    hello.protocol_version
                ),
            )
            .with_hint("Use the snapshotty command built with the running Snapshotty daemon or update Snapshotty"));
        }
        client.hello = hello;
        Ok(client)
    }

    pub fn hello(&self) -> &HelloResponse {
        &self.hello
    }

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub fn call<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
    ) -> Result<R, CliError> {
        self.call_with_timeout(method, params, self.request_timeout)
    }

    pub fn call_with_timeout<P: Serialize, R: DeserializeOwned>(
        &mut self,
        method: &str,
        params: &P,
        timeout: Duration,
    ) -> Result<R, CliError> {
        let value = self.call_raw_with_timeout(
            method,
            serde_json::to_value(params).map_err(|e| {
                CliError::new(
                    CliErrorCode::Internal,
                    format!("Could not encode {method} request: {e}"),
                )
            })?,
            timeout,
        )?;
        serde_json::from_value(value).map_err(|e| {
            CliError::new(
                CliErrorCode::Internal,
                format!("Snapshotty sent an unreadable {method} response: {e}"),
            )
        })
    }

    pub fn call_raw_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CliError> {
        let id = self.next_id;
        self.next_id += 1;

        let req = WireRequest {
            id,
            method: method.to_string(),
            params,
        };

        let _ = self.stream.set_write_timeout(Some(timeout));
        let _ = self.stream.set_read_timeout(Some(timeout));

        if let Err(err) = write_frame(&mut self.stream, &req) {
            // Peer might have sent an error (e.g. `busy`) before closing; attempt read if broken pipe/reset.
            if !matches!(
                err.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
            ) {
                return Err(map_io_error(err, method));
            }
        }

        let response: WireResponse =
            read_frame(&mut self.stream).map_err(|err| map_io_error(err, method))?;

        if let Some(error) = response.error
            && (response.id == id || response.id == 0)
        {
            return Err(error);
        }

        if response.id != id {
            return Err(CliError::new(
                CliErrorCode::Internal,
                format!("Snapshotty answered request {}, expected {id}", response.id),
            ));
        }

        Ok(response.result.unwrap_or(Value::Null))
    }
}

fn map_io_error(err: std::io::Error, method: &str) -> CliError {
    match err.kind() {
        ErrorKind::TimedOut | ErrorKind::WouldBlock => CliError::new(
            CliErrorCode::AppUnavailable,
            format!("Snapshotty did not answer {method} in time"),
        )
        .with_hint("Retry with a larger --timeout, or run `snapshotty doctor`"),
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe => {
            CliError::new(
                CliErrorCode::AppUnavailable,
                format!("Snapshotty closed the connection during {method}"),
            )
        }
        ErrorKind::InvalidData | ErrorKind::InvalidInput => CliError::new(
            CliErrorCode::Internal,
            format!("Invalid frame during {method}: {err}"),
        ),
        _ => CliError::new(
            CliErrorCode::AppUnavailable,
            format!("Lost the connection to Snapshotty: {err}"),
        ),
    }
}

fn is_not_listening(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::NotFound | ErrorKind::ConnectionRefused
    )
}

fn poll_socket_connect(socket_path: &Path, timeout: Duration) -> Result<UnixStream, CliError> {
    let deadline = Instant::now() + timeout;
    let grace_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        std::thread::sleep(LAUNCH_POLL_INTERVAL);
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(err) if is_not_listening(&err) => {
                let now = Instant::now();
                if now >= grace_deadline && is_app_process_running() {
                    return Err(CliError::new(
                        CliErrorCode::Disabled,
                        "Snapshotty is running, but its Command Line integration is disabled",
                    )
                    .with_hint("Enable Snapshotty -> Settings -> Command Line -> Enable CLI"));
                }
                if now >= deadline {
                    return Err(CliError::new(
                        CliErrorCode::LaunchTimeout,
                        format!(
                            "Snapshotty did not start accepting requests within {} s",
                            timeout.as_secs()
                        ),
                    )
                    .with_hint(
                        "Finish Snapshotty onboarding if it is showing, or retry with a larger --launch-timeout",
                    ));
                }
            }
            Err(err) => {
                return Err(CliError::new(
                    CliErrorCode::AppUnavailable,
                    format!("Could not connect to Snapshotty: {err}"),
                ));
            }
        }
    }
}

fn is_app_process_running() -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm"))
            && comm.trim() == "snapshotty-app"
        {
            return true;
        }
    }
    false
}

pub fn locate_app_binary() -> Result<PathBuf, CliError> {
    if let Ok(override_path) = std::env::var(APP_PATH_ENV_KEY) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let expanded = expand_tilde(trimmed);
            if is_executable_file(&expanded) {
                return Ok(expanded);
            }
            return Err(CliError::new(
                CliErrorCode::InvalidArguments,
                format!(
                    "{APP_PATH_ENV_KEY} does not point to an executable binary: {}",
                    expanded.display()
                ),
            ));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(dir) = resolved.parent() {
            let sibling = dir.join("snapshotty-app");
            if is_executable_file(&sibling) {
                return Ok(sibling);
            }
        }
    }

    if let Ok(path_env) = std::env::var("PATH") {
        for entry in std::env::split_paths(&path_env) {
            let candidate = entry.join("snapshotty-app");
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }

    Err(
        CliError::new(CliErrorCode::AppUnavailable, "snapshotty-app was not found")
            .with_hint(format!("Install Snapshotty or set {APP_PATH_ENV_KEY}")),
    )
}

pub fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn spawn_daemon(app_bin: &Path) -> Result<(), CliError> {
    let mut cmd = Command::new(app_bin);
    cmd.args(["--daemon", "--launched-by-cli"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Ok(sock) = std::env::var("SNAPSHOTTY_SOCKET")
        && !sock.trim().is_empty()
    {
        cmd.env("SNAPSHOTTY_SOCKET", sock);
    }

    // Put the daemon in its own session so terminal signals (Ctrl-C) do not kill it.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().map_err(|e| {
        CliError::new(
            CliErrorCode::AppUnavailable,
            format!("Could not launch {}: {e}", app_bin.display()),
        )
    })?;
    Ok(())
}

pub fn exec_daemon() -> Result<(), CliError> {
    let app_bin = locate_app_binary()?;
    let mut cmd = Command::new(&app_bin);
    cmd.arg("--daemon");
    let err = cmd.exec();
    Err(CliError::new(
        CliErrorCode::AppUnavailable,
        format!("Could not exec {}: {err}", app_bin.display()),
    ))
}

pub fn parse_protocol_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor))
}

pub fn protocol_major_compatible(remote: &str, local: &str) -> bool {
    match (
        parse_protocol_version(remote),
        parse_protocol_version(local),
    ) {
        (Some((r_maj, _)), Some((l_maj, _))) => r_maj == l_maj,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use snapshotty_proto::{
        CaptureAreaParams, CliAutomationList, CliAutomationSummary, CliCaptureResult,
        CliCapturedFile, CliImageFormat, CliRect, CliStatus, StatusAuthorization, StatusPermission,
    };
    use std::os::unix::net::UnixListener;
    use tempfile::TempDir;

    fn spawn_mock_server<F>(socket_path: &Path, handler: F) -> std::thread::JoinHandle<()>
    where
        F: Fn(&WireRequest) -> Option<WireResponse> + Send + 'static,
    {
        let listener = UnixListener::bind(socket_path).unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                while let Ok(req) = read_frame::<_, WireRequest>(&mut stream) {
                    if let Some(resp) = handler(&req) {
                        let _ = write_frame(&mut stream, &resp);
                    }
                }
            }
        })
    }

    #[test]
    fn socket_handshake_and_round_trips_status_capture_area_automation_list() {
        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("cli.sock");

        let _handle = spawn_mock_server(&sock, |req| match req.method.as_str() {
            "hello" => {
                let hello: HelloRequest = serde_json::from_value(req.params.clone()).unwrap();
                assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
                assert!(hello.client_pid > 0);
                Some(WireResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResponse {
                        protocol_version: "1.1".into(),
                        app_version: "1.0.0".into(),
                        app_build: Some("100".into()),
                    })
                    .unwrap(),
                ))
            }
            "system.status" => Some(WireResponse::ok(
                req.id,
                serde_json::to_value(CliStatus {
                    app_version: "1.0.0".into(),
                    cli_enabled: true,
                    onboarding_completed: true,
                    screen_recording_permission: StatusPermission::Granted,
                    authorization: StatusAuthorization::Allowed,
                })
                .unwrap(),
            )),
            "capture.area" => {
                let params: CaptureAreaParams = serde_json::from_value(req.params.clone()).unwrap();
                assert_eq!(params.rect, CliRect::new(-1440.0, 0.0, 800.0, 600.0));
                Some(WireResponse::ok(
                    req.id,
                    serde_json::to_value(CliCaptureResult {
                        files: vec![CliCapturedFile {
                            path: "/tmp/staged.png".into(),
                            format: CliImageFormat::Png,
                            width: 1600,
                            height: 1200,
                            scale: 2.0,
                            bytes: 4096,
                            display_id: Some(1),
                            window: None,
                            matched_candidates: None,
                        }],
                        duration_ms: 42,
                    })
                    .unwrap(),
                ))
            }
            "automation.list" => Some(WireResponse::ok(
                req.id,
                serde_json::to_value(CliAutomationList {
                    automations: vec![CliAutomationSummary {
                        id: "3F2A".into(),
                        name: "Cloud Share".into(),
                        source: "area".into(),
                        steps: vec!["copyImage".into(), "uploadAndCopyLink".into()],
                        enabled: true,
                        external: true,
                    }],
                })
                .unwrap(),
            )),
            _ => None,
        });

        let opts = SessionOptions::new(
            Duration::from_secs(2),
            Duration::from_secs(1),
            false,
            "1.0.0",
        );
        let mut client = CliSocketClient::open_at(&sock, &opts).unwrap();
        assert_eq!(client.hello().app_version, "1.0.0");

        let status: CliStatus = client.call("system.status", &json!({})).unwrap();
        assert!(status.cli_enabled);
        assert_eq!(status.authorization, StatusAuthorization::Allowed);

        let cap: CliCaptureResult = client
            .call(
                "capture.area",
                &CaptureAreaParams {
                    rect: CliRect::new(-1440.0, 0.0, 800.0, 600.0),
                    options: Default::default(),
                },
            )
            .unwrap();
        assert_eq!(cap.files.len(), 1);
        assert_eq!(cap.files[0].width, 1600);

        let autos: CliAutomationList = client.call("automation.list", &json!({})).unwrap();
        assert_eq!(autos.automations.len(), 1);
        assert_eq!(autos.automations[0].id, "3F2A");
    }

    #[test]
    fn socket_rejects_major_version_mismatch_and_surfaces_id_zero_errors() {
        let tmp = TempDir::new().unwrap();
        let sock_mismatch = tmp.path().join("mismatch.sock");
        let _h1 = spawn_mock_server(&sock_mismatch, |req| {
            Some(WireResponse::ok(
                req.id,
                serde_json::to_value(HelloResponse {
                    protocol_version: "2.0".into(),
                    app_version: "2.0.0".into(),
                    app_build: None,
                })
                .unwrap(),
            ))
        });

        let opts = SessionOptions::new(
            Duration::from_secs(2),
            Duration::from_secs(1),
            false,
            "1.0.0",
        );
        let err = CliSocketClient::open_at(&sock_mismatch, &opts).unwrap_err();
        assert_eq!(err.code, CliErrorCode::VersionMismatch);

        let sock_err = tmp.path().join("err0.sock");
        let _h2 = spawn_mock_server(&sock_err, |req| {
            if req.method == "hello" {
                Some(WireResponse::ok(
                    req.id,
                    serde_json::to_value(HelloResponse {
                        protocol_version: "1.1".into(),
                        app_version: "1.0.0".into(),
                        app_build: Some("100".into()),
                    })
                    .unwrap(),
                ))
            } else {
                Some(WireResponse::err(
                    0,
                    CliError::new(CliErrorCode::InvalidArguments, "Unreadable request"),
                ))
            }
        });
        let mut client = CliSocketClient::open_at(&sock_err, &opts).unwrap();
        let call_err = client
            .call::<_, CliStatus>("system.status", &json!({}))
            .unwrap_err();
        assert_eq!(call_err.code, CliErrorCode::InvalidArguments);
        assert_eq!(call_err.message, "Unreadable request");
    }

    #[test]
    fn missing_socket_with_no_launch_returns_app_unavailable() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing.sock");
        let opts = SessionOptions::new(
            Duration::from_secs(1),
            Duration::from_secs(1),
            false,
            "1.0.0",
        );
        let err = CliSocketClient::open_at(&missing, &opts).unwrap_err();
        assert_eq!(err.code, CliErrorCode::AppUnavailable);
        assert_eq!(err.code.exit_code(), 5);
    }
}
