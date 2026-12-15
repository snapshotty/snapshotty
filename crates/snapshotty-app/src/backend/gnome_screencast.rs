//! Native GNOME Shell Wayland area recording via `org.gnome.Shell.Screencast.ScreencastArea`.
//!
//! Avoids `org.gnome.Shell.Screenshot.SelectArea` (restricted by GNOME 51) by taking the
//! rectangle from Snapshotty's own selector / CLI and driving `ScreencastArea` over session
//! D-Bus while keeping the D-Bus connection alive for the whole recording, splitting pause/resume
//! spans into lossless concatenated segments, optionally recording parallel PulseAudio tracks,
//! and detecting external termination or empty container stubs.

use crate::backend::recorder::StartRecordingRequest;
use crate::state::{AppAction, AppContext};
use anyhow::{Context, Result, anyhow, bail};
use snapshotty_core::Rect;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const SCREENCAST_BUS: &str = "org.gnome.Shell.Screencast";
const SCREENCAST_PATH: &str = "/org/gnome/Shell/Screencast";
const AVAILABILITY_TTL: Duration = Duration::from_secs(10);
const MAX_RECORDING: Duration = Duration::from_secs(8 * 60 * 60);
const FILE_WATCH_INTERVAL: Duration = Duration::from_secs(1);
const MIN_PLAUSIBLE_RECORDING_BYTES: u64 = 1024;

static AVAILABILITY_CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);

/// Returns true when the current desktop session is GNOME on Wayland and
/// `org.gnome.Shell.Screencast` advertises `ScreencastSupported = true`.
///
/// The D-Bus probe runs on a short-lived dedicated thread and is cached for 10 seconds
/// so UI/hotkey/backend callers (including async tasks) never stall on repeated round trips.
pub fn area_recording_available() -> bool {
    if std::env::var_os("SNAPSHOTTY_DISABLE_GNOME_SHELL_AREA_RECORDING").is_some() {
        return false;
    }
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let is_gnome = std::env::var("XDG_CURRENT_DESKTOP")
        .map(|v| v.to_ascii_lowercase().contains("gnome"))
        .unwrap_or(false);
    if !has_wayland || !is_gnome {
        return false;
    }

    if let Ok(cache) = AVAILABILITY_CACHE.lock()
        && let Some((checked_at, available)) = *cache
        && checked_at.elapsed() < AVAILABILITY_TTL
    {
        return available;
    }

    let available = std::thread::Builder::new()
        .name("snapshotty-screencast-probe".into())
        .spawn(|| {
            let Ok(conn) = Connection::session() else {
                return false;
            };
            let Ok(proxy) = Proxy::new(&conn, SCREENCAST_BUS, SCREENCAST_PATH, SCREENCAST_BUS)
            else {
                return false;
            };
            proxy
                .get_property::<bool>("ScreencastSupported")
                .unwrap_or(false)
        })
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or(false);

    if let Ok(mut cache) = AVAILABILITY_CACHE.lock() {
        *cache = Some((Instant::now(), available));
    }
    available
}

/// Returns true when a recording request targets a desktop area or full monitor (rather than a
/// specific window) and native GNOME Shell `ScreencastArea` is available.
pub fn should_use_for_area_request(req: &StartRecordingRequest, _desktop_bounds: Rect) -> bool {
    if req.window.is_some() || req.rect.width < 2.0 || req.rect.height < 2.0 {
        return false;
    }
    area_recording_available()
}

pub fn even_positive(value: i32) -> i32 {
    let v = value.max(2);
    if v % 2 != 0 { (v - 1).max(2) } else { v }
}

pub fn normalize_area_rect(rect: Rect) -> Result<(i32, i32, i32, i32)> {
    let std_rect = rect.standardized();
    if std_rect.width < 2.0 || std_rect.height < 2.0 {
        bail!("Recording area must be at least 2×2 pixels");
    }
    Ok((
        std_rect.x.round() as i32,
        std_rect.y.round() as i32,
        even_positive(std_rect.width.round() as i32),
        even_positive(std_rect.height.round() as i32),
    ))
}

/// Builds `ScreencastArea` D-Bus options without setting a custom GStreamer pipeline
/// (GNOME 51 falls back gracefully across its native encoder chain when omitted).
pub fn screencast_options(draw_cursor: bool, fps: u32) -> HashMap<String, OwnedValue> {
    let mut opts = HashMap::new();
    opts.insert("draw-cursor".to_string(), OwnedValue::from(draw_cursor));
    opts.insert(
        "framerate".to_string(),
        OwnedValue::from(fps.clamp(15, 60) as i32),
    );
    opts
}

