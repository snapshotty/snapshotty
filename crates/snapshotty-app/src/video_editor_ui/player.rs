//! Live preview engine for the Video Editor: GStreamer decode → Cairo composite
//! (cursor layer, zoom viewport + shutter blur, camera layer, captions, canvas background).
//!
//! All heavy work happens on a dedicated worker thread that always renders the *latest* submitted
//! [`FrameJob`]; the GTK thread only polls for finished frames and paints them.

use anyhow::{Context, Result, anyhow};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use image::RgbaImage;
use snapshotty_annotate::CanvasEffects;
use snapshotty_annotate::background::{
    cairo_surface_to_rgba, render_background_and_frame, rgba_to_cairo_surface,
};
use snapshotty_core::{Rect, Size};
use snapshotty_video::AutoFocusCameraSample;
use snapshotty_video::{
    CameraLayer, CaptionRenderer, CursorLayer, MediaProbeInfo, MotionBlurEngine,
    VideoEditorAutoFocusEngine, VideoEditorCameraState, VideoEditorCaptionSettings,
    VideoEditorMotionBlurSettings, ZoomCalculator, ZoomSegment,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use uuid::Uuid;

/// Maximum decoded width used by the live preview (export always uses the full-resolution source).
pub const PREVIEW_MAX_WIDTH: u32 = 1280;

fn fit_even(natural: Size, max_w: u32) -> (u32, u32) {
    let nw = natural.width.max(2.0);
    let nh = natural.height.max(2.0);
    let scale = (f64::from(max_w) / nw).min(1.0);
    let w = ((nw * scale).round() as u32).max(2) & !1;
    let h = ((nh * scale).round() as u32).max(2) & !1;
    (w.max(2), h.max(2))
}

// =============================================================================
// Frame job / result types
// =============================================================================

/// Zoom context shared with the worker so it can compute the camera shutter plan.
#[derive(Debug, Clone, Default)]
pub struct ZoomContext {
    pub segments: Vec<ZoomSegment>,
    pub mapped_paths: HashMap<Uuid, Vec<AutoFocusCameraSample>>,
    pub transition: f64,
    pub motion_blur: VideoEditorMotionBlurSettings,
}

/// Studio camera overlay layer + backing sidecar file.
#[derive(Debug, Clone)]
pub struct CameraOverlay {
    pub layer: CameraLayer,
    pub path: PathBuf,
}

/// Everything the worker needs to render one preview frame.
#[derive(Clone)]
pub struct FrameJob {
    pub seq: u64,
    pub timeline_time: f64,
    pub path: PathBuf,
    pub source_time: f64,
    pub is_primary: bool,
    pub camera_state: VideoEditorCameraState,
    pub zoom: Arc<ZoomContext>,
    pub canvas: Option<CanvasEffects>,
    pub cursor: Option<Arc<CursorLayer>>,
    pub camera_overlay: Option<Arc<CameraOverlay>>,
    pub caption: Option<(String, VideoEditorCaptionSettings)>,
    pub frame_duration: f64,
}

/// A finished frame as premultiplied BGRA (Cairo `ARgb32`) bytes.
pub struct RenderedFrame {
    pub seq: u64,
    pub width: i32,
    pub height: i32,
    pub stride: i32,
    pub bgra: Vec<u8>,
    pub timeline_time: f64,
}

impl RenderedFrame {
    pub fn from_rgba(seq: u64, timeline_time: f64, img: &RgbaImage) -> Self {
        let w = img.width() as usize;
        let h = img.height() as usize;
        let mut out = vec![0u8; w * h * 4];
        for (i, px) in img.as_raw().as_chunks::<4>().0.iter().enumerate() {
            let a = u32::from(px[3]);
            let o = i * 4;
            out[o] = ((u32::from(px[2]) * a + 127) / 255) as u8;
            out[o + 1] = ((u32::from(px[1]) * a + 127) / 255) as u8;
            out[o + 2] = ((u32::from(px[0]) * a + 127) / 255) as u8;
            out[o + 3] = px[3];
        }
        Self {
            seq,
            width: w as i32,
            height: h as i32,
            stride: (w * 4) as i32,
            bgra: out,
            timeline_time,
        }
    }

    pub fn to_rgba(&self) -> Option<RgbaImage> {
        let mut raw = Vec::with_capacity(self.bgra.len());
        for px in self.bgra.as_chunks::<4>().0 {
            raw.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        RgbaImage::from_raw(self.width as u32, self.height as u32, raw)
    }
}

// =============================================================================
// Decoders
// =============================================================================

struct VideoDecoder {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
    width: u32,
    height: u32,
    duration: f64,
    cur: Option<(f64, RgbaImage)>,
    next: Option<(f64, RgbaImage)>,
    eof: bool,
}

impl VideoDecoder {
    fn open(path: &Path, max_w: u32) -> Result<Self> {
        gst::init().context("GStreamer init failed")?;
        let probe = MediaProbeInfo::probe(path)?;
        let (w, h) = fit_even(probe.natural_size, max_w);

        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("filesrc")
            .property("location", path.to_string_lossy().as_ref())
            .build()
            .context("filesrc unavailable")?;
        let dec = gst::ElementFactory::make("decodebin")
            .build()
            .context("decodebin unavailable")?;
        let conv = gst::ElementFactory::make("videoconvert")
            .build()
            .context("videoconvert unavailable")?;
        let scale = gst::ElementFactory::make("videoscale")
            .build()
            .context("videoscale unavailable")?;
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", w as i32)
            .field("height", h as i32)
            .build();
        let capsf = gst::ElementFactory::make("capsfilter")
            .property("caps", &caps)
            .build()
            .context("capsfilter unavailable")?;
        let sink_el = gst::ElementFactory::make("appsink")
            .property("sync", false)
            .property("max-buffers", 3u32)
            .property("drop", false)
            .build()
            .context("appsink unavailable")?;

        pipeline.add_many([&src, &dec, &conv, &scale, &capsf, &sink_el])?;
        src.link(&dec)?;
        gst::Element::link_many([&conv, &scale, &capsf, &sink_el])?;

        let conv_weak = conv.downgrade();
        dec.connect_pad_added(move |_, pad| {
            let Some(conv) = conv_weak.upgrade() else {
                return;
            };
            let Some(sink_pad) = conv.static_pad("sink") else {
                return;
            };
            if sink_pad.is_linked() {
                return;
            }
            let caps = pad.query_caps(None);
            let is_video = caps
                .structure(0)
                .is_some_and(|s| s.name().as_str().starts_with("video/"));
            if is_video {
                let _ = pad.link(&sink_pad);
            }
        });

        let sink = sink_el
            .clone()
            .downcast::<gst_app::AppSink>()
            .map_err(|_| anyhow!("appsink downcast failed"))?;

        pipeline
            .set_state(gst::State::Paused)
            .map_err(|e| anyhow!("pipeline pause failed: {e:?}"))?;
        let _ = pipeline.state(gst::ClockTime::from_seconds(5));
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| anyhow!("pipeline play failed: {e:?}"))?;

        Ok(Self {
            pipeline,
            sink,
            width: w,
            height: h,
            duration: probe.duration_seconds,
            cur: None,
            next: None,
            eof: false,
        })
    }

    fn pull(&self) -> Option<(f64, RgbaImage)> {
        let sample = self
            .sink
            .try_pull_sample(gst::ClockTime::from_mseconds(2500))?;
        let buf = sample.buffer()?;
        let pts = buf.pts().map_or(0.0, |p| p.nseconds() as f64 / 1e9);
        let map = buf.map_readable().ok()?;
        let need = (self.width as usize) * (self.height as usize) * 4;
        if map.len() < need {
            return None;
        }
        let img = RgbaImage::from_raw(self.width, self.height, map.as_slice()[..need].to_vec())?;
        Some((pts, img))
    }

    fn seek_to(&mut self, t: f64) {
        let ns = (t.max(0.0) * 1e9) as u64;
        let _ = self.pipeline.seek_simple(
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::ClockTime::from_nseconds(ns),
        );
        self.cur = None;
        self.next = None;
        self.eof = false;
    }

    fn frame_at(&mut self, t: f64) -> Option<RgbaImage> {
        let t = t.clamp(0.0, self.duration.max(0.0));
        let need_seek = match (&self.cur, &self.next) {
            (None, None) => true,
            (Some((p, _)), _) if t + 0.001 < *p => true,
            (Some((p, _)), None) if !self.eof && t > *p + 1.0 => true,
            (_, Some((np, _))) if t > *np + 1.0 => true,
            _ => false,
        };
        if need_seek {
            self.seek_to(t);
        }
        loop {
            if self.next.is_none() && !self.eof {
                self.next = self.pull();
                if self.next.is_none() {
                    self.eof = true;
                }
            }
            let advance = match &self.next {
                Some((np, _)) => *np <= t + 0.001 || self.cur.is_none(),
                None => false,
            };
            if advance {
                self.cur = self.next.take();
            } else {
                break;
            }
        }
        self.cur.as_ref().map(|(_, img)| img.clone())
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

struct GifDecoderCache {
    frames: Vec<(f64, RgbaImage)>,
    duration: f64,
}

impl GifDecoderCache {
    fn load(path: &Path, max_w: u32) -> Result<Self> {
        use image::AnimationDecoder;
        let file = std::fs::File::open(path)?;
        let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file))?;
        let mut frames = Vec::new();
        let mut t = 0.0f64;
        for frame in decoder.into_frames().take(900) {
            let frame = frame?;
            let (num, den) = frame.delay().numer_denom_ms();
            let delay = if den == 0 {
                0.1
            } else {
                (f64::from(num) / f64::from(den) / 1000.0).max(0.02)
            };
            let mut img = frame.into_buffer();
            if img.width() > max_w {
                let scale = f64::from(max_w) / f64::from(img.width());
                let nh = ((f64::from(img.height()) * scale).round() as u32).max(1);
                img =
                    image::imageops::resize(&img, max_w, nh, image::imageops::FilterType::Triangle);
            }
            frames.push((t, img));
            t += delay;
        }
        if frames.is_empty() {
            return Err(anyhow!("GIF contains no frames"));
        }
        Ok(Self {
            frames,
            duration: t,
        })
    }

    fn frame_at(&self, t: f64) -> Option<RgbaImage> {
        let t = t.clamp(0.0, self.duration);
        let idx = self
            .frames
            .partition_point(|(start, _)| *start <= t)
            .saturating_sub(1);
        self.frames.get(idx).map(|(_, img)| img.clone())
    }
}

enum Source {
    Video(VideoDecoder),
    Gif(GifDecoderCache),
}

impl Source {
    fn open(path: &Path, max_w: u32) -> Result<Self> {
        let is_gif = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        if is_gif {
            Ok(Self::Gif(GifDecoderCache::load(path, max_w)?))
        } else {
            Ok(Self::Video(VideoDecoder::open(path, max_w)?))
        }
    }

    fn frame_at(&mut self, t: f64) -> Option<RgbaImage> {
        match self {
            Self::Video(v) => v.frame_at(t),
            Self::Gif(g) => g.frame_at(t),
        }
    }
}

// =============================================================================
// Compositor
// =============================================================================

fn with_cairo<F>(img: &RgbaImage, draw: F) -> Result<RgbaImage>
where
    F: FnOnce(&cairo::Context) -> Result<()>,
{
    let mut surface = rgba_to_cairo_surface(img)?;
    {
        let cr = cairo::Context::new(&surface).map_err(|e| anyhow!("cairo context: {e}"))?;
        draw(&cr)?;
    }
    cairo_surface_to_rgba(&mut surface)
}

fn apply_zoom(frame: RgbaImage, job: &FrameJob) -> RgbaImage {
    let (fw, fh) = frame.dimensions();
    let size = Size::new(f64::from(fw), f64::from(fh));
    let motion = &job.zoom.motion_blur;
    if motion.effective_camera_strength() > 0.001 && !job.zoom.segments.is_empty() {
        let plan = MotionBlurEngine::shutter_plan(
            job.timeline_time,
            job.frame_duration,
            size,
            &job.zoom.segments,
            &job.zoom.mapped_paths,
            job.zoom.transition,
            motion,
        );
        if plan.is_active() {
            return MotionBlurEngine::render_zoomed_with_shutter_blur(&frame, (fw, fh), &plan);
        }
    }
    let st = job.camera_state;
    if st.zoom_level <= 1.0001 {
        return frame;
    }
    let crop = ZoomCalculator::crop_rect_for_camera(st.center, st.zoom_level, size);
    let x = crop.x.round().max(0.0) as u32;
    let y = crop.y.round().max(0.0) as u32;
    let w = (crop.width.round() as u32).clamp(1, fw.saturating_sub(x).max(1));
    let h = (crop.height.round() as u32).clamp(1, fh.saturating_sub(y).max(1));
    let cropped = image::imageops::crop_imm(&frame, x, y, w, h).to_image();
    image::imageops::resize(&cropped, fw, fh, image::imageops::FilterType::Triangle)
}

struct Compositor {
    captions: CaptionRenderer,
}

impl Compositor {
    fn compose(
        &mut self,
        job: &FrameJob,
        mut frame: RgbaImage,
        camera_frame: Option<RgbaImage>,
    ) -> Result<RgbaImage> {
        let (fw, fh) = frame.dimensions();
        let size = Size::new(f64::from(fw), f64::from(fh));

        if job.is_primary
            && let Some(cursor) = &job.cursor
            && cursor.is_active()
        {
            frame = with_cairo(&frame, |cr| {
                cursor.draw_at_source_time(cr, job.source_time, size, job.frame_duration)
            })?;
        }

        frame = apply_zoom(frame, job);

        let want_camera = job.is_primary && job.camera_overlay.is_some() && camera_frame.is_some();
        let want_caption = job.is_primary && job.caption.is_some();
        if want_camera || want_caption {
            let video_rect = Rect::new(0.0, 0.0, size.width, size.height);
            let captions = &mut self.captions;
            frame = with_cairo(&frame, |cr| {
                if let (Some(overlay), Some(cam)) = (&job.camera_overlay, &camera_frame) {
                    overlay
                        .layer
                        .draw_at_source_time(cr, cam, job.source_time, video_rect)?;
                }
                if let Some((text, settings)) = &job.caption {
                    captions.draw_caption_onto_cairo(cr, text, settings, video_rect)?;
                }
                Ok(())
            })?;
        }

        if let Some(canvas) = &job.canvas {
            frame = render_background_and_frame(&frame, canvas, None)?;
        }
        Ok(frame)
    }
}

// =============================================================================
// Worker thread
// =============================================================================

#[derive(Default)]
struct JobSlot {
    job: Option<FrameJob>,
    stop: bool,
}

struct WorkerShared {
    slot: Mutex<JobSlot>,
    cv: Condvar,
    out: Mutex<Option<RenderedFrame>>,
    version: AtomicU64,
    busy: AtomicBool,
}

fn open_source(
    sources: &mut HashMap<PathBuf, Source>,
    failed: &mut HashMap<PathBuf, std::time::Instant>,
    path: &Path,
    max_w: u32,
) -> bool {
    if sources.contains_key(path) {
        return true;
    }
    if let Some(when) = failed.get(path)
        && when.elapsed() < Duration::from_secs(5)
    {
        return false;
    }
    match Source::open(path, max_w) {
        Ok(src) => {
            sources.insert(path.to_path_buf(), src);
            true
        }
        Err(err) => {
            tracing::warn!(
                "video editor preview: cannot open {}: {err:#}",
                path.display()
            );
            failed.insert(path.to_path_buf(), std::time::Instant::now());
            false
        }
    }
}

fn worker_main(shared: Arc<WorkerShared>) {
    let mut sources: HashMap<PathBuf, Source> = HashMap::new();
    let mut failed: HashMap<PathBuf, std::time::Instant> = HashMap::new();
    let mut comp = Compositor {
        captions: CaptionRenderer::new(),
    };
    loop {
        let job = {
            let Ok(mut guard) = shared.slot.lock() else {
                return;
            };
            loop {
                if guard.stop {
                    return;
                }
                if let Some(job) = guard.job.take() {
                    break job;
                }
                guard = match shared.cv.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };
        shared.busy.store(true, Ordering::SeqCst);

        // Evict decoders for stale clips to bound pipelines.
        if sources.len() > 4 {
            sources.retain(|p, _| *p == job.path);
        }

        let mut result: Option<RgbaImage> = None;
        if open_source(&mut sources, &mut failed, &job.path, PREVIEW_MAX_WIDTH) {
            let frame = sources
                .get_mut(&job.path)
                .and_then(|s| s.frame_at(job.source_time));
            if let Some(frame) = frame {
                let camera_frame = if job.is_primary
                    && let Some(overlay) = &job.camera_overlay
                    && open_source(&mut sources, &mut failed, &overlay.path, 640)
                {
                    sources
                        .get_mut(&overlay.path)
                        .and_then(|s| s.frame_at(job.source_time))
                } else {
                    None
                };
                match comp.compose(&job, frame, camera_frame) {
                    Ok(img) => result = Some(img),
                    Err(err) => tracing::warn!("video editor preview compose failed: {err:#}"),
                }
            }
        }

        if let Some(img) = result {
            let rendered = RenderedFrame::from_rgba(job.seq, job.timeline_time, &img);
            if let Ok(mut out) = shared.out.lock() {
                *out = Some(rendered);
            }
            shared.version.fetch_add(1, Ordering::SeqCst);
        }
        shared.busy.store(false, Ordering::SeqCst);
    }
}

/// UI-thread handle owning the worker thread and the most recent finished frame.
pub struct PreviewEngine {
    shared: Arc<WorkerShared>,
    seen_version: std::cell::Cell<u64>,
    seq: std::cell::Cell<u64>,
    surface: std::cell::RefCell<Option<cairo::ImageSurface>>,
    last_frame_size: std::cell::Cell<(i32, i32)>,
    last_rgba_bytes: std::cell::RefCell<Option<(i32, i32, Vec<u8>)>>,
}

impl PreviewEngine {
    pub fn new() -> Self {
        let shared = Arc::new(WorkerShared {
            slot: Mutex::new(JobSlot::default()),
            cv: Condvar::new(),
            out: Mutex::new(None),
            version: AtomicU64::new(0),
            busy: AtomicBool::new(false),
        });
        let worker_shared = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("snapshotty-video-preview".into())
            .spawn(move || worker_main(worker_shared));
        Self {
            shared,
            seen_version: std::cell::Cell::new(0),
            seq: std::cell::Cell::new(0),
            surface: std::cell::RefCell::new(None),
            last_frame_size: std::cell::Cell::new((0, 0)),
            last_rgba_bytes: std::cell::RefCell::new(None),
        }
    }

    pub fn next_seq(&self) -> u64 {
        let n = self.seq.get() + 1;
        self.seq.set(n);
        n
    }

    pub fn submit(&self, job: FrameJob) {
        if let Ok(mut slot) = self.shared.slot.lock() {
            slot.job = Some(job);
            self.shared.cv.notify_one();
        }
    }

    pub fn is_busy(&self) -> bool {
        self.shared.busy.load(Ordering::SeqCst)
            || self
                .shared
                .slot
                .lock()
                .map(|s| s.job.is_some())
                .unwrap_or(false)
    }

    /// Converts a newly finished frame into a Cairo surface. Returns `true` when the view changed.
    pub fn poll(&self) -> bool {
        let version = self.shared.version.load(Ordering::SeqCst);
        if version == self.seen_version.get() {
            return false;
        }
        self.seen_version.set(version);
        let frame = match self.shared.out.lock() {
            Ok(mut out) => out.take(),
            Err(_) => None,
        };
        let Some(frame) = frame else {
            return false;
        };
        self.last_frame_size.set((frame.width, frame.height));
        *self.last_rgba_bytes.borrow_mut() = Some((frame.width, frame.height, frame.bgra.clone()));
        match cairo::ImageSurface::create_for_data(
            frame.bgra,
            cairo::Format::ARgb32,
            frame.width,
            frame.height,
            frame.stride,
        ) {
            Ok(surface) => {
                *self.surface.borrow_mut() = Some(surface);
                true
            }
            Err(_) => false,
        }
    }

    pub fn surface(&self) -> Option<cairo::ImageSurface> {
        self.surface.borrow().clone()
    }

    pub fn frame_size(&self) -> (i32, i32) {
        self.last_frame_size.get()
    }

    /// JPEG bytes of the current preview frame (for vision-capable AI providers).
    pub fn current_jpeg(&self) -> Option<Vec<u8>> {
        let guard = self.last_rgba_bytes.borrow();
        let (w, h, bgra) = guard.as_ref()?;
        let frame = RenderedFrame {
            seq: 0,
            width: *w,
            height: *h,
            stride: *w * 4,
            bgra: bgra.clone(),
            timeline_time: 0.0,
        };
        let img = frame.to_rgba()?;
        snapshotty_agent::AgentToolImage::encode_rgba_jpeg_bytes(
            &img,
            snapshotty_agent::AgentToolImage::MAX_LONG_EDGE,
        )
    }
}

impl Default for PreviewEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreviewEngine {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.shared.slot.lock() {
            slot.stop = true;
            slot.job = None;
        }
        self.shared.cv.notify_all();
    }
}

// =============================================================================
// Audio preview (playbin, audio only)
// =============================================================================

/// Lightweight audio-only preview of the primary recording that follows the playhead,
/// the current speed segment, and the audio mixer volume.
pub struct AudioPreview {
    pipeline: gst::Element,
    playing: bool,
    last_rate: f64,
    expected_source: f64,
    last_sync: std::time::Instant,
}

impl AudioPreview {
    pub fn new(path: &Path) -> Option<Self> {
        gst::init().ok()?;
        let gfile = gtk4::gio::File::for_path(path);
        let uri = gtk4::gio::prelude::FileExt::uri(&gfile).to_string();
        let pipeline = gst::ElementFactory::make("playbin")
            .property("uri", uri.as_str())
            .build()
            .ok()?;
        pipeline.set_property_from_str("flags", "audio+soft-volume");
        pipeline.set_property("volume", 1.0f64);
        pipeline.set_state(gst::State::Paused).ok()?;
        Some(Self {
            pipeline,
            playing: false,
            last_rate: 1.0,
            expected_source: 0.0,
            last_sync: std::time::Instant::now(),
        })
    }

    fn seek(&mut self, source_time: f64, rate: f64) {
        let ns = (source_time.max(0.0) * 1e9) as u64;
        let _ = self.pipeline.seek(
            rate,
            gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
            gst::SeekType::Set,
            gst::ClockTime::from_nseconds(ns),
            gst::SeekType::None,
            gst::ClockTime::NONE,
        );
        self.expected_source = source_time;
        self.last_rate = rate;
        self.last_sync = std::time::Instant::now();
    }

    pub fn set_volume(&self, volume: f64) {
        self.pipeline.set_property("volume", volume.clamp(0.0, 4.0));
    }

    pub fn pause(&mut self) {
        if self.playing {
            let _ = self.pipeline.set_state(gst::State::Paused);
            self.playing = false;
        }
    }

    /// Keeps the audio element aligned with the playhead while playing.
    /// `source_time` is `None` over non-primary clips (audio is paused there).
    pub fn sync(&mut self, source_time: Option<f64>, rate: f64, volume: f64) {
        let Some(src) = source_time else {
            self.pause();
            return;
        };
        let audible = rate <= 2.5 && volume > 0.001;
        self.set_volume(if audible { volume } else { 0.0 });
        let elapsed = self.last_sync.elapsed().as_secs_f64();
        let projected = self.expected_source + elapsed * self.last_rate;
        let drift = (projected - src).abs();
        if !self.playing {
            self.seek(src, rate);
            let _ = self.pipeline.set_state(gst::State::Playing);
            self.playing = true;
        } else if (rate - self.last_rate).abs() > 1e-6 || drift > 0.15 {
            // 0.15 s: small enough that cut-out audio is skipped, large enough to ignore timer jitter.
            self.seek(src, rate);
        }
    }
}

impl Drop for AudioPreview {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Convenience used by the window to build mapped autofocus paths in structural time.
pub fn build_mapped_paths(
    segments: &[ZoomSegment],
    source_paths: impl Fn(Uuid) -> Vec<AutoFocusCameraSample>,
    placements: &[snapshotty_video::TimelinePlacement],
) -> HashMap<Uuid, Vec<AutoFocusCameraSample>> {
    let mut out = HashMap::new();
    for seg in segments {
        if seg.is_auto_mode() {
            let src = source_paths(seg.id);
            if !src.is_empty() {
                out.insert(
                    seg.id,
                    VideoEditorAutoFocusEngine::remap_to_timeline(&src, placements),
                );
            }
        }
    }
    out
}
