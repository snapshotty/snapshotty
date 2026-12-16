//! PipeWire / GStreamer (with FFmpeg fallback) screen recorder, 60 Hz mouse/click telemetry,
//! audio RMS metering, pause timeline, Studio metadata sidecars, and GIF conversion.

use crate::backend::{
    DisplayBackend, camera, command_exists, gnome_screencast, portal_runtime, run_stdout,
};
use crate::state::{AppAction, AppContext};
use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use snapshotty_config::{VideoFormat, VideoQuality};
use snapshotty_core::{
    CaptureKind, CaptureNamingContext, CaptureOutputNaming, Rect, Size, SnapshottyPaths,
};
use snapshotty_db::{
    CaptureHistoryType, MouseSample, RecordedClick, RecordedClickButton, RecordedClickPhase,
    RecordingAudioSourceTrack, RecordingAudioSourceTrackRole, RecordingCoordinateSpace,
    RecordingCursorCapture, RecordingMetadata, RecordingMetadataStore, TempCaptureManager,
};
use snapshotty_media::GifConverter;
use snapshotty_proto::{CliRecordingOutput, CliWindow};
use std::fs;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingLifecycleState {
    Idle,
    Preparing,
    Recording,
    Paused,
    Stopping,
}

#[derive(Debug, Clone)]
pub struct StartRecordingRequest {
    pub rect: Rect,
    pub display_id: Option<u32>,
    pub window: Option<CliWindow>,
    pub matched_candidates: Option<usize>,
    pub format: VideoFormat,
    pub quality: VideoQuality,
    pub fps: u32,
    pub convert_to_gif: bool,
    pub show_cursor: bool,
    pub system_audio: bool,
    pub microphone: bool,
    pub record_camera: bool,
    pub output_override: Option<CliRecordingOutput>,
    pub is_cli_session: bool,
}

#[derive(Debug, Clone)]
pub struct ActiveRecordingSnapshot {
    pub id: String,
    pub state: RecordingLifecycleState,
    pub format: VideoFormat,
    pub rect: Rect,
    pub display_id: Option<u32>,
    pub window: Option<CliWindow>,
    pub matched_candidates: Option<usize>,
    pub elapsed_seconds: u64,
    pub system_audio_rms: f32,
    pub mic_audio_rms: f32,
    pub output_override: Option<CliRecordingOutput>,
    pub is_cli_session: bool,
}

#[derive(Debug, Clone)]
pub struct CompletedRecording {
    pub id: String,
    pub path: PathBuf,
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub duration_seconds: f64,
    pub bytes: u64,
    pub is_gif: bool,
    pub metadata: Option<RecordingMetadata>,
}

/// Tracks active media duration excluding paused intervals.
#[derive(Debug, Clone)]
pub struct RecordingPauseTimeline {
    started_at: Instant,
    paused_at: Option<Instant>,
    accumulated_paused: Duration,
}

impl RecordingPauseTimeline {
    pub fn start_now() -> Self {
        Self {
            started_at: Instant::now(),
            paused_at: None,
            accumulated_paused: Duration::ZERO,
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    pub fn pause(&mut self, now: Instant) -> bool {
        if self.paused_at.is_some() {
            return false;
        }
        self.paused_at = Some(now);
        true
    }

    pub fn resume(&mut self, now: Instant) -> bool {
        let Some(p) = self.paused_at.take() else {
            return false;
        };
        self.accumulated_paused += now.saturating_duration_since(p);
        true
    }

    /// Elapsed active media seconds at `now`, or `None` while currently paused.
    pub fn media_time_secs(&self, now: Instant) -> Option<f64> {
        if self.paused_at.is_some() {
            return None;
        }
        Some(self.active_duration_at(now).as_secs_f64())
    }

    pub fn active_duration_at(&self, now: Instant) -> Duration {
        let total = now.saturating_duration_since(self.started_at);
        let current_pause = self
            .paused_at
            .map(|p| now.saturating_duration_since(p))
            .unwrap_or(Duration::ZERO);
        total.saturating_sub(self.accumulated_paused + current_pause)
    }
}

enum CaptureBackendHandle {
    GnomeScreencast {
        session: gnome_screencast::GnomeScreencastSession,
    },
    GStreamer {
        pipeline: gst::Pipeline,
        _portal_hold: Option<Arc<PortalStreamHold>>,
    },
    FfmpegProcess {
        child: Child,
    },
}

struct PortalStreamHold {
    node_id: u32,
    fd: std::os::fd::OwnedFd,
}

struct TelemetryState {
    mouse_samples: Vec<MouseSample>,
    clicks: Vec<RecordedClick>,
}

/// What the FFmpeg recorder needs to start another segment after a pause.
///
/// ffmpeg's x11grab stamps frames with the wall clock, so freezing the process (SIGSTOP) leaves the
/// paused time in the video as a frozen frame. Instead a pause ends the current segment and a
/// resume starts the next one; the segments are joined when the recording stops.
struct FfmpegSegments {
    req: StartRecordingRequest,
    desktop_bounds: Rect,
    sys_source: Option<String>,
    mic_source: Option<String>,
    /// Files in recording order; the first is the session's `capture.<ext>`.
    files: Vec<PathBuf>,
}

/// The webcam recorded next to the screen; burned into the saved video as a picture-in-picture.
struct CameraRecording {
    device: String,
    opts: camera::PipOptions,
    /// Segment files in recording order (a pause ends one and a resume starts the next).
    files: Vec<PathBuf>,
    child: Option<Child>,
}

impl CameraRecording {
    fn segment_path(staging: &Path, index: usize) -> PathBuf {
        gnome_screencast::with_extension(
            &gnome_screencast::segment_template(&staging.join("camera"), index),
            "mp4",
        )
    }

    /// Ends the running segment.
    fn pause(&mut self) {
        if let Some(mut child) = self.child.take() {
            interrupt_and_wait(&mut child, Duration::from_secs(5));
        }
    }

    /// Starts the next segment.
    fn resume(&mut self, staging: &Path) -> Result<()> {
        let next = Self::segment_path(staging, self.files.len());
        self.child = Some(camera::spawn_camera_recorder(&self.device, &next)?);
        self.files.push(next);
        Ok(())
    }

    /// Stops recording and joins the segments into one file, or `None` if nothing usable exists.
    fn finish(&mut self, staging: &Path) -> Option<PathBuf> {
        self.pause();
        let usable: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|f| std::fs::metadata(f).is_ok_and(|m| m.len() > 1024))
            .cloned()
            .collect();
        if usable.is_empty() {
            return None;
        }
        let out = staging.join("camera-final.mp4");
        gnome_screencast::join_and_finalize(&usable, &[], &out)
            .ok()
            .map(|()| out)
    }
}

struct ActiveSession {
    id: String,
    req: StartRecordingRequest,
    state: RecordingLifecycleState,
    timeline: RecordingPauseTimeline,
    staging_dir: PathBuf,
    raw_video_path: PathBuf,
    /// The raw file is a fragmented MP4/MOV (playable after a crash) that has to be remuxed into a
    /// normal file with the index up front when the recording ends.
    fragmented: bool,
    ffmpeg: Option<FfmpegSegments>,
    camera: Option<CameraRecording>,
    backend: Option<CaptureBackendHandle>,
    stop_flag: Arc<AtomicBool>,
    telemetry: Arc<Mutex<TelemetryState>>,
    sys_rms_bits: Arc<AtomicU32>,
    mic_rms_bits: Arc<AtomicU32>,
    worker_handles: Vec<std::thread::JoinHandle<()>>,
}

pub struct ScreenRecordingManager {
    ctx: Arc<AppContext>,
    display: Arc<DisplayBackend>,
    session: Mutex<Option<ActiveSession>>,
}

impl ScreenRecordingManager {
    pub fn new(ctx: Arc<AppContext>, display: Arc<DisplayBackend>) -> Arc<Self> {
        let _ = gst::init();
        Arc::new(Self {
            ctx,
            display,
            session: Mutex::new(None),
        })
    }

