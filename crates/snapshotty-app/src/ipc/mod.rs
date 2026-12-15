//! Framed Unix domain socket CLI/MCP IPC server, peer identity & interactive
//! authorization modal, `snapshotty://` deep-link router, and automation runtime bridge.

pub mod auth_dialog;
pub mod automation_env;
pub mod deeplink;
pub mod peer;
pub mod recipe_import;

pub use automation_env::{
    execute_automation_sync, list_cli_automations, start_automation_event_monitors,
};
pub use deeplink::route_deeplink;
pub use peer::{CallerIdentity, peer_credentials, resolve_caller};

use crate::backend::{
    DisplayBackend, GlobalHotkeyManager, RecordingLifecycleState, ScreenRecordingManager,
    StartRecordingRequest,
};
use crate::state::AppContext;
use auth_dialog::authorize_cli_caller;
use image::DynamicImage;
use serde::de::DeserializeOwned;
use snapshotty_automations::AutomationInvocation;
use snapshotty_config::{CliCallerDecision, ImageFormatOption, VideoFormat, VideoQuality};
use snapshotty_core::{Rect, SnapshottyPaths};
use snapshotty_media::{ImageEncoder, ImageEncoderSupport};
use snapshotty_proto::{
    CaptureAreaParams, CaptureOptions, CaptureScreenParams, CaptureWindowParams, CliAppList,
    CliAutomationRunParams, CliCaptureResult, CliCapturedFile, CliDisplayList, CliError,
    CliErrorCode, CliImageFormat, CliRecordedFile, CliRecordingInfo, CliRecordingResult,
    CliRecordingState, CliRecordingStatus, CliRect, CliStatus, CliVideoFormat, CliVideoQuality,
    CliWindow, CliWindowList, HelloRequest, HelloResponse, ListWindowsParams, PROTOCOL_VERSION,
    RecordAreaParams, RecordScreenParams, RecordStopParams, RecordWindowParams,
    StatusAuthorization, StatusPermission, WireRequest, WireResponse, read_frame, write_frame,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_CONCURRENT_CONNS: usize = 8;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const AUTOMATION_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub struct CliIpcServer {
    socket_path: PathBuf,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl CliIpcServer {
    pub fn spawn(
        ctx: Arc<AppContext>,
        display: Arc<DisplayBackend>,
        recorder: Arc<ScreenRecordingManager>,
    ) -> anyhow::Result<Self> {
        let socket_path = ctx.paths.cli_socket_path();
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }

        // Remove stale socket only if nobody is actively listening.
        if socket_path.exists() {
            if UnixStream::connect(&socket_path).is_ok() {
                anyhow::bail!(
                    "Another Snapshotty daemon is already listening on {}",
                    socket_path.display()
                );
            }
            let _ = fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)?;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
        listener.set_nonblocking(true)?;

        sweep_old_cli_captures(&ctx.paths);

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = stop.clone();
        let sock_clone = socket_path.clone();

        std::thread::Builder::new()
            .name("snapshotty-ipc-accept".into())
            .spawn(move || {
                let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
                let mut last_sweep = Instant::now();
                while !stop_clone.load(Ordering::Relaxed) {
                    if last_sweep.elapsed() > Duration::from_secs(3600) {
                        sweep_old_cli_captures(&ctx.paths);
                        last_sweep = Instant::now();
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let Ok(permit) = permits.clone().try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let ctx = ctx.clone();
                            let display = display.clone();
                            let recorder = recorder.clone();
                            std::thread::spawn(move || {
                                let _permit = permit;
                                handle_connection(stream, ctx, display, recorder);
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                let _ = fs::remove_file(&sock_clone);
            })?;

        Ok(Self { socket_path, stop })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for CliIpcServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn handle_connection(
    mut stream: UnixStream,
    ctx: Arc<AppContext>,
    display: Arc<DisplayBackend>,
    recorder: Arc<ScreenRecordingManager>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let Ok(creds) = peer_credentials(&stream) else {
        return;
    };
    if creds.uid != peer::current_uid() {
        return;
    }

    let first_req: WireRequest = match read_frame(&mut stream) {
        Ok(r) => r,
        Err(_) => return,
    };
    if first_req.method != "hello" {
        let _ = write_frame(
            &mut stream,
            &WireResponse::err(
                first_req.id,
                CliError::new(
                    CliErrorCode::InvalidArguments,
                    "Expected 'hello' as first frame",
                ),
            ),
        );
        return;
    }
    let hello: HelloRequest = match serde_json::from_value(first_req.params) {
        Ok(h) => h,
        Err(err) => {
            let _ = write_frame(
                &mut stream,
                &WireResponse::err(
                    first_req.id,
                    CliError::new(CliErrorCode::InvalidArguments, err.to_string()),
                ),
            );
            return;
        }
    };
    let _ = &hello.client_name;

    let identity = resolve_caller(creds.pid);
    let hello_resp = HelloResponse {
        protocol_version: PROTOCOL_VERSION.to_string(),
        app_version: ctx.app_version.clone(),
        app_build: Some(ctx.app_build.clone()),
    };
    let hello_json = serde_json::to_value(&hello_resp).unwrap_or_default();
    if write_frame(&mut stream, &WireResponse::ok(first_req.id, hello_json)).is_err() {
        return;
    }

    let mut session_authorized = false;

    loop {
        let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
        let req: WireRequest = match read_frame(&mut stream) {
            Ok(r) => r,
            Err(_) => break,
        };

        let is_auto = req.method == "automation.run";
        let _ = stream.set_write_timeout(Some(if is_auto {
            AUTOMATION_TIMEOUT
        } else {
            IDLE_TIMEOUT
        }));

        ctx.is_cli_active.store(true, Ordering::Relaxed);
        let resp = dispatch_rpc(
            &ctx,
            &display,
            &recorder,
            &identity,
            &mut session_authorized,
            req,
        );
        ctx.is_cli_active.store(false, Ordering::Relaxed);

        if write_frame(&mut stream, &resp).is_err() {
            break;
        }
    }
}

fn requires_caller_auth(method: &str) -> bool {
    !matches!(
        method,
        "system.status" | "agent.tools" | "agent.call" | "ui.deeplink" | "ui.trigger"
    )
}

fn authorization_status(ctx: &AppContext, identity: &CallerIdentity) -> StatusAuthorization {
    let prefs = ctx.prefs();
    match prefs
        .cli_approved_callers
        .iter()
        .find(|c| c.key == identity.key || (!identity.path.is_empty() && c.path == identity.path))
        .map(|c| c.decision)
    {
        Some(CliCallerDecision::Allow) => StatusAuthorization::Allowed,
        Some(CliCallerDecision::Deny) => StatusAuthorization::Denied,
        None => StatusAuthorization::Undetermined,
    }
}

fn parse_params<T: DeserializeOwned>(method: &str, v: serde_json::Value) -> Result<T, CliError> {
    serde_json::from_value(v).map_err(|err| {
        CliError::new(
            CliErrorCode::InvalidArguments,
            format!("Invalid params for {method}: {err}"),
        )
    })
}

fn dispatch_rpc(
    ctx: &Arc<AppContext>,
    display: &Arc<DisplayBackend>,
    recorder: &Arc<ScreenRecordingManager>,
    identity: &CallerIdentity,
    session_authorized: &mut bool,
    req: WireRequest,
) -> WireResponse {
    if let Some(agent_res) = ctx
        .agent_bridge
        .dispatch_wire_method(&req.method, &req.params)
    {
        return match agent_res {
            Ok(val) => WireResponse::ok(req.id, val),
            Err(err) => WireResponse::err(req.id, err),
        };
    }

    if requires_caller_auth(&req.method) && !*session_authorized {
        if let Err(err) = authorize_cli_caller(ctx, identity, &req.method) {
            return WireResponse::err(req.id, err);
        }
        *session_authorized = true;
    }

    match dispatch_rpc_inner(ctx, display, recorder, identity, &req) {
        Ok(val) => WireResponse::ok(req.id, val),
        Err(err) => WireResponse::err(req.id, err),
    }
}

fn dispatch_rpc_inner(
    ctx: &Arc<AppContext>,
    display: &Arc<DisplayBackend>,
    recorder: &Arc<ScreenRecordingManager>,
    identity: &CallerIdentity,
    req: &WireRequest,
) -> Result<serde_json::Value, CliError> {
    match req.method.as_str() {
        "system.status" => {
            let prefs = ctx.prefs();
            let status = CliStatus {
                app_version: ctx.app_version.clone(),
                cli_enabled: prefs.general.cli_enabled,
                onboarding_completed: prefs.general.onboarding_completed,
                // The wire name predates the Linux port. It now means "a capture path exists":
                // the portal or the GNOME extension answers.
                screen_recording_permission: if display.capture_backend_ready() {
                    StatusPermission::Granted
                } else {
                    StatusPermission::Unavailable
                },
                authorization: authorization_status(ctx, identity),
            };
            Ok(serde_json::to_value(status).unwrap_or_default())
        }

        "list.displays" => {
            let displays = display.list_cli_displays();
            Ok(serde_json::to_value(CliDisplayList { displays }).unwrap_or_default())
        }

        "list.windows" => {
            let params: ListWindowsParams = parse_params("list.windows", req.params.clone())?;
            let mut windows = display.list_windows(params.include_offscreen);
            if let Some(app_filter) = params
                .app
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let needle = app_filter.to_ascii_lowercase();
                windows.retain(|w| {
                    w.app.name.to_ascii_lowercase().contains(&needle)
                        || w.app
                            .bundle_id
                            .as_deref()
                            .is_some_and(|b| b.to_ascii_lowercase().contains(&needle))
                });
            }
            Ok(serde_json::to_value(CliWindowList { windows }).unwrap_or_default())
        }

        "list.apps" => {
            let apps = display.list_apps();
            Ok(serde_json::to_value(CliAppList { apps }).unwrap_or_default())
        }

        "capture.screen" => {
            let params: CaptureScreenParams = parse_params("capture.screen", req.params.clone())?;
            let started = Instant::now();
            let shots = display
                .capture_display_selector(&params.display, params.options.show_cursor)
                .map_err(|e| CliError::new(CliErrorCode::TargetNotFound, e.to_string()))?;
            let mut files = Vec::with_capacity(shots.len());
            for (disp, img) in shots {
                let staged = stage_captured_image(
                    &ctx.paths,
                    &img,
                    &params.options,
                    disp.scale,
                    Some(disp.id),
                    None,
                    None,
                )?;
                files.push(staged);
            }
            let res = CliCaptureResult {
                files,
                duration_ms: started.elapsed().as_millis() as u64,
            };
            Ok(serde_json::to_value(res).unwrap_or_default())
        }

        "capture.window" => {
            let params: CaptureWindowParams = parse_params("capture.window", req.params.clone())?;
            let started = Instant::now();
            let (win, matched) = display.match_window(&params.window)?;
            let (captured_win, img) = display
                .capture_window(win.id, params.options.window_shadow)
                .map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;
            let scale = display
                .list_cli_displays()
                .iter()
                .find(|d| Some(d.id) == captured_win.display_id)
                .map(|d| d.scale)
                .unwrap_or(1.0);
            let staged = stage_captured_image(
                &ctx.paths,
                &img,
                &params.options,
                scale,
                captured_win.display_id,
                Some(captured_win),
                Some(matched),
            )?;
            let res = CliCaptureResult {
                files: vec![staged],
                duration_ms: started.elapsed().as_millis() as u64,
            };
            Ok(serde_json::to_value(res).unwrap_or_default())
        }

        "capture.area" => {
            let params: CaptureAreaParams = parse_params("capture.area", req.params.clone())?;
            let started = Instant::now();
            let rect = Rect::new(
                params.rect.x,
                params.rect.y,
                params.rect.width,
                params.rect.height,
            );
            let img = display
                .capture_area(rect, params.options.show_cursor)
                .map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;
            let staged =
                stage_captured_image(&ctx.paths, &img, &params.options, 1.0, None, None, None)?;
            let res = CliCaptureResult {
                files: vec![staged],
                duration_ms: started.elapsed().as_millis() as u64,
            };
            Ok(serde_json::to_value(res).unwrap_or_default())
        }

        "record.screen" => {
            let params: RecordScreenParams = parse_params("record.screen", req.params.clone())?;
            let displays = display.list_cli_displays();
            let chosen = match params.display {
                snapshotty_proto::DisplaySelector::Named(
                    snapshotty_proto::DisplayNamedSelector::Main,
                ) => displays
                    .iter()
                    .find(|d| d.is_main)
                    .or(displays.first())
                    .cloned(),
                snapshotty_proto::DisplaySelector::Id(id) => {
                    displays.iter().find(|d| d.id == id).cloned()
                }
                snapshotty_proto::DisplaySelector::Named(
                    snapshotty_proto::DisplayNamedSelector::All,
                ) => {
                    return Err(CliError::new(
                        CliErrorCode::InvalidArguments,
                        "--display all is not supported for recording",
                    ));
                }
            }
            .ok_or_else(|| {
                CliError::new(CliErrorCode::TargetNotFound, "Requested display not found")
            })?;
            let rect = Rect::new(
                chosen.frame.x,
                chosen.frame.y,
                chosen.frame.width,
                chosen.frame.height,
            );
            start_cli_recording(
                recorder,
                rect,
                Some(chosen.id),
                None,
                None,
                &params.options,
                params.output,
            )
        }

        "record.window" => {
            let params: RecordWindowParams = parse_params("record.window", req.params.clone())?;
            let (win, matched) = display.match_window(&params.window)?;
            let rect = Rect::new(win.frame.x, win.frame.y, win.frame.width, win.frame.height);
            start_cli_recording(
                recorder,
                rect,
                win.display_id,
                Some(win),
                Some(matched),
                &params.options,
                params.output,
            )
        }

        "record.area" => {
            let params: RecordAreaParams = parse_params("record.area", req.params.clone())?;
            let rect = Rect::new(
                params.rect.x,
                params.rect.y,
                params.rect.width,
                params.rect.height,
            );
            start_cli_recording(
                recorder,
                rect,
                None,
                None,
                None,
                &params.options,
                params.output,
            )
        }

        "record.status" => {
            let snap = recorder.status();
            let status = CliRecordingStatus {
                recording: snap.as_ref().map(snapshot_to_cli_info),
                interactive_recording_active: snap.is_some_and(|s| !s.is_cli_session),
            };
            Ok(serde_json::to_value(status).unwrap_or_default())
        }

        "record.stop" => {
            let params: RecordStopParams = parse_params("record.stop", req.params.clone())?;
            let active_snap = recorder.status().ok_or_else(|| {
                CliError::new(
                    CliErrorCode::TargetNotFound,
                    "No recording is currently active",
                )
            })?;
            let done = recorder
                .stop(params.id.as_deref())
                .map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;
            let res = CliRecordingResult {
                id: done.id,
                file: CliRecordedFile {
                    path: done.path.to_string_lossy().into_owned(),
                    format: to_cli_video_fmt(done.format),
                    width: done.width,
                    height: done.height,
                    duration_seconds: done.duration_seconds,
                    bytes: done.bytes,
                },
                output: active_snap.output_override,
            };
            Ok(serde_json::to_value(res).unwrap_or_default())
        }

        "automation.list" => {
            Ok(serde_json::to_value(list_cli_automations(ctx)).unwrap_or_default())
        }

        "automation.run" => {
            let params: CliAutomationRunParams =
                parse_params("automation.run", req.params.clone())?;
            let files = params
                .files
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect();
            let res = execute_automation_sync(
                ctx,
                display,
                recorder,
                &params.ref_id,
                files,
                AutomationInvocation::Cli,
            )?;
            Ok(serde_json::to_value(res).unwrap_or_default())
        }

        "ui.deeplink" => {
            let url = req
                .params
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| CliError::new(CliErrorCode::InvalidArguments, "Missing url"))?;
            route_deeplink(ctx, url)?;
            Ok(serde_json::json!({ "ok": true }))
        }

        "ui.trigger" => {
            let action = req
                .params
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| CliError::new(CliErrorCode::InvalidArguments, "Missing action"))?;
            let files: Vec<PathBuf> = req
                .params
                .get("files")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                        .collect()
                })
                .unwrap_or_default();
            if !GlobalHotkeyManager::dispatch_trigger_slug_with_files(ctx, action, files) {
                return Err(CliError::new(
                    CliErrorCode::TargetNotFound,
                    format!("Unknown trigger action '{action}'"),
                ));
            }
            Ok(serde_json::json!({ "ok": true }))
        }

        other => Err(CliError::new(
            CliErrorCode::UnknownMethod,
            format!("Unknown RPC method '{other}'"),
        )),
    }
}

fn start_cli_recording(
    recorder: &ScreenRecordingManager,
    rect: Rect,
    display_id: Option<u32>,
    window: Option<CliWindow>,
    matched_candidates: Option<usize>,
    opts: &snapshotty_proto::RecordingOptions,
    output: Option<snapshotty_proto::CliRecordingOutput>,
) -> Result<serde_json::Value, CliError> {
    if recorder.status().is_some() {
        return Err(CliError::new(
            CliErrorCode::Busy,
            "Another recording is already in progress",
        ));
    }
    let snap = recorder
        .start_recording(StartRecordingRequest {
            rect,
            display_id,
            window,
            matched_candidates,
            format: match opts.format {
                CliVideoFormat::Mov => VideoFormat::Mov,
                CliVideoFormat::Mp4 => VideoFormat::Mp4,
            },
            quality: match opts.quality {
                CliVideoQuality::High => VideoQuality::High,
                CliVideoQuality::Medium => VideoQuality::Medium,
                CliVideoQuality::Low => VideoQuality::Low,
            },
            fps: opts.fps,
            convert_to_gif: false,
            show_cursor: opts.show_cursor,
            system_audio: opts.system_audio,
            microphone: opts.microphone,
            record_camera: false,
            output_override: output,
            is_cli_session: true,
        })
        .map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;
    Ok(serde_json::to_value(snapshot_to_cli_info(&snap)).unwrap_or_default())
}

fn snapshot_to_cli_info(s: &crate::backend::ActiveRecordingSnapshot) -> CliRecordingInfo {
    CliRecordingInfo {
        id: s.id.clone(),
        state: match s.state {
            RecordingLifecycleState::Paused => CliRecordingState::Paused,
            RecordingLifecycleState::Stopping => CliRecordingState::Stopping,
            _ => CliRecordingState::Recording,
        },
        format: to_cli_video_fmt(s.format),
        rect: CliRect::new(s.rect.x, s.rect.y, s.rect.width, s.rect.height),
        display_id: s.display_id,
        window: s.window.clone(),
        matched_candidates: s.matched_candidates,
        elapsed_seconds: s.elapsed_seconds,
        output: s.output_override.clone(),
    }
}

fn to_cli_video_fmt(fmt: VideoFormat) -> CliVideoFormat {
    match fmt {
        VideoFormat::Mov => CliVideoFormat::Mov,
        VideoFormat::Mp4 => CliVideoFormat::Mp4,
    }
}

fn stage_captured_image(
    paths: &SnapshottyPaths,
    rgba: &image::RgbaImage,
    opts: &CaptureOptions,
    scale: f64,
    display_id: Option<u32>,
    window: Option<CliWindow>,
    matched_candidates: Option<usize>,
) -> Result<CliCapturedFile, CliError> {
    let dir = paths.cli_captures_dir();
    fs::create_dir_all(&dir).map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));

    let mut dyn_img = DynamicImage::ImageRgba8(rgba.clone());
    if let Some(max_dim) = opts.max_dimension
        && max_dim > 0
        && (dyn_img.width() > max_dim || dyn_img.height() > max_dim)
    {
        dyn_img = dyn_img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3);
    }

    let req_fmt = match opts.format {
        CliImageFormat::Png => ImageFormatOption::Png,
        CliImageFormat::Jpeg => ImageFormatOption::Jpeg,
        CliImageFormat::Webp => ImageFormatOption::Webp,
        CliImageFormat::Heic => ImageFormatOption::Heic,
        CliImageFormat::Avif => ImageFormatOption::Avif,
    };
    let actual_fmt = if ImageEncoderSupport::can_encode(req_fmt) {
        req_fmt
    } else {
        ImageFormatOption::Png
    };
    let cli_fmt = match actual_fmt {
        ImageFormatOption::Png => CliImageFormat::Png,
        ImageFormatOption::Jpeg => CliImageFormat::Jpeg,
        ImageFormatOption::Webp => CliImageFormat::Webp,
        ImageFormatOption::Heic => CliImageFormat::Heic,
        ImageFormatOption::Avif => CliImageFormat::Avif,
    };

    let file_path = dir.join(format!(
        "cli-{}.{}",
        Uuid::new_v4(),
        cli_fmt.file_extension()
    ));
    let quality = opts.quality.unwrap_or(0.92).clamp(0.1, 1.0) as f32;
    ImageEncoder::encode_to_file(
        &dyn_img,
        &file_path,
        actual_fmt,
        quality,
        scale.max(1.0),
        false,
    )
    .map_err(|e| CliError::new(CliErrorCode::Internal, e.to_string()))?;

    let bytes = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
    Ok(CliCapturedFile {
        path: file_path.to_string_lossy().into_owned(),
        format: cli_fmt,
        width: dyn_img.width(),
        height: dyn_img.height(),
        scale,
        bytes,
        display_id,
        window,
        matched_candidates,
    })
}

fn sweep_old_cli_captures(paths: &SnapshottyPaths) {
    let dir = paths.cli_captures_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let max_age = Duration::from_secs(24 * 60 * 60);
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
            && now.duration_since(mtime).unwrap_or_default() > max_age
        {
            let _ = fs::remove_file(p);
        }
    }
}