pub fn segment_template(base: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return base.to_path_buf();
    }
    let mut name = base.as_os_str().to_owned();
    name.push(format!(" (part {})", index + 1));
    PathBuf::from(name)
}

pub fn with_extension(template: &Path, ext: &str) -> PathBuf {
    let mut name: OsString = template.as_os_str().to_owned();
    name.push(".");
    name.push(ext.trim_start_matches('.'));
    PathBuf::from(name)
}

pub fn concat_list(segments: &[PathBuf]) -> String {
    segments
        .iter()
        .map(|seg| {
            let escaped = seg.to_string_lossy().replace('\'', r"'\''");
            format!("file '{escaped}'\n")
        })
        .collect()
}

/// Joins recorded video segments (losslessly when uniform), joins optional PulseAudio
/// tracks, muxes/transcodes to `out_path`, validates non-empty output, and cleans up
/// intermediate segment files on success.
pub fn join_and_finalize(
    video_segments: &[PathBuf],
    audio_segments: &[PathBuf],
    out_path: &Path,
) -> Result<()> {
    let videos: Vec<PathBuf> = video_segments
        .iter()
        .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .cloned()
        .collect();
    if videos.is_empty() {
        bail!("GNOME Shell area recording produced no video frames");
    }

    let audios: Vec<PathBuf> = audio_segments
        .iter()
        .filter(|p| p.is_file() && fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
        .cloned()
        .collect();

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let first_ext = videos[0]
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("webm")
        .to_ascii_lowercase();
    let out_ext = out_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4")
        .to_ascii_lowercase();

    // Fast path: 1 video segment, no external audio, matching container extension.
    if videos.len() == 1 && audios.is_empty() && first_ext == out_ext {
        let len = fs::metadata(&videos[0])?.len();
        if len < MIN_PLAUSIBLE_RECORDING_BYTES {
            let _ = fs::remove_file(&videos[0]);
            bail!("Recording is empty ({len} bytes); GNOME Shell wrote no video frames");
        }
        move_or_copy(&videos[0], out_path)?;
        return Ok(());
    }

    let work_dir = out_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);

    let joined_video = if videos.len() == 1 {
        videos[0].clone()
    } else {
        let joined = work_dir.join(format!("joined-video-{}.{first_ext}", std::process::id()));
        let list_path = work_dir.join(format!("video-concat-{}.txt", std::process::id()));
        fs::write(&list_path, concat_list(&videos)).context("Failed writing video segment list")?;
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "concat", "-safe", "0", "-i"])
            .arg(&list_path)
            .args(["-c", "copy"])
            .arg(&joined)
            .status()
            .context("Failed spawning ffmpeg to concat video segments")?;
        let _ = fs::remove_file(&list_path);
        if !status.success() || !joined.is_file() {
            let _ = fs::remove_file(&joined);
            bail!("ffmpeg video concat exited with {status}");
        }
        joined
    };

    let joined_audio = if audios.is_empty() {
        None
    } else if audios.len() == 1 {
        Some(audios[0].clone())
    } else {
        let a_ext = audios[0]
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("m4a");
        let joined = work_dir.join(format!("joined-audio-{}.{a_ext}", std::process::id()));
        let list_path = work_dir.join(format!("audio-concat-{}.txt", std::process::id()));
        fs::write(&list_path, concat_list(&audios)).context("Failed writing audio segment list")?;
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "concat", "-safe", "0", "-i"])
            .arg(&list_path)
            .args(["-c", "copy"])
            .arg(&joined)
            .status()
            .context("Failed spawning ffmpeg to concat audio segments")?;
        let _ = fs::remove_file(&list_path);
        if !status.success() || !joined.is_file() {
            let _ = fs::remove_file(&joined);
            bail!("ffmpeg audio concat exited with {status}");
        }
        Some(joined)
    };

    let tmp_out = work_dir.join(format!(
        ".finalizing-{}.{out_ext}",
        uuid::Uuid::new_v4().simple()
    ));

    let same_container_copy = first_ext == out_ext
        || (first_ext == "mkv" && (out_ext == "mp4" || out_ext == "mov"))
        || (first_ext == "mp4" && out_ext == "mov");

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&joined_video);
    if let Some(ref audio) = joined_audio {
        cmd.arg("-i").arg(audio);
    }
    if same_container_copy {
        cmd.args(["-c:v", "copy"]);
    } else {
        cmd.args([
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p",
        ]);
    }
    if joined_audio.is_some() {
        // `apad` keeps a short audio track from cutting the end off the video: the audio is padded
        // with silence and `-shortest` then ends the file with the video.
        cmd.args(["-af", "apad", "-c:a", "aac", "-b:a", "160k", "-shortest"]);
    }
    if out_ext == "mp4" {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(&tmp_out);

    let status = cmd
        .status()
        .context("Failed spawning ffmpeg to finalize GNOME Shell area recording")?;
    if !status.success() || !tmp_out.is_file() {
        let _ = fs::remove_file(&tmp_out);
        bail!("ffmpeg finalize exited with {status}");
    }

    let final_len = fs::metadata(&tmp_out)?.len();
    if final_len < MIN_PLAUSIBLE_RECORDING_BYTES {
        let _ = fs::remove_file(&tmp_out);
        bail!("Recording is empty ({final_len} bytes); GNOME Shell wrote no video frames");
    }

    move_or_copy(&tmp_out, out_path)?;

    if joined_video != videos[0] && !videos.contains(&joined_video) {
        let _ = fs::remove_file(&joined_video);
    }
    for v in &videos {
        let _ = fs::remove_file(v);
    }
    if let Some(ref audio) = joined_audio
        && !audios.contains(audio)
    {
        let _ = fs::remove_file(audio);
    }
    for a in &audios {
        let _ = fs::remove_file(a);
    }

    Ok(())
}