    pub fn status(&self) -> Option<ActiveRecordingSnapshot> {
        let guard = self.session.lock().ok()?;
        let s = guard.as_ref()?;
        let elapsed = s.timeline.active_duration_at(Instant::now()).as_secs();
        Some(ActiveRecordingSnapshot {
            id: s.id.clone(),
            state: s.state,
            format: s.req.format,
            rect: s.req.rect,
            display_id: s.req.display_id,
            window: s.req.window.clone(),
            matched_candidates: s.req.matched_candidates,
            elapsed_seconds: elapsed,
            system_audio_rms: f32::from_bits(s.sys_rms_bits.load(Ordering::Relaxed)),
            mic_audio_rms: f32::from_bits(s.mic_rms_bits.load(Ordering::Relaxed)),
            output_override: s.req.output_override.clone(),
            is_cli_session: s.req.is_cli_session,
        })
    }

    /// Lists monitor sources suitable for capturing desktop playback audio.
    pub fn list_monitor_sources() -> Vec<(String, String)> {
        if let Some(raw) = run_stdout(
            "pactl",
            &["list", "short", "sources"],
            Duration::from_secs(2),
        ) {
            return parse_pactl_sources(&raw, true);
        }
        Vec::new()
    }

    pub fn start_recording(&self, req: StartRecordingRequest) -> Result<ActiveRecordingSnapshot> {
        {
            let guard = self
                .session
                .lock()
                .map_err(|_| anyhow!("recorder lock poisoned"))?;
            if guard.is_some() {
                bail!("A recording is already active");
            }
        }

        let rect = req.rect.standardized();
        if rect.width < 2.0 || rect.height < 2.0 {
            bail!("Recording area must be at least 2×2 pixels");
        }

        let id = Uuid::new_v4().to_string();
        let staging_dir = self.ctx.paths.recording_processing_dir().join(&id);
        fs::create_dir_all(&staging_dir)
            .with_context(|| format!("Failed to create staging dir {}", staging_dir.display()))?;

        let ext = match req.format {
            VideoFormat::Mov => "mov",
            VideoFormat::Mp4 => "mp4",
        };
        let raw_video_path = staging_dir.join(format!("capture.{ext}"));

        let prefs = self.ctx.prefs();
        let sys_source = Self::resolve_monitor_source();
        let mic_source = Self::resolve_mic_source(Some(
            prefs.recording.recording_microphone_device_id.as_str(),
        ));

        let displays = self.display.list_displays();
        let desktop_bounds = displays
            .iter()
            .map(|d| d.frame)
            .reduce(Rect::union)
            .unwrap_or(rect);

        let backend = self.launch_backend(
            &staging_dir,
            &raw_video_path,
            &req,
            desktop_bounds,
            sys_source.as_deref(),
            mic_source.as_deref(),
        )?;

        let fragmented = matches!(
            backend,
            CaptureBackendHandle::GStreamer { .. } | CaptureBackendHandle::FfmpegProcess { .. }
        );
        let ffmpeg =
            matches!(backend, CaptureBackendHandle::FfmpegProcess { .. }).then(|| FfmpegSegments {
                req: req.clone(),
                desktop_bounds,
                sys_source: sys_source.clone(),
                mic_source: mic_source.clone(),
                files: vec![raw_video_path.clone()],
            });
        let camera = (req.record_camera && !req.convert_to_gif)
            .then(|| self.start_camera(&staging_dir))
            .flatten();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let telemetry = Arc::new(Mutex::new(TelemetryState {
            mouse_samples: Vec::with_capacity(512),
            clicks: Vec::with_capacity(64),
        }));
        let sys_rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let mic_rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));

        let timeline = RecordingPauseTimeline::start_now();
        let mut workers = Vec::new();

        // 1) 60 Hz mouse + timer tracker thread
        {
            let ctx = self.ctx.clone();
            let display = self.display.clone();
            let stop = stop_flag.clone();
            let tel = telemetry.clone();
            let rec_rect = rect;
            let start_t = timeline.clone();
            workers.push(std::thread::spawn(move || {
                let mut tick_count = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    if !ctx.is_recording_paused.load(Ordering::Relaxed)
                        && let Some((px, py, mods)) = display.get_pointer()
                    {
                        let gx = f64::from(px);
                        let gy = f64::from(py);
                        let nx = ((gx - rec_rect.x) / rec_rect.width).clamp(0.0, 1.0);
                        let ny = ((gy - rec_rect.y) / rec_rect.height).clamp(0.0, 1.0);
                        let inside = gx >= rec_rect.x
                            && gx <= rec_rect.max_x()
                            && gy >= rec_rect.y
                            && gy <= rec_rect.max_y();
                        let t = start_t.active_duration_at(Instant::now()).as_secs_f64();
                        if let Ok(mut guard) = tel.lock() {
                            guard.mouse_samples.push(MouseSample {
                                time: t,
                                normalized_x: nx,
                                normalized_y: ny,
                                is_inside_capture: inside,
                            });
                            // Record coarse button transitions if GNOME Shell signal isn't present.
                            if (mods & 256) != 0
                                && guard
                                    .clicks
                                    .last()
                                    .is_none_or(|c| c.phase == RecordedClickPhase::Up)
                            {
                                guard.clicks.push(RecordedClick {
                                    time: t,
                                    button: RecordedClickButton::Left,
                                    phase: RecordedClickPhase::Down,
                                    normalized_x: nx,
                                    normalized_y: ny,
                                });
                            } else if (mods & 256) == 0
                                && guard
                                    .clicks
                                    .last()
                                    .is_some_and(|c| c.phase == RecordedClickPhase::Down)
                            {
                                guard.clicks.push(RecordedClick {
                                    time: t,
                                    button: RecordedClickButton::Left,
                                    phase: RecordedClickPhase::Up,
                                    normalized_x: nx,
                                    normalized_y: ny,
                                });
                            }
                        }
                    }
                    tick_count += 1;
                    if tick_count.is_multiple_of(15) {
                        let secs = start_t.active_duration_at(Instant::now()).as_secs();
                        if let Ok(mut g) = ctx.recording_elapsed_secs.lock() {
                            *g = secs;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(16));
                }
            }));
        }

