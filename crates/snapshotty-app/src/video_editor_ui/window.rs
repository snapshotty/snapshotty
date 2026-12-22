//! Video & GIF Editor Window Manager: playback loop, GStreamer preview/audio sync,
//! non-destructive multi-clip timeline, Studio Zoom/Cursor/Camera/Captions composer, and Export.

use super::ai_panel::build_ai_inspector;
use super::crop_view::CropView;
use super::player::{
    AudioPreview, CameraOverlay, FrameJob, PreviewEngine, ZoomContext, build_mapped_paths,
};
use super::timeline_view::{TimelineHost, TimelineView, format_bytes, format_time, lock_state};
use crate::overlays::common::run_blocking;
use crate::state::{AppAction, AppContext};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_config::VideoEditorAiLayout;
use snapshotty_core::{CaptureKind, CaptureNamingContext, CaptureOutputNaming, SnapshottyPaths};
use snapshotty_db::CaptureHistoryType;
use snapshotty_video::{
    CameraLayer, CursorLayer, TimelineClip, VideoEditorCameraState, VideoEditorExporter,
    VideoEditorState,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub struct VideoEditorWindowManager {
    app: gtk4::Application,
    ctx: Arc<AppContext>,
    windows: RefCell<HashMap<String, gtk4::Window>>,
    self_weak: RefCell<Option<Weak<Self>>>,
}

impl VideoEditorWindowManager {
    pub fn new(app: &gtk4::Application, ctx: Arc<AppContext>) -> Rc<Self> {
        let mgr = Rc::new(Self {
            app: app.clone(),
            ctx,
            windows: RefCell::new(HashMap::new()),
            self_weak: RefCell::new(None),
        });
        *mgr.self_weak.borrow_mut() = Some(Rc::downgrade(&mgr));
        mgr
    }

    pub fn open_file(self: &Rc<Self>, path: Option<PathBuf>, quick_access_id: Option<Uuid>) {
        if let Some(p) = path {
            let key = p.to_string_lossy().into_owned();
            if let Some(existing) = self.windows.borrow().get(&key) {
                existing.present();
                return;
            }
            self.launch_editor(p, quick_access_id);
        } else {
            let dialog = gtk4::FileDialog::builder()
                .title("Open Video or GIF to Edit")
                .build();
            let this = self.clone();
            dialog.open(
                gtk4::Window::NONE,
                gtk4::gio::Cancellable::NONE,
                move |res| {
                    if let Ok(file) = res
                        && let Some(p) = file.path()
                    {
                        this.launch_editor(p, quick_access_id);
                    }
                },
            );
        }
    }

    fn launch_editor(self: &Rc<Self>, path: PathBuf, quick_access_id: Option<Uuid>) {
        let ed_state = match VideoEditorState::open(&path, Some(&self.ctx.paths)) {
            Ok(mut s) => {
                // "Zoom transition" in Settings: how long a zoom takes to ease in and out.
                s.zoom_transition_duration = self
                    .ctx
                    .prefs()
                    .recording
                    .video_editor_zoom_transition_duration
                    .clamp(0.1, 2.0);
                s
            }
            Err(err) => {
                self.ctx.dispatch(AppAction::ShowToast {
                    title: "Cannot open video".into(),
                    body: Some(err.to_string()),
                    is_error: true,
                });
                return;
            }
        };

        let key = path.to_string_lossy().into_owned();
        let file_label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Video Editor");

        let win = gtk4::Window::builder()
            .application(&self.app)
            .title(format!("{file_label} — Snapshotty Video Studio"))
            .default_width(1260)
            .default_height(820)
            .build();
        win.add_css_class("snapshotty-panel");

        let qa_id = quick_access_id;
        if let Some(id) = qa_id {
            self.ctx
                .dispatch(AppAction::QuickAccessEditing { id, editing: true });
        }
        let state = Arc::new(Mutex::new(ed_state));
        let preview = Rc::new(PreviewEngine::new());
        let audio = Rc::new(RefCell::new(AudioPreview::new(&path)));
        let playing = Rc::new(Cell::new(false));
        let last_tick = Rc::new(RefCell::new(Instant::now()));

        let preview_area = gtk4::DrawingArea::new();
        preview_area.set_hexpand(true);
        preview_area.set_vexpand(true);
        preview_area.set_content_height(380);
        let crop = CropView::new(state.clone(), preview.clone(), &preview_area);
        {
            let prev = preview.clone();
            let crop = crop.clone();
            preview_area.set_draw_func(move |_, cr, w, h| {
                cr.set_source_rgba(0.07, 0.08, 0.11, 1.0);
                cr.paint().ok();
                if let Some(surface) = prev.surface() {
                    let frame = prev.frame_size();
                    if let Some(p) = crop.picture_rect(f64::from(w), f64::from(h)) {
                        let scale = p.width / f64::from(frame.0);
                        cr.save().ok();
                        cr.translate(p.x, p.y);
                        cr.scale(scale, scale);
                        let _ = cr.set_source_surface(&surface, 0.0, 0.0);
                        cr.paint().ok();
                        cr.restore().ok();
                    }
                }
                crop.draw(cr, f64::from(w), f64::from(h));
            });
        }

        struct HostBridge {
            state: Arc<Mutex<VideoEditorState>>,
            timeline_ref: RefCell<Option<Rc<TimelineView>>>,
            preview_ref: RefCell<Rc<PreviewEngine>>,
            crop: Rc<CropView>,
            ctx: Arc<AppContext>,
            size_lbl: gtk4::Label,
            time_lbl: gtk4::Label,
        }

        impl HostBridge {
            fn request_frame(&self) {
                let st = lock_state(&self.state);
                let t = st.playhead;
                let placements = st.placements();
                // A GIF is a single picture track without timeline clips.
                let context = if st.is_gif {
                    Some((TimelineClip::primary(st.duration), t))
                } else {
                    st.source_context_at(t)
                };
                let Some((clip, src_t)) = context else {
                    return;
                };
                let mapped_paths = build_mapped_paths(
                    &st.zoom_segments,
                    |id| st.auto_focus_source_path(id).to_vec(),
                    &placements,
                );
                // While the crop tool is open the preview shows the whole, unzoomed picture.
                let cropping = self.crop.is_active();
                let zoom = Arc::new(if cropping {
                    ZoomContext::default()
                } else {
                    ZoomContext {
                        segments: st.framed_zoom_segments(),
                        mapped_paths,
                        transition: st.zoom_transition_duration,
                        motion_blur: st.motion_blur_settings,
                    }
                });
                let seq_map = st.sequence_map();
                let time_mapping =
                    snapshotty_video::VideoEditorSourceTimeMapping::new(seq_map, &placements);
                let cursor = st.recording_metadata.as_ref().and_then(|meta| {
                    CursorLayer::from_metadata(
                        meta,
                        st.cursor_settings.clone(),
                        time_mapping.clone(),
                        st.motion_blur_settings,
                        st.snapshotty_paths.as_ref(),
                    )
                    .ok()
                    .map(Arc::new)
                });
                let camera_overlay = st.camera_source_path.clone().and_then(|cam_path| {
                    st.recording_metadata
                        .as_ref()
                        .and_then(|m| m.camera_source.as_ref())
                        .map(|cam_src| {
                            Arc::new(CameraOverlay {
                                layer: CameraLayer::new(
                                    st.camera_settings.clone(),
                                    cam_src.clone(),
                                    time_mapping.clone(),
                                ),
                                path: cam_path,
                            })
                        })
                });
                let caption = st
                    .captions
                    .segments
                    .iter()
                    .find(|c| src_t >= c.start_source && src_t <= c.end_source)
                    .map(|c| (c.text.clone(), st.captions.settings.clone()));
                let clip_path = clip
                    .path()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| st.editing_source_path.clone());
                let job = FrameJob {
                    seq: self.preview_ref.borrow().next_seq(),
                    timeline_time: t,
                    path: clip_path,
                    source_time: src_t,
                    is_primary: clip.is_primary(),
                    camera_state: if cropping {
                        VideoEditorCameraState::IDENTITY
                    } else {
                        st.camera_state_at(t)
                    },
                    zoom,
                    crop: st.crop().filter(|_| !cropping),
                    // GIF export has no canvas background, so the preview must not promise one.
                    canvas: (!cropping && !st.is_gif).then(|| st.canvas_effects.clone()),
                    cursor,
                    camera_overlay: camera_overlay.filter(|_| !cropping),
                    caption: caption.filter(|_| !cropping),
                    frame_duration: 1.0 / st.output_frame_rate(),
                };
                // The clock shows the exported video's time (trims removed, speed applied).
                self.time_lbl.set_text(&format!(
                    "{} / {}",
                    format_time(st.output_time_at(t), true),
                    format_time(st.output_duration(), true)
                ));
                self.size_lbl.set_text(&format!(
                    "Est: {}",
                    format_bytes(st.estimated_output_file_size())
                ));
                drop(st);
                self.preview_ref.borrow().submit(job);
            }
        }

        impl HostBridge {
            /// Seeks on the exported-video clock (clamped to the output length).
            fn timeline_seek_output(&self, output_time: f64) {
                let t = {
                    let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let end = (g.output_duration() - 1e-3).max(0.0);
                    g.timeline_time_at_output(output_time.clamp(0.0, end))
                };
                self.timeline_seek(t);
            }
        }

        impl TimelineHost for HostBridge {
            fn timeline_state(&self) -> Arc<Mutex<VideoEditorState>> {
                self.state.clone()
            }
            fn timeline_seek(&self, time: f64) {
                if let Ok(mut g) = self.state.lock() {
                    g.seek(time);
                }
                self.request_frame();
                if let Some(tl) = self.timeline_ref.borrow().as_ref() {
                    tl.queue_redraw();
                    tl.refresh_labels();
                }
            }
            fn timeline_edited(&self) {
                self.request_frame();
                if let Some(tl) = self.timeline_ref.borrow().as_ref() {
                    tl.queue_redraw();
                    tl.refresh_labels();
                }
            }
            fn timeline_selection_changed(&self) {
                if let Some(tl) = self.timeline_ref.borrow().as_ref() {
                    tl.queue_redraw();
                }
            }
            fn timeline_flush_undo(&self) {
                if let Ok(mut g) = self.state.lock()
                    && g.is_undo_group_open()
                {
                    let _ = g.end_undo_group();
                }
            }
            fn timeline_toggle_crop(&self) {
                self.crop.toggle();
            }
            fn timeline_add_clip(&self) {
                let s = self.state.clone();
                let ctx = self.ctx.clone();
                let dlg = gtk4::FileDialog::builder()
                    .title("Insert Video Clip")
                    .build();
                let tl_c = self.timeline_ref.borrow().clone();
                dlg.open(
                    gtk4::Window::NONE,
                    gtk4::gio::Cancellable::NONE,
                    move |res| {
                        if let Ok(file) = res
                            && let Some(p) = file.path()
                        {
                            if let Ok(mut g) = s.lock()
                                && let Err(e) = g.insert_clip(&p, None)
                            {
                                ctx.dispatch(AppAction::ShowToast {
                                    title: "Cannot insert clip".into(),
                                    body: Some(e.to_string()),
                                    is_error: true,
                                });
                            }
                            if let Some(tl) = tl_c.as_ref() {
                                tl.notify_edited();
                            }
                        }
                    },
                );
            }
            fn timeline_toast(&self, message: &str, is_error: bool) {
                self.ctx.dispatch(AppAction::ShowToast {
                    title: message.to_string(),
                    body: None,
                    is_error,
                });
            }
        }

        let time_lbl = gtk4::Label::new(Some("0:00.0 / 0:00"));
        time_lbl.add_css_class("snapshotty-muted");
        let size_lbl = gtk4::Label::new(Some("Est: —"));
        size_lbl.add_css_class("snapshotty-muted");

        let bridge = Rc::new(HostBridge {
            state: state.clone(),
            timeline_ref: RefCell::new(None),
            preview_ref: RefCell::new(preview.clone()),
            crop: crop.clone(),
            ctx: self.ctx.clone(),
            size_lbl: size_lbl.clone(),
            time_lbl: time_lbl.clone(),
        });
        let bridge_weak: Weak<dyn TimelineHost> = Rc::downgrade(&bridge) as Weak<dyn TimelineHost>;
        let timeline = Rc::new(TimelineView::new(bridge_weak, state.clone()));
        *bridge.timeline_ref.borrow_mut() = Some(timeline.clone());
        {
            let b = Rc::downgrade(&bridge);
            crop.set_on_changed(Rc::new(move || {
                let Some(b) = b.upgrade() else { return };
                if let Some(tl) = b.timeline_ref.borrow().as_ref() {
                    tl.set_crop_active(b.crop.is_active());
                }
                b.timeline_edited();
            }));
        }

        // Header toolbar: transport, history, output.
        let top_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        top_bar.set_margin_top(6);
        top_bar.set_margin_bottom(6);
        top_bar.set_margin_start(10);
        top_bar.set_margin_end(10);

        let icon_btn = |icon: &str, tip: &str| {
            let b = gtk4::Button::from_icon_name(icon);
            b.set_tooltip_text(Some(tip));
            b.set_focus_on_click(false);
            b
        };
        let start_btn = icon_btn("media-skip-backward-symbolic", "Go to start (Home)");
        let back_btn = icon_btn(
            "go-previous-symbolic",
            "Previous frame (←, Shift+← jumps 1 s)",
        );
        let play_btn = icon_btn("media-playback-start-symbolic", "Play / Pause (Space)");
        play_btn.add_css_class("suggested-action");
        let fwd_btn = icon_btn("go-next-symbolic", "Next frame (→, Shift+→ jumps 1 s)");
        let end_btn = icon_btn("media-skip-forward-symbolic", "Go to end (End)");
        let undo_btn = icon_btn("edit-undo-symbolic", "Undo (Ctrl+Z)");
        let redo_btn = icon_btn("edit-redo-symbolic", "Redo (Ctrl+Shift+Z)");
        let save_btn = gtk4::Button::with_label("Save");
        save_btn.set_tooltip_text(Some(
            "Replace the original file with the edited video (Ctrl+S). \
             Your edits stay re-editable.",
        ));
        save_btn.set_focus_on_click(false);
        let export_btn = gtk4::Button::with_label("Export Copy");
        export_btn.set_tooltip_text(Some(
            "Save the edited video as a new file and keep the original (Ctrl+E)",
        ));
        export_btn.add_css_class("suggested-action");
        export_btn.set_focus_on_click(false);

        for b in [&start_btn, &back_btn, &play_btn, &fwd_btn, &end_btn] {
            top_bar.append(b);
        }
        top_bar.append(&time_lbl);
        let sep = gtk4::Separator::new(gtk4::Orientation::Vertical);
        sep.set_margin_start(6);
        sep.set_margin_end(6);
        top_bar.append(&sep);
        top_bar.append(&undo_btn);
        top_bar.append(&redo_btn);
        let sp = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        sp.set_hexpand(true);
        top_bar.append(&sp);
        top_bar.append(&size_lbl);
        top_bar.append(&save_btn);
        top_bar.append(&export_btn);

        // One place that starts/stops playback so the button, the clock and the audio always agree.
        let set_playing: Rc<dyn Fn(bool)> = {
            let p_c = playing.clone();
            let lt = last_tick.clone();
            let au = audio.clone();
            let pb = play_btn.clone();
            let s = state.clone();
            let b = bridge.clone();
            Rc::new(move |next: bool| {
                if next {
                    // Pressing Play at the very end starts over.
                    let restart = {
                        let g = s.lock().unwrap_or_else(|e| e.into_inner());
                        g.output_duration() - g.output_time_at(g.playhead) < 0.05
                    };
                    if restart {
                        b.timeline_seek_output(0.0);
                    }
                }
                p_c.set(next);
                *lt.borrow_mut() = Instant::now();
                pb.set_icon_name(if next {
                    "media-playback-pause-symbolic"
                } else {
                    "media-playback-start-symbolic"
                });
                if !next && let Some(a) = au.borrow_mut().as_mut() {
                    a.pause();
                }
            })
        };
        let toggle_play: Rc<dyn Fn()> = {
            let p_c = playing.clone();
            let sp = set_playing.clone();
            Rc::new(move || sp(!p_c.get()))
        };
        {
            let tp = toggle_play.clone();
            play_btn.connect_clicked(move |_| tp());
        }
        // Frame / second stepping on the output clock (skips trimmed footage).
        let step: Rc<dyn Fn(f64)> = {
            let b = bridge.clone();
            let s = state.clone();
            let sp = set_playing.clone();
            Rc::new(move |frames_or_secs: f64| {
                sp(false);
                let target = {
                    let g = s.lock().unwrap_or_else(|e| e.into_inner());
                    g.output_time_at(g.playhead) + frames_or_secs
                };
                b.timeline_seek_output(target);
            })
        };
        let frame_len = {
            let g = state.lock().unwrap_or_else(|e| e.into_inner());
            1.0 / g.output_frame_rate()
        };
        {
            let st = step.clone();
            back_btn.connect_clicked(move |_| st(-frame_len));
        }
        {
            let st = step.clone();
            fwd_btn.connect_clicked(move |_| st(frame_len));
        }
        {
            let b = bridge.clone();
            let sp = set_playing.clone();
            start_btn.connect_clicked(move |_| {
                sp(false);
                b.timeline_seek_output(0.0);
            });
        }
        {
            let b = bridge.clone();
            let sp = set_playing.clone();
            end_btn.connect_clicked(move |_| {
                sp(false);
                b.timeline_seek_output(f64::MAX);
            });
        }
        {
            let s = state.clone();
            let b = bridge.clone();
            undo_btn.connect_clicked(move |_| {
                if let Ok(mut g) = s.lock() {
                    let _ = g.undo();
                }
                b.timeline_edited();
            });
        }
        {
            let s = state.clone();
            let b = bridge.clone();
            redo_btn.connect_clicked(move |_| {
                if let Ok(mut g) = s.lock() {
                    let _ = g.redo();
                }
                b.timeline_edited();
            });
        }
        // While Save / Export runs the editing UI is locked and a progress bar is shown. The work
        // happens on a copy of the editor state, so the UI thread never waits for it.
        let busy = Rc::new(Cell::new(false));
        let busy_flag = busy.clone();
        let busy_for_key = busy.clone();
        let busy_for_pump = busy.clone();
        let progress = Arc::new(AtomicU32::new(0));
        let progress_bar = gtk4::ProgressBar::new();
        progress_bar.set_size_request(140, -1);
        progress_bar.set_valign(gtk4::Align::Center);
        progress_bar.set_visible(false);
        top_bar.insert_child_after(&progress_bar, Some(&size_lbl));
        let bar_for_pump = progress_bar.clone();
        let busy_targets: Rc<RefCell<Vec<gtk4::Widget>>> = Rc::new(RefCell::new(vec![
            undo_btn.clone().upcast(),
            redo_btn.clone().upcast(),
            timeline.widget.clone().upcast(),
        ]));
        let progress_for_pump = progress.clone();
        let set_busy: Rc<dyn Fn(bool)> = {
            let busy = busy.clone();
            let progress = progress.clone();
            let bar = progress_bar.clone();
            let targets = busy_targets.clone();
            let save = save_btn.clone();
            let export = export_btn.clone();
            Rc::new(move |on: bool| {
                busy.set(on);
                progress.store(0, Ordering::Relaxed);
                bar.set_fraction(0.0);
                bar.set_visible(on);
                save.set_sensitive(!on);
                export.set_sensitive(!on);
                for w in targets.borrow().iter() {
                    w.set_sensitive(!on);
                }
            })
        };
        {
            let s = state.clone();
            let ctx = self.ctx.clone();
            let set_busy = set_busy.clone();
            let progress = progress.clone();
            let crop = crop.clone();
            save_btn.connect_clicked(move |_| {
                if busy.get() {
                    return;
                }
                // What is framed on screen is what gets saved.
                crop.apply();
                set_busy(true);
                let snapshot = lock_state(&s).clone();
                let store = ctx.video_sessions.clone();
                let ctx_d = ctx.clone();
                let s_done = s.clone();
                let set_busy_done = set_busy.clone();
                let progress_bg = progress.clone();
                run_blocking(
                    move || -> anyhow::Result<PathBuf> {
                        let mut snap = snapshot;
                        let report = move |p: f64| {
                            progress_bg
                                .store((p.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
                        };
                        VideoEditorExporter::save_in_place_with_session(
                            &mut snap,
                            &store,
                            Some(&report),
                        )?;
                        Ok(snap.editing_source_path.clone())
                    },
                    move |res| {
                        set_busy_done(false);
                        match res {
                            Ok(new_source) => {
                                // The editing UI was locked, so the live state still equals what was saved.
                                {
                                    let mut g = lock_state(&s_done);
                                    g.editing_source_path = new_source;
                                    g.mark_as_saved();
                                }
                                if let Some(id) = qa_id {
                                    let path = lock_state(&s_done).editing_source_path.clone();
                                    ctx_d.dispatch(AppAction::QuickAccessRefresh { id, path });
                                }
                                ctx_d.dispatch(AppAction::ShowToast {
                                    title: "Saved video in place".into(),
                                    body: None,
                                    is_error: false,
                                });
                            }
                            Err(e) => ctx_d.dispatch(AppAction::ShowToast {
                                title: "Save failed".into(),
                                body: Some(e.to_string()),
                                is_error: true,
                            }),
                        }
                    },
                );
            });
        }
        {
            let s = state.clone();
            let ctx = self.ctx.clone();
            let busy_c = busy_flag.clone();
            let set_busy = set_busy.clone();
            let progress = progress.clone();
            let crop = crop.clone();
            export_btn.connect_clicked(move |_| {
                if busy_c.get() {
                    return;
                }
                crop.apply();
                set_busy(true);
                let snapshot = lock_state(&s).clone();
                let set_busy_done = set_busy.clone();
                let ctx_d = ctx.clone();
                let paths = ctx.paths.clone();
                let prefs = ctx.prefs();
                let progress_bg = progress.clone();
                run_blocking(
                    move || -> anyhow::Result<PathBuf> {
                        let g = snapshot;
                        let dir = paths.export_dir_for(&prefs.general.export_location, true);
                        SnapshottyPaths::ensure_dir(&dir)?;
                        let ext = if g.is_gif { "gif" } else { "mp4" };
                        let naming = CaptureNamingContext {
                            kind: Some(if g.is_gif {
                                CaptureKind::Gif
                            } else {
                                CaptureKind::Recording
                            }),
                            app_name: None,
                            window_title: None,
                            timestamp: None,
                        };
                        let stem = CaptureOutputNaming::render_relative_stem(
                            &prefs.capture.recording_template,
                            &naming,
                        );
                        let out = CaptureOutputNaming::make_unique_file_path(&dir, &stem, ext);
                        let report = move |p: f64| {
                            progress_bg
                                .store((p.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
                        };
                        VideoEditorExporter::export(&g, &out, Some(&report))?;
                        Ok(out)
                    },
                    move |res| {
                        set_busy_done(false);
                        match res {
                            Ok(out) => {
                                let _ = fs::metadata(&out);
                                let _ = ctx_d.record_history(
                                    &out,
                                    CaptureHistoryType::Video,
                                    None,
                                    None,
                                    None,
                                );
                                ctx_d.dispatch(AppAction::ShowToast {
                                    title: "Exported video".into(),
                                    body: out
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .map(str::to_string),
                                    is_error: false,
                                });
                            }
                            Err(e) => ctx_d.dispatch(AppAction::ShowToast {
                                title: "Export failed".into(),
                                body: Some(e.to_string()),
                                is_error: true,
                            }),
                        }
                    },
                );
            });
        }

        let on_edit: Rc<dyn Fn()> = {
            let b = bridge.clone();
            Rc::new(move || b.timeline_edited())
        };
        let on_toast = {
            let ctx = self.ctx.clone();
            Rc::new(move |msg: &str, err: bool| {
                ctx.dispatch(AppAction::ShowToast {
                    title: msg.to_string(),
                    body: None,
                    is_error: err,
                });
            })
        };
        let inspector = build_ai_inspector(state.clone(), on_edit, on_toast);
        busy_targets.borrow_mut().push(inspector.clone().upcast());

        let main_h = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        main_h.set_vexpand(true);
        main_h.append(&preview_area);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&top_bar);
        root.append(&main_h);
        root.append(&crop.bar);
        root.append(&timeline.widget);
        // "Studio panel position" in Settings: beside the preview, or docked under the timeline.
        if self.ctx.prefs().recording.video_editor_ai_layout == VideoEditorAiLayout::Dock {
            inspector.set_hexpand(true);
            inspector.set_min_content_height(220);
            inspector.set_max_content_height(280);
            inspector.set_propagate_natural_height(true);
            root.append(&inspector);
        } else {
            main_h.append(&inspector);
        }
        win.set_child(Some(&root));

        // 30fps preview & playback pump
        let pump_alive = Rc::new(Cell::new(true));
        {
            let pa_alive = pump_alive.clone();
            let mgr_weak = self.self_weak.borrow().clone();
            let k = key.clone();
            let au = audio.clone();
            let ctx_close = self.ctx.clone();
            win.connect_close_request(move |_| {
                if let Some(id) = quick_access_id {
                    ctx_close.dispatch(AppAction::QuickAccessEditing { id, editing: false });
                }
                pa_alive.set(false);
                if let Some(a) = au.borrow_mut().as_mut() {
                    a.pause();
                }
                if let Some(m) = mgr_weak.as_ref().and_then(|w| w.upgrade()) {
                    m.windows.borrow_mut().remove(&k);
                }
                glib::Propagation::Proceed
            });
        }

        // Editing shortcuts. Capture phase so a focused button never swallows Space; skipped while
        // typing in a text field (caption editing, search, …).
        let key_ctl = gtk4::EventControllerKey::new();
        key_ctl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let win_c = win.clone();
            let tp = toggle_play.clone();
            let st = step.clone();
            let tl = timeline.clone();
            let b = bridge.clone();
            let sp = set_playing.clone();
            let undo = undo_btn.clone();
            let redo = redo_btn.clone();
            let save = save_btn.clone();
            let export = export_btn.clone();
            let busy_k = busy_for_key.clone();
            let crop_k = crop.clone();
            key_ctl.connect_key_pressed(move |_, key, _, mods| {
                // No editing shortcuts while Save / Export is running.
                if busy_k.get() {
                    return glib::Propagation::Stop;
                }
                if let Some(focus) = gtk4::prelude::GtkWindowExt::focus(&win_c)
                    && (focus.is::<gtk4::Text>() || focus.is::<gtk4::TextView>())
                {
                    return glib::Propagation::Proceed;
                }
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                let key = key.to_lower();
                let handled = match key {
                    gdk::Key::space if !ctrl => {
                        tp();
                        true
                    }
                    gdk::Key::z if ctrl && shift => {
                        redo.emit_clicked();
                        true
                    }
                    gdk::Key::z if ctrl => {
                        undo.emit_clicked();
                        true
                    }
                    gdk::Key::y if ctrl => {
                        redo.emit_clicked();
                        true
                    }
                    gdk::Key::s if ctrl => {
                        save.emit_clicked();
                        true
                    }
                    gdk::Key::e if ctrl => {
                        export.emit_clicked();
                        true
                    }
                    _ if ctrl => false,
                    gdk::Key::s => {
                        sp(false);
                        tl.split();
                        true
                    }
                    gdk::Key::i | gdk::Key::bracketleft => {
                        sp(false);
                        tl.trim_in();
                        true
                    }
                    gdk::Key::o | gdk::Key::bracketright => {
                        sp(false);
                        tl.trim_out();
                        true
                    }
                    gdk::Key::x => {
                        sp(false);
                        tl.cut_range();
                        true
                    }
                    gdk::Key::Delete | gdk::Key::BackSpace | gdk::Key::KP_Delete => {
                        sp(false);
                        tl.delete_selection();
                        true
                    }
                    gdk::Key::plus | gdk::Key::KP_Add => {
                        sp(false);
                        tl.request_add_clip();
                        true
                    }
                    gdk::Key::Left => {
                        st(if shift { -1.0 } else { -frame_len });
                        true
                    }
                    gdk::Key::Right => {
                        st(if shift { 1.0 } else { frame_len });
                        true
                    }
                    gdk::Key::Home => {
                        sp(false);
                        b.timeline_seek_output(0.0);
                        true
                    }
                    gdk::Key::End => {
                        sp(false);
                        b.timeline_seek_output(f64::MAX);
                        true
                    }
                    gdk::Key::c => {
                        crop_k.toggle();
                        true
                    }
                    gdk::Key::Return | gdk::Key::KP_Enter => crop_k.apply(),
                    gdk::Key::Escape => crop_k.cancel() || tl.clear_range(),
                    _ => false,
                };
                if handled {
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        win.add_controller(key_ctl);

        // Playback pump: advances the *output* clock so trimmed-out footage and gaps are skipped and
        // speed segments play at their rate; stops at the end.
        {
            let prev = preview.clone();
            let area = preview_area.clone();
            let p_c = playing.clone();
            let lt = last_tick.clone();
            let s = state.clone();
            let b = bridge.clone();
            let tl = timeline.clone();
            let au = audio.clone();
            let alive = pump_alive.clone();
            let sp = set_playing.clone();
            let busy_p = busy_for_pump.clone();
            let progress_p = progress_for_pump.clone();
            let bar_p = bar_for_pump.clone();
            glib::timeout_add_local(Duration::from_millis(33), move || {
                if !alive.get() {
                    return glib::ControlFlow::Break;
                }
                if busy_p.get() {
                    bar_p.set_fraction(f64::from(progress_p.load(Ordering::Relaxed)) / 1000.0);
                }
                if prev.poll() {
                    area.queue_draw();
                }
                if p_c.get() {
                    let now = Instant::now();
                    let dt = now.duration_since(*lt.borrow()).as_secs_f64().min(0.1);
                    *lt.borrow_mut() = now;
                    let (finished, muted, vol, audio_src, rate) = {
                        let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
                        let end = g.output_duration();
                        let out = g.output_time_at(g.playhead) + dt;
                        let finished = out >= end - 1e-3;
                        let t = g.timeline_time_at_output(out.min((end - 1e-3).max(0.0)));
                        g.seek(t);
                        let t = g.playhead;
                        // Only the main recording has a preview audio track.
                        let audio_src = g
                            .source_context_at(t)
                            .filter(|(clip, _)| clip.is_primary())
                            .map(|(_, src)| src);
                        let rate = g.playback_rate_at(t);
                        (
                            finished,
                            g.is_muted,
                            g.export_settings.audio_volume,
                            audio_src,
                            rate,
                        )
                    };
                    if finished {
                        sp(false);
                    } else if let Some(a) = au.borrow_mut().as_mut() {
                        a.sync(audio_src, rate, if muted { 0.0 } else { vol });
                    }
                    b.request_frame();
                    tl.follow_playhead();
                }
                glib::ControlFlow::Continue
            });
        }

        bridge.request_frame();
        self.windows.borrow_mut().insert(key, win.clone());
        win.present();
    }
}