enum ControlMsg {
    Pause(Sender<Result<()>>),
    Resume(Sender<Result<()>>),
    Stop {
        discard: bool,
        reply: Sender<Result<()>>,
    },
    ShellError(String),
}

/// Active GNOME Shell `ScreencastArea` recording session.
///
/// Owns a session D-Bus connection on a dedicated worker thread so GNOME Shell never
/// terminates the screencast with `"Sender has vanished"`.
pub struct GnomeScreencastSession {
    tx: Sender<ControlMsg>,
    join_handle: Option<JoinHandle<()>>,
}

impl GnomeScreencastSession {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        ctx: Arc<AppContext>,
        staging_dir: PathBuf,
        out_path: PathBuf,
        rect: Rect,
        draw_cursor: bool,
        fps: u32,
        sys_source: Option<String>,
        mic_source: Option<String>,
    ) -> Result<Self> {
        let norm_rect = normalize_area_rect(rect)?;
        fs::create_dir_all(&staging_dir)?;

        let (tx, rx) = mpsc::channel::<ControlMsg>();
        let (init_tx, init_rx) = mpsc::channel::<Result<()>>();
        let err_tx = tx.clone();

        let join_handle = std::thread::Builder::new()
            .name("snapshotty-gnome-screencast".into())
            .spawn(move || {
                run_session_thread(
                    ctx,
                    staging_dir,
                    out_path,
                    norm_rect,
                    draw_cursor,
                    fps,
                    sys_source,
                    mic_source,
                    init_tx,
                    err_tx,
                    rx,
                );
            })
            .context("Could not spawn GNOME Shell screencast worker thread")?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = join_handle.join();
                bail!("GNOME Shell screencast worker exited before startup");
            }
        }
    }

    pub fn pause(&self) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(ControlMsg::Pause(reply_tx))
            .map_err(|_| anyhow!("GNOME Shell screencast session has ended"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("GNOME Shell screencast pause interrupted"))?
    }

    pub fn resume(&self) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(ControlMsg::Resume(reply_tx))
            .map_err(|_| anyhow!("GNOME Shell screencast session has ended"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("GNOME Shell screencast resume interrupted"))?
    }

    pub fn finish(mut self, discard: bool) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(ControlMsg::Stop {
            discard,
            reply: reply_tx,
        });
        let res = reply_rx
            .recv()
            .unwrap_or_else(|_| Err(anyhow!("GNOME Shell screencast worker terminated early")));
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
        res
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_thread(
    ctx: Arc<AppContext>,
    staging_dir: PathBuf,
    out_path: PathBuf,
    rect: (i32, i32, i32, i32),
    draw_cursor: bool,
    fps: u32,
    sys_source: Option<String>,
    mic_source: Option<String>,
    init_tx: Sender<Result<()>>,
    err_tx: Sender<ControlMsg>,
    rx: Receiver<ControlMsg>,
) {
    let conn = match Connection::session() {
        Ok(c) => c,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("Session D-Bus unavailable: {e}")));
            return;
        }
    };
    let proxy = match Proxy::new(&conn, SCREENCAST_BUS, SCREENCAST_PATH, SCREENCAST_BUS) {
        Ok(p) => p,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("Screencast D-Bus proxy failed: {e}")));
            return;
        }
    };

    // Listen for GNOME Shell Screencast `Error` signals without blocking the control loop.
    let mut err_watcher_stop = false;
    let err_stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Ok(sig_conn) = Connection::session()
        && let Ok(sig_proxy) =
            Proxy::new(&sig_conn, SCREENCAST_BUS, SCREENCAST_PATH, SCREENCAST_BUS)
        && let Ok(mut signals) = sig_proxy.receive_signal("Error")
    {
        let stop_sig = err_stop_flag.clone();
        std::thread::Builder::new()
            .name("snapshotty-screencast-err".into())
            .spawn(move || {
                for msg in &mut signals {
                    if stop_sig.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let detail = msg
                        .body()
                        .deserialize::<(String, String)>()
                        .map(|(code, text)| format!("{code}: {text}"))
                        .unwrap_or_else(|_| "unknown GNOME Shell screencast error".to_string());
                    let _ = err_tx.send(ControlMsg::ShellError(detail));
                }
            })
            .ok();
    } else {
        err_watcher_stop = true;
    }
    let _ = err_watcher_stop;

    let base = staging_dir.join("gnome-area");
    let audio_base = staging_dir.join("gnome-audio");
    let options = screencast_options(draw_cursor, fps);

    let mut video_segments: Vec<PathBuf> = Vec::new();
    let mut audio_segments: Vec<PathBuf> = Vec::new();
    let mut current_video: Option<PathBuf>;
    let mut current_audio: Option<(Child, PathBuf)> = None;

    match call_screencast_area(&proxy, rect, &segment_template(&base, 0), &options) {
        Ok(path) => {
            current_video = Some(path);
            if sys_source.is_some() || mic_source.is_some() {
                let a_path = with_extension(&segment_template(&audio_base, 0), "m4a");
                if let Some(child) =
                    spawn_audio_recorder(&a_path, sys_source.as_deref(), mic_source.as_deref())
                {
                    current_audio = Some((child, a_path));
                }
            }
            let _ = init_tx.send(Ok(()));
        }
        Err(err) => {
            err_stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = init_tx.send(Err(err));
            return;
        }
    }

    let screencast_pid = screencast_service_pid(&conn);
    let mut fd_seen_open = false;
    let mut fd_closed_polls = 0u8;
    let started_at = Instant::now();
    let mut fd_watch_enabled = screencast_pid.is_some();

    let mut stop_reply: Option<(bool, Sender<Result<()>>)> = None;
    let mut shell_error_msg: Option<String> = None;
    let mut recording_active = true;

    loop {
        if started_at.elapsed() >= MAX_RECORDING {
            // Stop through the app so it saves the file and clears its "recording" state; the
            // Stop message is picked up after the loop.
            ctx.dispatch(AppAction::StopRecording);
            break;
        }
        match rx.recv_timeout(FILE_WATCH_INTERVAL) {
            Ok(ControlMsg::Pause(reply)) => {
                if recording_active {
                    let res = call_stop_screencast(&proxy);
                    if let Some(v) = current_video.take() {
                        video_segments.push(v);
                    }
                    if let Some((child, a_path)) = current_audio.take() {
                        stop_audio_recorder(child);
                        audio_segments.push(a_path);
                    }
                    recording_active = false;
                    fd_seen_open = false;
                    fd_closed_polls = 0;
                    let _ = reply.send(res);
                } else {
                    let _ = reply.send(Ok(()));
                }
            }
            Ok(ControlMsg::Resume(reply)) => {
                if !recording_active {
                    let template = segment_template(&base, video_segments.len());
                    match call_screencast_area(&proxy, rect, &template, &options) {
                        Ok(path) => {
                            current_video = Some(path);
                            if sys_source.is_some() || mic_source.is_some() {
                                let a_path = with_extension(
                                    &segment_template(&audio_base, audio_segments.len()),
                                    "m4a",
                                );
                                if let Some(child) = spawn_audio_recorder(
                                    &a_path,
                                    sys_source.as_deref(),
                                    mic_source.as_deref(),
                                ) {
                                    current_audio = Some((child, a_path));
                                }
                            }
                            recording_active = true;
                            fd_seen_open = false;
                            fd_closed_polls = 0;
                            let _ = reply.send(Ok(()));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                } else {
                    let _ = reply.send(Ok(()));
                }
            }
            Ok(ControlMsg::Stop { discard, reply }) => {
                stop_reply = Some((discard, reply));
                break;
            }
            Ok(ControlMsg::ShellError(msg)) => {
                shell_error_msg = Some(msg);
                ctx.dispatch(AppAction::StopRecording);
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if recording_active
                    && fd_watch_enabled
                    && let Some(pid) = screencast_pid
                    && let Some(ref vpath) = current_video
                {
                    match process_has_file_open(pid, vpath) {
                        Some(true) => {
                            fd_seen_open = true;
                            fd_closed_polls = 0;
                        }
                        Some(false) if fd_seen_open => {
                            fd_closed_polls += 1;
                            if fd_closed_polls >= 2 {
                                ctx.dispatch(AppAction::StopRecording);
                                break;
                            }
                        }
                        Some(false) => {
                            if started_at.elapsed() > Duration::from_secs(10) {
                                fd_watch_enabled = false;
                            }
                        }
                        None => {
                            fd_watch_enabled = false;
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    err_stop_flag.store(true, std::sync::atomic::Ordering::Relaxed);
    if recording_active {
        let _ = call_stop_screencast(&proxy);
        if let Some((child, a_path)) = current_audio.take() {
            stop_audio_recorder(child);
            audio_segments.push(a_path);
        }
        if let Some(msg) = shell_error_msg.as_ref() {
            if let Some(broken) = current_video.take() {
                let _ = fs::remove_file(&broken);
            }
            tracing::warn!("GNOME Shell screencast reported error: {msg}");
        } else if let Some(v) = current_video.take() {
            video_segments.push(v);
        }
    }

    // If external Shell termination triggered AppAction::StopRecording, wait briefly for Stop msg.
    if stop_reply.is_none()
        && let Ok(ControlMsg::Stop { discard, reply }) = rx.recv_timeout(Duration::from_secs(5))
    {
        stop_reply = Some((discard, reply));
    }

    let result = match stop_reply {
        Some((true, reply)) => {
            for p in video_segments.iter().chain(audio_segments.iter()) {
                let _ = fs::remove_file(p);
            }
            let _ = reply.send(Ok(()));
            return;
        }
        Some((false, reply)) => {
            let res = if let Some(msg) = shell_error_msg
                && video_segments.is_empty()
            {
                Err(anyhow!("GNOME Shell stopped the recording: {msg}"))
            } else {
                join_and_finalize(&video_segments, &audio_segments, &out_path)
            };
            let _ = reply.send(res);
            return;
        }
        None => join_and_finalize(&video_segments, &audio_segments, &out_path),
    };
    if let Err(err) = result {
        tracing::warn!("GNOME Shell screencast cleanup error: {err}");
    }
}

fn call_screencast_area(
    proxy: &Proxy<'_>,
    rect: (i32, i32, i32, i32),
    template: &Path,
    options: &HashMap<String, OwnedValue>,
) -> Result<PathBuf> {
    let (x, y, w, h) = rect;
    let template_str = template.to_string_lossy();
    let opts: HashMap<&str, Value<'_>> = options
        .iter()
        .map(|(k, v)| Ok((k.as_str(), Value::from(v.try_clone()?))))
        .collect::<zbus::zvariant::Result<HashMap<_, _>>>()
        .context("Failed encoding screencast options")?;

    let (started, filename_used): (bool, String) = proxy
        .call("ScreencastArea", &(x, y, w, h, template_str.as_ref(), opts))
        .map_err(|e| anyhow!("GNOME Shell refused ScreencastArea: {e}"))?;
    if !started {
        bail!("GNOME Shell ScreencastArea returned started = false");
    }
    Ok(if filename_used.is_empty() {
        with_extension(template, "webm")
    } else {
        PathBuf::from(filename_used)
    })
}

fn call_stop_screencast(proxy: &Proxy<'_>) -> Result<()> {
    let _stopped: bool = proxy
        .call("StopScreencast", &())
        .map_err(|e| anyhow!("StopScreencast failed: {e}"))?;
    Ok(())
}

fn screencast_service_pid(conn: &Connection) -> Option<u32> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(conn).ok()?;
    let bus_name = zbus::names::BusName::try_from(SCREENCAST_BUS).ok()?;
    dbus.get_connection_unix_process_id(bus_name).ok()
}

fn process_has_file_open(pid: u32, target: &Path) -> Option<bool> {
    let entries = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    Some(
        entries
            .flatten()
            .any(|entry| fs::read_link(entry.path()).is_ok_and(|p| p == target)),
    )
}

fn spawn_audio_recorder(
    out_audio: &Path,
    sys_source: Option<&str>,
    mic_source: Option<&str>,
) -> Option<Child> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    let mut inputs = 0usize;
    if let Some(sys) = sys_source {
        cmd.args(["-thread_queue_size", "512", "-f", "pulse", "-i", sys]);
        inputs += 1;
    }
    if let Some(mic) = mic_source {
        cmd.args(["-thread_queue_size", "512", "-f", "pulse", "-i", mic]);
        inputs += 1;
    }
    if inputs == 0 {
        return None;
    }
    if inputs == 2 {
        cmd.args(["-filter_complex", "amix=inputs=2:duration=longest"]);
    }
    cmd.args(["-c:a", "aac", "-b:a", "160k"])
        .arg(out_audio)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn().ok()
}

fn stop_audio_recorder(mut child: Child) {
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < Duration::from_secs(4) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
}

fn move_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn even_positive_and_normalize_area_rect() {
        assert_eq!(even_positive(5), 4);
        assert_eq!(even_positive(2), 2);
        assert_eq!(even_positive(0), 2);
        assert_eq!(
            normalize_area_rect(Rect::new(-20.0, 7.0, 801.0, 601.0)).unwrap(),
            (-20, 7, 800, 600)
        );
        assert!(normalize_area_rect(Rect::new(10.0, 10.0, 1.0, 300.0)).is_err());
    }

    #[test]
    fn screencast_options_carry_cursor_and_fps_without_pipeline() {
        let opts = screencast_options(true, 30);
        assert!(opts.contains_key("draw-cursor"));
        assert!(opts.contains_key("framerate"));
        assert!(!opts.contains_key("pipeline"));
    }

    #[test]
    fn segment_template_and_concat_list_quoting() {
        let base = Path::new("/tmp/Snapshotty Recording");
        assert_eq!(segment_template(base, 0), base);
        assert_eq!(
            segment_template(base, 1),
            Path::new("/tmp/Snapshotty Recording (part 2)")
        );
        let list = concat_list(&[PathBuf::from("/tmp/it's.mp4"), PathBuf::from("/tmp/b.mp4")]);
        assert_eq!(list, "file '/tmp/it'\\''s.mp4'\nfile '/tmp/b.mp4'\n");
    }

    /// Audio that stops early (its recorder died or stopped first) must not cut the end off the
    /// video: the result keeps the video's length.
    #[test]
    fn short_audio_does_not_truncate_the_video() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str], out: &Path| {
            let status = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .arg(out)
                .status()
                .unwrap();
            assert!(status.success());
        };
        let video = dir.path().join("gnome-area.mp4");
        let audio = dir.path().join("gnome-audio.m4a");
        run(
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x180:rate=30:duration=3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ],
            &video,
        );
        run(
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "aac",
            ],
            &audio,
        );

        let out = dir.path().join("final.mp4");
        join_and_finalize(&[video], &[audio], &out).unwrap();
        let info = snapshotty_video::MediaProbeInfo::probe(&out).unwrap();
        assert!(
            info.duration_seconds >= 2.8,
            "video of 3 s came out {} s long",
            info.duration_seconds
        );
    }

    #[test]
    fn two_segments_join_losslessly_into_target() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let make_seg = |name: &str| {
            let p = dir.path().join(name);
            let ok = Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x240:rate=30:duration=0.6",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                ])
                .arg(&p)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            p
        };

        let s1 = make_seg("seg1.mp4");
        let s2 = make_seg("seg2.mp4");
        let target = dir.path().join("final.mp4");
        join_and_finalize(&[s1.clone(), s2.clone()], &[], &target).unwrap();

        assert!(target.is_file());
        assert!(fs::metadata(&target).unwrap().len() >= MIN_PLAUSIBLE_RECORDING_BYTES);
        assert!(!s1.exists());
        assert!(!s2.exists());

        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&target)
            .output()
            .unwrap();
        let dur: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        assert!((0.9..1.5).contains(&dur), "unexpected duration: {dur}");
    }
}