        // 2) Live audio RMS meter thread using `parec` when active
        if (req.microphone || req.system_audio) && command_exists("parec") {
            let stop = stop_flag.clone();
            let mic_bits = mic_rms_bits.clone();
            let sys_bits = sys_rms_bits.clone();
            let mic_dev = req.microphone.then(|| mic_source.clone()).flatten();
            let sys_dev = req.system_audio.then(|| sys_source.clone()).flatten();
            workers.push(std::thread::spawn(move || {
                if let Some(dev) = mic_dev {
                    spawn_parec_meter(&dev, &stop, &mic_bits);
                } else if let Some(dev) = sys_dev {
                    spawn_parec_meter(&dev, &stop, &sys_bits);
                }
            }));
        }

        self.ctx.is_recording.store(true, Ordering::SeqCst);
        self.ctx.is_recording_paused.store(false, Ordering::SeqCst);
        if let Ok(mut g) = self.ctx.recording_elapsed_secs.lock() {
            *g = 0;
        }
        if !req.is_cli_session {
            self.display
                .show_recording_mask(rect, prefs.recording.recording_dim_non_selected_area);
        }

        let snap = ActiveRecordingSnapshot {
            id: id.clone(),
            state: RecordingLifecycleState::Recording,
            format: req.format,
            rect,
            display_id: req.display_id,
            window: req.window.clone(),
            matched_candidates: req.matched_candidates,
            elapsed_seconds: 0,
            system_audio_rms: 0.0,
            mic_audio_rms: 0.0,
            output_override: req.output_override.clone(),
            is_cli_session: req.is_cli_session,
        };

        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow!("recorder lock poisoned"))?;
        *guard = Some(ActiveSession {
            id,
            req,
            state: RecordingLifecycleState::Recording,
            timeline,
            staging_dir,
            raw_video_path,
            fragmented,
            ffmpeg,
            camera,
            backend: Some(backend),
            stop_flag,
            telemetry,
            sys_rms_bits,
            mic_rms_bits,
            worker_handles: workers,
        });

        Ok(snap)
    }

    /// Starts the webcam recording for a screen recording. A camera that cannot start does not stop
    /// the screen recording; the user is told and the recording goes on without it.
    fn start_camera(&self, staging: &Path) -> Option<CameraRecording> {
        let prefs = self.ctx.prefs().recording;
        let tell = |msg: String| {
            self.ctx.dispatch(AppAction::ShowToast {
                title: "Camera not recorded".into(),
                body: Some(msg),
                is_error: true,
            });
        };
        let Some(device) = camera::pick_camera(&prefs.camera_device_id, &camera::list_cameras())
        else {
            tell("No camera was found.".into());
            return None;
        };
        let first = CameraRecording::segment_path(staging, 0);
        match camera::spawn_camera_recorder(&device.path, &first) {
            Ok(child) => Some(CameraRecording {
                device: device.path,
                opts: camera::PipOptions {
                    shape: camera::PipShape::from_setting(&prefs.camera_shape),
                    mirror: prefs.camera_mirror,
                    size_fraction: prefs.camera_size,
                    corner_radius: prefs.camera_corner_radius,
                },
                files: vec![first],
                child: Some(child),
            }),
            Err(err) => {
                tell(format!("{err:#}"));
                None
            }
        }
    }

    pub fn pause(&self) -> Result<()> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow!("recorder lock poisoned"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| anyhow!("No active recording"))?;
        if s.state == RecordingLifecycleState::Paused {
            return Ok(());
        }
        match &mut s.backend {
            Some(CaptureBackendHandle::GnomeScreencast { session }) => {
                session.pause()?;
            }
            Some(CaptureBackendHandle::GStreamer { pipeline, .. }) => {
                let _ = pipeline.set_state(gst::State::Paused);
            }
            Some(CaptureBackendHandle::FfmpegProcess { child }) => {
                // End the segment cleanly; resume starts the next one.
                interrupt_and_wait(child, Duration::from_secs(5));
            }
            None => {}
        }
        if let Some(cam) = &mut s.camera {
            cam.pause();
        }
        s.timeline.pause(Instant::now());
        s.state = RecordingLifecycleState::Paused;
        self.ctx.is_recording_paused.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub fn resume(&self) -> Result<()> {
        let mut guard = self
            .session
            .lock()
            .map_err(|_| anyhow!("recorder lock poisoned"))?;
        let s = guard
            .as_mut()
            .ok_or_else(|| anyhow!("No active recording"))?;
        if s.state == RecordingLifecycleState::Recording {
            return Ok(());
        }
        match &mut s.backend {
            Some(CaptureBackendHandle::GnomeScreencast { session }) => {
                session.resume()?;
            }
            Some(CaptureBackendHandle::GStreamer { pipeline, .. }) => {
                let _ = pipeline.set_state(gst::State::Playing);
            }
            Some(CaptureBackendHandle::FfmpegProcess { child }) => {
                let seg = s
                    .ffmpeg
                    .as_mut()
                    .ok_or_else(|| anyhow!("The FFmpeg recorder lost its segment state"))?;
                let next = next_segment_path(&s.staging_dir, &s.raw_video_path, seg.files.len());
                *child = spawn_ffmpeg_recorder(
                    &next,
                    &seg.req,
                    seg.desktop_bounds,
                    seg.sys_source.as_deref(),
                    seg.mic_source.as_deref(),
                )?;
                seg.files.push(next);
            }
            None => {}
        }
        if let Some(cam) = &mut s.camera
            && let Err(err) = cam.resume(&s.staging_dir)
        {
            tracing::warn!("camera did not resume: {err:#}");
        }
        s.timeline.resume(Instant::now());
        s.state = RecordingLifecycleState::Recording;
        self.ctx.is_recording_paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn toggle_pause(&self) -> Result<RecordingLifecycleState> {
        let paused = self.ctx.is_recording_paused.load(Ordering::SeqCst);
        if paused {
            self.resume()?;
            Ok(RecordingLifecycleState::Recording)
        } else {
            self.pause()?;
            Ok(RecordingLifecycleState::Paused)
        }
    }

    pub fn stop(&self, expected_id: Option<&str>) -> Result<CompletedRecording> {
        let res = self.stop_inner(expected_id);
        if res.is_err() {
            // The recording did not produce a file: an automation waiting for it must not wait on.
            self.ctx.automation_capture.abandon_recording();
            // Once the session was taken the recorder is idle, even when saving failed. Never leave
            // the app (tray, controls, CLI) believing a recording is still running. This also heals
            // a stuck state when there is no session at all.
            let idle = self.session.lock().map(|g| g.is_none()).unwrap_or(true);
            if idle {
                self.display.hide_recording_mask();
                self.ctx.is_recording.store(false, Ordering::SeqCst);
                self.ctx.is_recording_paused.store(false, Ordering::SeqCst);
            }
        }
        res
    }

    fn stop_inner(&self, expected_id: Option<&str>) -> Result<CompletedRecording> {
        let mut active = {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| anyhow!("recorder lock poisoned"))?;
            let Some(cur) = guard.as_ref() else {
                bail!("No active recording");
            };
            if let Some(exp) = expected_id
                && cur.id != exp
            {
                bail!(
                    "Recording ID {exp} does not match active recording {}",
                    cur.id
                );
            }
            let mut taken = guard.take().expect("checked");
            taken.state = RecordingLifecycleState::Stopping;
            taken
        };

        if self.ctx.is_recording_paused.load(Ordering::SeqCst) {
            active.timeline.resume(Instant::now());
        }

        // Footage stays in the staging folder until it was saved, so failures can say where it is.
        let staging = active.staging_dir.clone();
        let kept = move || format!("Any footage is kept in {}", staging.display());

        active.stop_flag.store(true, Ordering::SeqCst);
        let backend_res = self.finish_backend(active.backend.take(), false);
        for handle in active.worker_handles.drain(..) {
            let _ = handle.join();
        }
        backend_res
            .with_context(|| format!("The recorder could not finish the file. {}", kept()))?;

        // A recording that was paused on the FFmpeg backend is several segment files: join them.
        if let Some(seg) = &active.ffmpeg
            && seg.files.len() > 1
        {
            join_paused_segments(&seg.files, &active.raw_video_path)
                .with_context(|| format!("Could not join the recording's parts. {}", kept()))?;
            active.fragmented = false;
        }

        let camera_file = active
            .camera
            .as_mut()
            .and_then(|c| c.finish(&active.staging_dir));

        self.display.hide_recording_mask();
        self.ctx.is_recording.store(false, Ordering::SeqCst);
        self.ctx.is_recording_paused.store(false, Ordering::SeqCst);

        let duration_seconds = active
            .timeline
            .active_duration_at(Instant::now())
            .as_secs_f64()
            .max(0.1);
        let prefs = self.ctx.prefs();

        // Finalize file location.
        let (final_dir, save_to_export) = if let Some(override_out) = &active.req.output_override {
            let target = PathBuf::from(&override_out.path);
            let dir = target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.ctx.paths.captures_dir());
            (dir, false)
        } else if !active.req.is_cli_session && prefs.capture.after_capture.recording.save {
            let dir = self
                .ctx
                .paths
                .export_dir_for(&prefs.general.export_location, true);
            (dir, true)
        } else {
            (self.ctx.paths.captures_dir(), false)
        };
        let _ = save_to_export;
        SnapshottyPaths::ensure_dir(&final_dir)
            .with_context(|| format!("Cannot create {}. {}", final_dir.display(), kept()))?;

        let ext = if active.req.convert_to_gif {
            "gif"
        } else {
            match active.req.format {
                VideoFormat::Mov => "mov",
                VideoFormat::Mp4 => "mp4",
            }
        };

        let mut dest_path = if let Some(override_out) = &active.req.output_override {
            let p = PathBuf::from(&override_out.path);
            if p.exists() && !override_out.force {
                let stem = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Recording");
                CaptureOutputNaming::make_unique_file_path(&final_dir, Path::new(stem), ext)
            } else {
                p
            }
        } else {
            let naming = CaptureNamingContext {
                kind: Some(if active.req.convert_to_gif {
                    CaptureKind::Gif
                } else {
                    CaptureKind::Recording
                }),
                app_name: active.req.window.as_ref().map(|w| w.app.name.clone()),
                window_title: active.req.window.as_ref().and_then(|w| w.title.clone()),
                timestamp: None,
            };
            let stem = CaptureOutputNaming::render_relative_stem(
                &prefs.capture.recording_template,
                &naming,
            );
            CaptureOutputNaming::make_unique_file_path(&final_dir, &stem, ext)
        };

        if let Some(parent) = dest_path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        if active.req.convert_to_gif && active.raw_video_path.exists() {
            if let Err(err) = GifConverter::convert_video_to_gif(
                &active.raw_video_path,
                &dest_path,
                Some(15),
                Some(960),
                None,
            ) {
                tracing::warn!("GIF conversion failed ({err}); keeping raw video");
                dest_path = dest_path.with_extension(match active.req.format {
                    VideoFormat::Mov => "mov",
                    VideoFormat::Mp4 => "mp4",
                });
                move_or_copy(&active.raw_video_path, &dest_path)
                    .with_context(|| format!("Could not save the recording. {}", kept()))?;
            }
        } else {
            if !active.raw_video_path.exists() {
                bail!(
                    "Recording output was not created by the capture pipeline. {}",
                    kept()
                );
            }
            if active.fragmented
                && let Err(err) = super::recovery::finalize_fragmented(&active.raw_video_path)
            {
                // The fragmented file plays fine; it just lacks the index up front.
                tracing::warn!("could not finalize the fragmented recording: {err:#}");
            }
            move_or_copy(&active.raw_video_path, &dest_path)
                .with_context(|| format!("Could not save the recording. {}", kept()))?;
        }

        // Webcam picture-in-picture: burned into the saved video while the camera file still exists.
        if let Some(cam_file) = &camera_file
            && !active.req.convert_to_gif
        {
            let opts = active
                .camera
                .as_ref()
                .map(|c| c.opts)
                .expect("a camera file implies a camera recording");
            if let Err(err) = camera::burn_in(&dest_path, cam_file, opts) {
                tracing::warn!("could not add the camera picture: {err:#}");
                self.ctx.dispatch(AppAction::ShowToast {
                    title: "Camera picture not added".into(),
                    body: Some(format!("{err:#}. The recording was saved without it.")),
                    is_error: true,
                });
            }
        }

        // Clean up staging folder now that the file has landed safely.
        let _ = TempCaptureManager::delete_recording_processing_directory(
            &active.staging_dir,
            &self.ctx.paths,
        );

        // System audio and microphone are recorded as separate tracks, but most players only play the
        // first. Mix them into one stereo track so the microphone is heard everywhere.
        let is_gif_output = dest_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        let mut mixed_down = false;
        if !is_gif_output {
            match snapshotty_video::RecordingAudioCompatibilityExporter::normalize_if_needed(
                &dest_path,
            ) {
                Ok(done) => mixed_down = done,
                Err(err) => tracing::warn!("could not mix recording audio tracks: {err:#}"),
            }
        }

        // "Maximum resolution" in Settings: shrink a recording taller than the limit.
        if !is_gif_output
            && let Some(max_h) = prefs.recording.recording_max_resolution.max_height()
            && let Err(err) = downscale_to_max_height(&dest_path, max_h)
        {
            tracing::warn!("could not downscale the recording: {err:#}");
        }

        let probed = snapshotty_video::MediaProbeInfo::probe(&dest_path).ok();
        let width = probed
            .as_ref()
            .map(|p| p.natural_size.width.round() as u32)
            .unwrap_or_else(|| active.req.rect.width.round().max(2.0) as u32);
        let height = probed
            .as_ref()
            .map(|p| p.natural_size.height.round() as u32)
            .unwrap_or_else(|| active.req.rect.height.round().max(2.0) as u32);
        let final_dur = probed
            .as_ref()
            .map(|p| p.duration_seconds)
            .filter(|d| *d > 0.05)
            .unwrap_or(duration_seconds);
        let bytes = fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);

        // Persist Studio RecordingMetadata sidecar when not GIF.
        let is_gif = dest_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gif"));

        // Cursor and click telemetry for the Video Studio is only kept when Studio mode is on.
        let metadata = if !is_gif && prefs.recording.recording_studio_mode {
            let tel = active.telemetry.lock().ok();
            let samples = tel
                .as_ref()
                .map(|t| t.mouse_samples.clone())
                .unwrap_or_default();
            let clicks = tel.as_ref().map(|t| t.clicks.clone()).unwrap_or_default();
            let mut meta =
                RecordingMetadata::new(Size::new(f64::from(width), f64::from(height)), 60, samples);
            meta.coordinate_space = RecordingCoordinateSpace::TopLeftNormalized;
            meta.is_cursor_baked = active.req.show_cursor;
            if !clicks.is_empty() {
                meta.cursor_capture = Some(RecordingCursorCapture {
                    clicks,
                    ..Default::default()
                });
            }
            // After mixing there is a single track, so no per-source roles remain.
            let roles = if mixed_down {
                Vec::new()
            } else {
                RecordingAudioSourceTrackRole::roles(active.req.system_audio, active.req.microphone)
            };
            for (idx, role) in roles.iter().enumerate() {
                meta.audio_source_tracks.push(RecordingAudioSourceTrack {
                    track_id: idx as i32,
                    role: *role,
                });
            }
            meta.audio_source_track_roles = roles;
            let _ = RecordingMetadataStore::save(&meta, &dest_path, &self.ctx.paths);
            Some(meta)
        } else {
            None
        };

        let automation = if active.req.is_cli_session {
            None
        } else {
            self.ctx.automation_capture.take_for(true)
        };
        if !active.req.is_cli_session {
            let hist_type = if is_gif {
                CaptureHistoryType::Gif
            } else {
                CaptureHistoryType::Video
            };
            if let Some(rec) = self.ctx.record_history(
                &dest_path,
                hist_type,
                Some(width),
                Some(height),
                Some(final_dur),
            ) && let Some(frame_img) = extract_first_video_frame(&dest_path)
            {
                let _ = self.ctx.thumbnails.generate_from_image(
                    rec.id,
                    &image::DynamicImage::ImageRgba8(frame_img),
                    Some(&self.ctx.history_store),
                );
            }
            if let Some(pending) = automation {
                // An automation started this recording: its steps decide what happens to the file.
                self.ctx.play_sound("complete");
                if let snapshotty_automations::PostCaptureRouting::Automation { run_id } =
                    pending.routing
                {
                    let failure = pending
                        .runner
                        .complete(run_id, std::slice::from_ref(&dest_path))
                        .map(|res| res.report())
                        .filter(|report| report.is_error);
                    if let Some(report) = failure {
                        self.ctx.dispatch(AppAction::ShowToast {
                            title: "Automation stopped".into(),
                            body: Some(report.message),
                            is_error: true,
                        });
                    }
                } else {
                    pending.abandon();
                }
            } else {
                self.ctx.play_sound("complete");
                self.ctx.dispatch(AppAction::PostCaptureCompleted {
                    path: dest_path.clone(),
                    is_video: !is_gif,
                    is_gif,
                    pin_to_screen: false,
                    skip_quick_access: !prefs.capture.after_capture.recording.quick_access
                        || prefs.capture.after_capture.recording.open_annotate,
                });
                if prefs.capture.after_capture.recording.open_annotate && !is_gif {
                    self.ctx.dispatch(AppAction::OpenVideoEditor {
                        path: Some(dest_path.clone()),
                        quick_access_id: None,
                    });
                }
            }
        } else if let Some(pending) = automation {
            pending.abandon();
        }

        Ok(CompletedRecording {
            id: active.id,
            path: dest_path,
            format: active.req.format,
            width,
            height,
            duration_seconds: final_dur,
            bytes,
            is_gif,
            metadata,
        })
    }

    /// The staging folder of the recording in progress, if any.
    pub fn active_staging_dir(&self) -> Option<PathBuf> {
        self.session
            .lock()
            .ok()?
            .as_ref()
            .map(|s| s.staging_dir.clone())
    }

    /// Discards the recording, deleting the footage (used by Restart, which replaces it at once).
    pub fn cancel_and_delete(&self) -> Result<()> {
        self.discard_recording(false)
    }

    /// Discards the recording and moves the footage to the system Trash, so a mistaken Discard can
    /// still be undone from the file manager.
    pub fn cancel_and_trash(&self) -> Result<()> {
        self.discard_recording(true)
    }

    fn discard_recording(&self, to_trash: bool) -> Result<()> {
        // Discarding the footage cancels an automation that was waiting for it.
        self.ctx.automation_capture.abandon_recording();
        let mut active = {
            let mut guard = self
                .session
                .lock()
                .map_err(|_| anyhow!("recorder lock poisoned"))?;
            guard.take()
        };
        if let Some(ref mut a) = active {
            a.stop_flag.store(true, Ordering::SeqCst);
            if let Some(cam) = &mut a.camera {
                cam.pause();
            }
            let _ = self.finish_backend(a.backend.take(), true);
            for handle in a.worker_handles.drain(..) {
                let _ = handle.join();
            }
            if !(to_trash && super::recovery::trash_path(&a.staging_dir).is_ok()) {
                let _ = TempCaptureManager::delete_recording_processing_directory(
                    &a.staging_dir,
                    &self.ctx.paths,
                );
            }
        }
        self.display.hide_recording_mask();
        self.ctx.is_recording.store(false, Ordering::SeqCst);
        self.ctx.is_recording_paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn restart(&self) -> Result<ActiveRecordingSnapshot> {
        let req = {
            let guard = self
                .session
                .lock()
                .map_err(|_| anyhow!("recorder lock poisoned"))?;
            guard
                .as_ref()
                .map(|s| s.req.clone())
                .ok_or_else(|| anyhow!("No active recording to restart"))?
        };
        // A restart is still the same recording for an automation waiting on it.
        let automation = self.ctx.automation_capture.take_for(true);
        self.cancel_and_delete()?;
        let started = self.start_recording(req);
        if let Some(pending) = automation {
            if started.is_ok() {
                self.ctx.automation_capture.restore(pending);
            } else {
                pending.abandon();
            }
        }
        started
    }

    fn finish_backend(&self, backend: Option<CaptureBackendHandle>, discard: bool) -> Result<()> {
        match backend {
            Some(CaptureBackendHandle::GnomeScreencast { session }) => {
                session.finish(discard)?;
            }
            Some(CaptureBackendHandle::GStreamer {
                pipeline,
                _portal_hold,
            }) => {
                let _ = pipeline.send_event(gst::event::Eos::new());
                if let Some(bus) = pipeline.bus() {
                    let _ = bus.timed_pop_filtered(
                        gst::ClockTime::from_seconds(4),
                        &[gst::MessageType::Eos, gst::MessageType::Error],
                    );
                }
                let _ = pipeline.set_state(gst::State::Null);
            }
            Some(CaptureBackendHandle::FfmpegProcess { mut child }) => {
                interrupt_and_wait(&mut child, Duration::from_secs(5));
            }
            None => {}
        }
        Ok(())
    }

    fn launch_backend(
        &self,
        staging_dir: &Path,
        out_path: &Path,
        req: &StartRecordingRequest,
        desktop_bounds: Rect,
        sys_source: Option<&str>,
        mic_source: Option<&str>,
    ) -> Result<CaptureBackendHandle> {
        // On GNOME Wayland sub-region requests, prefer native org.gnome.Shell.Screencast.ScreencastArea
        // so area recording works without SelectArea portal prompts or cropped full-monitor hacks.
        if gnome_screencast::should_use_for_area_request(req, desktop_bounds) {
            let sys_opt = req
                .system_audio
                .then(|| sys_source.map(str::to_string))
                .flatten();
            let mic_opt = req
                .microphone
                .then(|| mic_source.map(str::to_string))
                .flatten();
            match gnome_screencast::GnomeScreencastSession::start(
                self.ctx.clone(),
                staging_dir.to_path_buf(),
                out_path.to_path_buf(),
                req.rect,
                req.show_cursor,
                req.fps,
                sys_opt,
                mic_opt,
            ) {
                Ok(session) => return Ok(CaptureBackendHandle::GnomeScreencast { session }),
                Err(err) => {
                    tracing::warn!("GNOME Shell ScreencastArea fallback to portal/ffmpeg: {err}");
                }
            }
        }

        // Prefer PipeWire portal + GStreamer when running on Wayland or when ScreenCast portal works.
        if let Ok(hold) = self.acquire_portal_stream(req.show_cursor)
            && let Ok(pipeline) = build_gstreamer_pipeline(
                out_path,
                req,
                desktop_bounds,
                &hold,
                sys_source,
                mic_source,
            )
        {
            return Ok(CaptureBackendHandle::GStreamer {
                pipeline,
                _portal_hold: Some(Arc::new(hold)),
            });
        }

        // Fallback to FFmpeg (x11grab / PulseAudio) which works cleanly on XWayland/X11.
        let child = spawn_ffmpeg_recorder(out_path, req, desktop_bounds, sys_source, mic_source)?;
        Ok(CaptureBackendHandle::FfmpegProcess { child })
    }

    fn acquire_portal_stream(&self, show_cursor: bool) -> Result<PortalStreamHold> {
        use ashpd::desktop::PersistMode;
        use ashpd::desktop::screencast::{
            CursorMode, Screencast, SelectSourcesOptions, SourceType,
        };

        let ctx = self.ctx.clone();
        portal_runtime().block_on(async move {
            let sc = Screencast::new().await.map_err(|e| anyhow!("{e}"))?;
            let session = sc
                .create_session(Default::default())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            let restore = ctx
                .screencast_restore_token
                .read()
                .ok()
                .and_then(|g| g.clone());
            let cursor_mode = if show_cursor {
                CursorMode::Embedded
            } else {
                CursorMode::Hidden
            };
            sc.select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_sources(SourceType::Monitor | SourceType::Window)
                    .set_multiple(false)
                    .set_cursor_mode(cursor_mode)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(restore.as_deref()),
            )
            .await
            .map_err(|e| anyhow!("{e}"))?
            .response()
            .map_err(|e| anyhow!("{e}"))?;

            let resp = sc
                .start(&session, None, Default::default())
                .await
                .map_err(|e| anyhow!("{e}"))?
                .response()
                .map_err(|e| anyhow!("{e}"))?;

            if let Some(tok) = resp.restore_token()
                && let Ok(mut slot) = ctx.screencast_restore_token.write()
            {
                *slot = Some(tok.to_string());
                drop(slot);
                ctx.save_portal_tokens();
            }

            let stream = resp
                .streams()
                .first()
                .ok_or_else(|| anyhow!("No ScreenCast stream returned"))?;
            let node_id = stream.pipe_wire_node_id();
            let fd = sc
                .open_pipe_wire_remote(&session, Default::default())
                .await
                .map_err(|e| anyhow!("{e}"))?;
            Ok(PortalStreamHold { node_id, fd })
        })
    }

    fn resolve_monitor_source() -> Option<String> {
        let default_sink = run_stdout("pactl", &["get-default-sink"], Duration::from_secs(2))
            .filter(|s| !s.is_empty());
        if let Some(sink) = default_sink {
            return Some(format!("{sink}.monitor"));
        }
        Self::list_monitor_sources()
            .into_iter()
            .next()
            .map(|(id, _)| id)
    }

    fn resolve_mic_source(preferred: Option<&str>) -> Option<String> {
        if let Some(pref) = preferred.filter(|s| !s.is_empty() && *s != "default") {
            return Some(pref.to_string());
        }
        run_stdout("pactl", &["get-default-source"], Duration::from_secs(2))
            .filter(|s| !s.is_empty())
    }
}

