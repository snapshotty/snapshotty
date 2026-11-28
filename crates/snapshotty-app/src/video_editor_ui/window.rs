//! Video & GIF Editor Window Manager: playback loop, GStreamer preview/audio sync,
//! non-destructive multi-clip timeline, Studio Zoom/Cursor/Camera/Captions composer, and Export.

use super::ai_panel::build_ai_inspector;
use super::player::{
    AudioPreview, CameraOverlay, FrameJob, PreviewEngine, ZoomContext, build_mapped_paths,
};
use super::timeline_view::{TimelineHost, TimelineView, format_bytes, format_time};
use crate::overlays::common::run_blocking;
use crate::state::{AppAction, AppContext};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_core::{CaptureKind, CaptureNamingContext, CaptureOutputNaming, SnapshottyPaths};
use snapshotty_db::CaptureHistoryType;
use snapshotty_video::{CameraLayer, CursorLayer, VideoEditorExporter, VideoEditorState};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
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

    pub fn open_file(self: &Rc<Self>, path: Option<PathBuf>, _quick_access_id: Option<Uuid>) {
        if let Some(p) = path {
            let key = p.to_string_lossy().into_owned();
            if let Some(existing) = self.windows.borrow().get(&key) {
                existing.present();
                return;
            }
            self.launch_editor(p);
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
                        this.launch_editor(p);
                    }
                },
            );
        }
    }

    fn launch_editor(self: &Rc<Self>, path: PathBuf) {
        let ed_state = match VideoEditorState::open(&path, Some(&self.ctx.paths)) {
            Ok(s) => s,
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

        let state = Arc::new(Mutex::new(ed_state));
        let preview = Rc::new(PreviewEngine::new());
        let audio = Rc::new(RefCell::new(AudioPreview::new(&path)));
        let playing = Rc::new(Cell::new(false));
        let last_tick = Rc::new(RefCell::new(Instant::now()));

        let preview_area = gtk4::DrawingArea::new();
        preview_area.set_hexpand(true);
        preview_area.set_vexpand(true);
        preview_area.set_content_height(380);
        {
            let prev = preview.clone();
            preview_area.set_draw_func(move |_, cr, w, h| {
                cr.set_source_rgba(0.07, 0.08, 0.11, 1.0);
                cr.paint().ok();
                if let Some(surface) = prev.surface() {
                    let (sw, sh) = prev.frame_size();
                    if sw > 0 && sh > 0 {
                        let scale =
                            (f64::from(w) / f64::from(sw)).min(f64::from(h) / f64::from(sh));
                        let dw = f64::from(sw) * scale;
                        let dh = f64::from(sh) * scale;
                        let dx = (f64::from(w) - dw) * 0.5;
                        let dy = (f64::from(h) - dh) * 0.5;
                        cr.save().ok();
                        cr.translate(dx, dy);
                        cr.scale(scale, scale);
                        let _ = cr.set_source_surface(&surface, 0.0, 0.0);
                        cr.paint().ok();
                        cr.restore().ok();
                    }
                }
            });
        }

        struct HostBridge {
            state: Arc<Mutex<VideoEditorState>>,
            timeline_ref: RefCell<Option<Rc<TimelineView>>>,
            preview_ref: RefCell<Rc<PreviewEngine>>,
            ctx: Arc<AppContext>,
            size_lbl: gtk4::Label,
            time_lbl: gtk4::Label,
        }

        impl HostBridge {
            fn request_frame(&self) {
                let st = self.state.lock().unwrap();
                let t = st.playhead;
                let placements = st.placements();
                let Some((clip, src_t)) = st.source_context_at(t) else {
                    return;
                };
                let mapped_paths = build_mapped_paths(
                    &st.zoom_segments,
                    |id| st.auto_focus_source_path(id).to_vec(),
                    &placements,
                );
                let zoom = Arc::new(ZoomContext {
                    segments: st.zoom_segments.clone(),
                    mapped_paths,
                    transition: st.zoom_transition_duration,
                    motion_blur: st.motion_blur_settings,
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
                    camera_state: st.camera_state_at(t),
                    zoom,
                    canvas: Some(st.canvas_effects.clone()),
                    cursor,
                    camera_overlay,
                    caption,
                    frame_duration: 1.0 / st.frame_rate.max(24.0),
                };
                self.time_lbl.set_text(&format!(
                    "{} / {}",
                    format_time(t, true),
                    format_time(st.output_duration(), false)
                ));
                self.size_lbl.set_text(&format!(
                    "Est: {}",
                    format_bytes(st.estimated_output_file_size())
                ));
                drop(st);
                self.preview_ref.borrow().submit(job);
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
                                tl.queue_redraw();
                                tl.refresh_labels();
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
            ctx: self.ctx.clone(),
            size_lbl: size_lbl.clone(),
            time_lbl: time_lbl.clone(),
        });
        let bridge_weak: Weak<dyn TimelineHost> = Rc::downgrade(&bridge) as Weak<dyn TimelineHost>;
        let timeline = Rc::new(TimelineView::new(bridge_weak, state.clone()));
        *bridge.timeline_ref.borrow_mut() = Some(timeline.clone());

        // Header toolbar
        let top_bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        top_bar.set_margin_top(6);
        top_bar.set_margin_bottom(6);
        top_bar.set_margin_start(10);
        top_bar.set_margin_end(10);

        let play_btn = gtk4::Button::with_label("Play");
        let split_btn = gtk4::Button::with_label("Split");
        let zoom_btn = gtk4::Button::with_label("+ Zoom");
        let speed_btn = gtk4::Button::with_label("+ Speed");
        let undo_btn = gtk4::Button::with_label("Undo");
        let redo_btn = gtk4::Button::with_label("Redo");
        let save_btn = gtk4::Button::with_label("Save");
        let export_btn = gtk4::Button::with_label("Export Copy");
        export_btn.add_css_class("suggested-action");

        top_bar.append(&play_btn);
        top_bar.append(&time_lbl);
        top_bar.append(&split_btn);
        top_bar.append(&zoom_btn);
        top_bar.append(&speed_btn);
        top_bar.append(&undo_btn);
        top_bar.append(&redo_btn);
        let sp = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        sp.set_hexpand(true);
        top_bar.append(&sp);
        top_bar.append(&size_lbl);
        top_bar.append(&save_btn);
        top_bar.append(&export_btn);

        {
            let p_c = playing.clone();
            let lt = last_tick.clone();
            let au = audio.clone();
            play_btn.connect_clicked(move |b| {
                let next = !p_c.get();
                p_c.set(next);
                *lt.borrow_mut() = Instant::now();
                b.set_label(if next { "Pause" } else { "Play" });
                if !next && let Some(a) = au.borrow_mut().as_mut() {
                    a.pause();
                }
            });
        }
        {
            let tl = timeline.clone();
            split_btn.connect_clicked(move |_| tl.split());
        }
        {
            let tl = timeline.clone();
            zoom_btn.connect_clicked(move |_| tl.add_zoom());
        }
        {
            let tl = timeline.clone();
            speed_btn.connect_clicked(move |_| tl.add_speed());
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
        {
            let s = state.clone();
            let ctx = self.ctx.clone();
            save_btn.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                let btn_c = btn.clone();
                let s_bg = s.clone();
                let store = ctx.video_sessions.clone();
                let ctx_d = ctx.clone();
                run_blocking(
                    move || -> anyhow::Result<()> {
                        let mut g = s_bg.lock().map_err(|_| anyhow::anyhow!("state locked"))?;
                        VideoEditorExporter::save_in_place_with_session(&mut g, &store, None)
                    },
                    move |res| {
                        btn_c.set_sensitive(true);
                        match res {
                            Ok(()) => ctx_d.dispatch(AppAction::ShowToast {
                                title: "Saved video in place".into(),
                                body: None,
                                is_error: false,
                            }),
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
            export_btn.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                let btn_c = btn.clone();
                let s_bg = s.clone();
                let ctx_d = ctx.clone();
                let paths = ctx.paths.clone();
                let prefs = ctx.prefs();
                run_blocking(
                    move || -> anyhow::Result<PathBuf> {
                        let g = s_bg.lock().map_err(|_| anyhow::anyhow!("state locked"))?;
                        let dir = if prefs.general.export_location.trim().is_empty() {
                            paths.default_recording_export_dir()
                        } else {
                            PathBuf::from(prefs.general.export_location.trim())
                        };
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
                        VideoEditorExporter::export(&g, &out, None)?;
                        Ok(out)
                    },
                    move |res| {
                        btn_c.set_sensitive(true);
                        match res {
                            Ok(out) => {
                                let _ = fs::metadata(&out);
                                let _ = ctx_d.history_store.add_capture(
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

        let main_h = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        main_h.set_vexpand(true);
        main_h.append(&preview_area);
        main_h.append(&inspector);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.append(&top_bar);
        root.append(&main_h);
        root.append(&timeline.widget);
        win.set_child(Some(&root));

        // 30fps preview & playback pump
        let pump_alive = Rc::new(Cell::new(true));
        {
            let pa_alive = pump_alive.clone();
            let mgr_weak = self.self_weak.borrow().clone();
            let k = key.clone();
            let au = audio.clone();
            win.connect_close_request(move |_| {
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

        let key_ctl = gtk4::EventControllerKey::new();
        {
            let p_c = playing.clone();
            let lt = last_tick.clone();
            let pb = play_btn.clone();
            key_ctl.connect_key_pressed(move |_, k, _, _| {
                if k == gdk::Key::space {
                    let next = !p_c.get();
                    p_c.set(next);
                    *lt.borrow_mut() = Instant::now();
                    pb.set_label(if next { "Pause" } else { "Play" });
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        win.add_controller(key_ctl);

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
            glib::timeout_add_local(Duration::from_millis(33), move || {
                if !alive.get() {
                    return glib::ControlFlow::Break;
                }
                if prev.poll() {
                    area.queue_draw();
                }
                if p_c.get() {
                    let now = Instant::now();
                    let dt = now.duration_since(*lt.borrow()).as_secs_f64().min(0.1);
                    *lt.borrow_mut() = now;
                    let (new_t, muted, vol, src_t) = {
                        let mut g = s.lock().unwrap();
                        let max_t = g.timeline_duration().max(0.1);
                        let mut nt = g.playhead + dt;
                        if nt >= max_t {
                            nt = 0.0;
                        }
                        g.seek(nt);
                        let st = g.source_context_at(nt).map(|(_, st)| st);
                        (nt, g.is_muted, g.export_settings.audio_volume, st)
                    };
                    if let Some(a) = au.borrow_mut().as_mut() {
                        a.sync(src_t, 1.0, if muted { 0.0 } else { vol });
                    }
                    let _ = new_t;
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