fn build_gstreamer_pipeline(
    out_path: &Path,
    req: &StartRecordingRequest,
    desktop_bounds: Rect,
    hold: &PortalStreamHold,
    sys_source: Option<&str>,
    mic_source: Option<&str>,
) -> Result<gst::Pipeline> {
    let fps = req.fps.clamp(15, 120);
    let bitrate_kbps: u32 = match req.quality {
        VideoQuality::High => 12_000,
        VideoQuality::Medium => 6_000,
        VideoQuality::Low => 2_500,
    };

    let enc = if gst::ElementFactory::find("vah264enc").is_some() {
        format!("vah264enc bitrate={bitrate_kbps}")
    } else {
        format!(
            "x264enc tune=zerolatency speed-preset=veryfast bitrate={bitrate_kbps} key-int-max={}",
            fps * 2
        )
    };
    // Fragmented output stays playable if the app dies mid-recording; the recorder remuxes it into
    // a normal file with the index up front when the recording ends.
    let mux = match req.format {
        VideoFormat::Mov => "qtmux fragment-duration=1000",
        VideoFormat::Mp4 => "mp4mux fragment-duration=1000",
    };

    let left = (req.rect.x - desktop_bounds.x).round().max(0.0) as i32;
    let top = (req.rect.y - desktop_bounds.y).round().max(0.0) as i32;
    let target_w = ((req.rect.width.round() as i32).max(2)) & !1;
    let target_h = ((req.rect.height.round() as i32).max(2)) & !1;
    let right = ((desktop_bounds.width.round() as i32) - left - target_w).max(0);
    let bottom = ((desktop_bounds.height.round() as i32) - top - target_h).max(0);

    let crop = if left > 0 || top > 0 || right > 0 || bottom > 0 {
        format!("! videocrop left={left} top={top} right={right} bottom={bottom}")
    } else {
        String::new()
    };

    let mut desc = format!(
        "pipewiresrc fd={} path={} do-timestamp=true ! videoconvert {crop} ! videorate ! video/x-raw,framerate={fps}/1,format=NV12 ! {enc} ! h264parse ! queue ! mux. \
         {mux} name=mux ! filesink location=\"{}\"",
        hold.fd.as_raw_fd(),
        hold.node_id,
        out_path.display()
    );

    if req.system_audio
        && let Some(src) = sys_source
    {
        desc.push_str(&format!(
            " pulsesrc device=\"{src}\" ! audioconvert ! audioresample ! voaacenc bitrate=192000 ! aacparse ! queue ! mux."
        ));
    }
    if req.microphone
        && let Some(src) = mic_source
    {
        desc.push_str(&format!(
            " pulsesrc device=\"{src}\" ! audioconvert ! audioresample ! voaacenc bitrate=128000 ! aacparse ! queue ! mux."
        ));
    }

    let element = gst::parse::launch(&desc).map_err(|e| anyhow!("gst parse: {e}"))?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("Parsed element is not a pipeline"))?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| anyhow!("Failed to start GStreamer pipeline: {e}"))?;
    Ok(pipeline)
}

fn spawn_ffmpeg_recorder(
    out_path: &Path,
    req: &StartRecordingRequest,
    desktop_bounds: Rect,
    sys_source: Option<&str>,
    mic_source: Option<&str>,
) -> Result<Child> {
    let fps = req.fps.clamp(15, 120);
    let crf = match req.quality {
        VideoQuality::High => "18",
        VideoQuality::Medium => "23",
        VideoQuality::Low => "28",
    };
    let display_env = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
    let gx = req.rect.x.round() as i32;
    let gy = req.rect.y.round() as i32;
    let mut w = ((req.rect.width.round() as i32).max(2)) & !1;
    let mut h = ((req.rect.height.round() as i32).max(2)) & !1;
    let max_w = desktop_bounds.width.round().max(2.0) as i32;
    let max_h = desktop_bounds.height.round().max(2.0) as i32;
    if gx + w > desktop_bounds.x as i32 + max_w {
        w = ((desktop_bounds.x as i32 + max_w - gx).max(2)) & !1;
    }
    if gy + h > desktop_bounds.y as i32 + max_h {
        h = ((desktop_bounds.y as i32 + max_h - gy).max(2)) & !1;
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-thread_queue_size",
        "512",
        "-f",
        "x11grab",
        "-draw_mouse",
        if req.show_cursor { "1" } else { "0" },
        "-framerate",
        &fps.to_string(),
        "-video_size",
        &format!("{w}x{h}"),
        "-i",
        &format!("{display_env}+{gx},{gy}"),
    ]);

    let mut audio_inputs = 0usize;
    if req.system_audio
        && let Some(src) = sys_source
    {
        cmd.args(["-thread_queue_size", "512", "-f", "pulse", "-i", src]);
        audio_inputs += 1;
    }
    if req.microphone
        && let Some(src) = mic_source
    {
        cmd.args(["-thread_queue_size", "512", "-f", "pulse", "-i", src]);
        audio_inputs += 1;
    }

    cmd.args(["-map", "0:v"]);
    for i in 1..=audio_inputs {
        cmd.args(["-map", &format!("{i}:a")]);
    }
    cmd.args([
        "-c:v", "libx264", "-preset", "veryfast", "-crf", crf, "-pix_fmt", "yuv420p",
    ]);
    if audio_inputs > 0 {
        cmd.args(["-c:a", "aac", "-b:a", "160k"]);
    }
    // Fragmented, flushed output stays playable if the app dies mid-recording; the recorder remuxes
    // it into a normal file with the index up front when the recording ends.
    cmd.args([
        "-movflags",
        "+frag_keyframe+empty_moov+default_base_moof",
        "-flush_packets",
        "1",
    ]);
    cmd.arg(out_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .context("Failed to spawn ffmpeg screen recorder")?;
    Ok(child)
}

/// Size a `width`x`height` video becomes under a `max_height` limit, keeping the aspect ratio and
/// even dimensions (H.264 needs them). `None` when it already fits.
pub(crate) fn downscaled_size(width: u32, height: u32, max_height: u32) -> Option<(u32, u32)> {
    if height <= max_height || width == 0 {
        return None;
    }
    let new_h = max_height & !1;
    let new_w = ((u64::from(width) * u64::from(new_h) / u64::from(height)) as u32) & !1;
    Some((new_w.max(2), new_h.max(2)))
}

/// Re-encodes `path` in place at a lower resolution when it is taller than `max_height`; audio is
/// copied. The original is replaced only after the new file is checked.
fn downscale_to_max_height(path: &Path, max_height: u32) -> Result<()> {
    let info = snapshotty_video::MediaProbeInfo::probe(path)?;
    let Some((w, h)) = downscaled_size(
        info.natural_size.width.round() as u32,
        info.natural_size.height.round() as u32,
        max_height,
    ) else {
        return Ok(());
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let tmp = path.with_file_name(format!(".downscaling.{ext}"));
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(path)
        .args([
            "-map",
            "0",
            "-vf",
            &format!("scale={w}:{h}:flags=lanczos"),
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "copy",
        ])
        .args(if ext == "mp4" {
            ["-movflags", "+faststart"]
        } else {
            ["-f", "mov"]
        })
        .arg(&tmp)
        .stdin(Stdio::null())
        .status()
        .context("could not run ffmpeg")?;
    let ok = status.success()
        && snapshotty_video::MediaProbeInfo::probe(&tmp)
            .is_ok_and(|i| (i.duration_seconds - info.duration_seconds).abs() < 1.0);
    if !ok {
        let _ = fs::remove_file(&tmp);
        bail!("ffmpeg could not scale the recording to {w}x{h}");
    }
    fs::rename(&tmp, path).context("could not replace the recording")
}

/// Asks ffmpeg to finish (SIGINT writes the file's trailer) and waits for it, killing it after
/// `timeout`. Does nothing for a process that already exited, so a stale pid is never signalled.
fn interrupt_and_wait(child: &mut Child, timeout: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGINT);
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < timeout => {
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

/// Path of the `index`th (0-based) segment of a paused recording: `capture.mp4`,
/// `capture (part 2).mp4`, … in the staging folder.
fn next_segment_path(staging_dir: &Path, first: &Path, index: usize) -> PathBuf {
    let ext = first.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    gnome_screencast::with_extension(
        &gnome_screencast::segment_template(&staging_dir.join("capture"), index),
        ext,
    )
}

/// Joins the segments of a paused recording into `out` (the recording's `capture.<ext>`).
fn join_paused_segments(segments: &[PathBuf], out: &Path) -> Result<()> {
    let ext = out.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let joined = out.with_file_name(format!("capture-joined.{ext}"));
    // join_and_finalize concatenates without re-encoding, writes the index up front and removes
    // the segments once the joined file exists.
    gnome_screencast::join_and_finalize(segments, &[], &joined)?;
    fs::rename(&joined, out).context("could not put the joined recording in place")
}

fn spawn_parec_meter(device: &str, stop: &AtomicBool, rms_bits: &AtomicU32) {
    let Ok(mut child) = Command::new("parec")
        .args([
            "-d",
            device,
            "--rate=16000",
            "--channels=1",
            "--format=s16le",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        return;
    };
    let mut buf = [0u8; 1024];
    while !stop.load(Ordering::Relaxed) {
        match out.read(&mut buf) {
            Ok(n) if n >= 2 => {
                let mut sum_sq = 0.0f64;
                let samples = n / 2;
                for pair in buf[..samples * 2].as_chunks::<2>().0 {
                    let s = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
                    sum_sq += s * s;
                }
                let rms = ((sum_sq / samples as f64).sqrt() as f32).clamp(0.0, 1.0);
                rms_bits.store(rms.to_bits(), Ordering::Relaxed);
            }
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn parse_pactl_sources(raw: &str, monitors_only: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() < 2 {
            continue;
        }
        let name = cols[1].trim();
        let is_monitor = name.ends_with(".monitor");
        if is_monitor != monitors_only {
            continue;
        }
        let label = name
            .trim_start_matches("alsa_input.")
            .trim_start_matches("alsa_output.")
            .trim_end_matches(".monitor")
            .replace(['_', '.'], " ");
        out.push((name.to_string(), label));
    }
    out
}

fn move_or_copy(src: &Path, dst: &Path) -> Result<()> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    fs::copy(src, dst)?;
    let _ = fs::remove_file(src);
    Ok(())
}

pub(crate) fn extract_first_video_frame(video_path: &Path) -> Option<image::RgbaImage> {
    let tmp = std::env::temp_dir().join(format!("snapshotty-thumb-{}.png", Uuid::new_v4()));
    let status = Command::new("ffmpeg")
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args(["-frames:v", "1", "-f", "image2"])
        .arg(&tmp)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    let img = if status.success() && tmp.exists() {
        image::open(&tmp).ok().map(|i| i.to_rgba8())
    } else {
        None
    };
    let _ = fs::remove_file(&tmp);
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_timeline_subtracts_paused_intervals() {
        let t0 = Instant::now();
        let mut tl = RecordingPauseTimeline {
            started_at: t0,
            paused_at: None,
            accumulated_paused: Duration::ZERO,
        };
        assert!(!tl.is_paused());
        assert!(tl.pause(t0 + Duration::from_secs(2)));
        assert!(tl.is_paused());
        assert!(tl.media_time_secs(t0 + Duration::from_secs(5)).is_none());
        assert!(tl.resume(t0 + Duration::from_secs(7)));
        let active = tl.media_time_secs(t0 + Duration::from_secs(10)).unwrap();
        assert!(
            (active - 5.0).abs() < 0.001,
            "expected 5s active, got {active}"
        );
    }

    fn x11_request() -> StartRecordingRequest {
        StartRecordingRequest {
            rect: Rect::new(0.0, 0.0, 320.0, 200.0),
            display_id: None,
            window: None,
            matched_candidates: None,
            format: VideoFormat::Mp4,
            quality: VideoQuality::Low,
            fps: 15,
            convert_to_gif: false,
            show_cursor: false,
            system_audio: false,
            microphone: false,
            record_camera: false,
            output_override: None,
            is_cli_session: false,
        }
    }

    /// The paused time must not end up in the video: that was the whole point of segmenting the
    /// FFmpeg recorder instead of freezing it with SIGSTOP (x11grab stamps frames with the wall
    /// clock, so a frozen ffmpeg leaves a frozen frame as long as the pause).
    #[test]
    fn paused_ffmpeg_recording_has_no_gap_and_joins_in_order() {
        // x11grab needs an X server (XWayland is enough); skip where there is none.
        let Some(display) = std::env::var_os("DISPLAY") else {
            return;
        };
        let probe = Command::new("ffmpeg")
            .args(["-v", "error", "-f", "x11grab", "-i"])
            .arg(format!("{}+0,0", display.to_string_lossy()))
            .args(["-frames:v", "1", "-f", "null", "-"])
            .stdin(Stdio::null())
            .status();
        if !probe.is_ok_and(|s| s.success()) {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let raw = dir.path().join("capture.mp4");
        let req = x11_request();
        let bounds = Rect::new(0.0, 0.0, 1280.0, 720.0);

        let mut child = spawn_ffmpeg_recorder(&raw, &req, bounds, None, None).unwrap();
        std::thread::sleep(Duration::from_millis(1800));
        interrupt_and_wait(&mut child, Duration::from_secs(5));
        // Interrupting an ffmpeg that already ended must be harmless (its pid may be reused).
        interrupt_and_wait(&mut child, Duration::from_secs(5));

        std::thread::sleep(Duration::from_secs(3)); // the paused time

        let second = next_segment_path(dir.path(), &raw, 1);
        assert!(second.to_string_lossy().ends_with("capture (part 2).mp4"));
        let mut child = spawn_ffmpeg_recorder(&second, &req, bounds, None, None).unwrap();
        std::thread::sleep(Duration::from_millis(1800));
        interrupt_and_wait(&mut child, Duration::from_secs(5));

        join_paused_segments(&[raw.clone(), second.clone()], &raw).unwrap();
        let info = snapshotty_video::MediaProbeInfo::probe(&raw).unwrap();
        assert!(
            (2.4..=4.6).contains(&info.duration_seconds),
            "two ~1.8 s segments around a 3 s pause came out {} s long",
            info.duration_seconds
        );
        assert!(!second.exists(), "joined segments are removed");
    }

    #[test]
    fn parses_pactl_sources_separating_mics_and_monitors() {
        let sample = "42\talsa_output.pci-0000.analog-stereo.monitor\tPipeWire\ts32le\tRUNNING\n\
                      43\talsa_input.usb-Blue_Yeti.mono-fallback\tPipeWire\ts16le\tSUSPENDED\n";
        let mics = parse_pactl_sources(sample, false);
        assert_eq!(mics.len(), 1);
        assert!(mics[0].0.contains("usb-Blue_Yeti"));

        let mons = parse_pactl_sources(sample, true);
        assert_eq!(mons.len(), 1);
        assert!(mons[0].0.ends_with(".monitor"));
    }

    #[test]
    fn downscaling_keeps_the_aspect_ratio_and_even_sizes() {
        assert_eq!(downscaled_size(3840, 2160, 1080), Some((1920, 1080)));
        assert_eq!(downscaled_size(1920, 1080, 1080), None, "already fits");
        assert_eq!(downscaled_size(1304, 606, 480), Some((1032, 480)));
        assert_eq!(downscaled_size(2561, 1441, 720), Some((1278, 720)));
        assert_eq!(downscaled_size(0, 500, 100), None);
    }

    #[test]
    fn a_tall_recording_is_scaled_down_and_keeps_its_length() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.mp4");
        let ok = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=1280x720:rate=15:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=2",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(&file)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        downscale_to_max_height(&file, 360).unwrap();
        let info = snapshotty_video::MediaProbeInfo::probe(&file).unwrap();
        assert_eq!(
            (
                info.natural_size.width as u32,
                info.natural_size.height as u32
            ),
            (640, 360)
        );
        assert!((info.duration_seconds - 2.0).abs() < 0.5);
        assert_eq!(info.audio_track_ids.len(), 1, "audio is kept");
    }
}
