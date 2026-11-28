//! Annotation Studio Window & Multi-Window Manager.

use super::canvas_view::{ChangeKind, EditorCore, decode_image_file};
use super::sidebars::{build_left_sidebar, build_right_sidebar};
use crate::backend::SystemClipboard;
use crate::history::upload_file_with_configured_provider;
use crate::overlays::common::run_blocking;
use crate::quick_access::QuickAccessPinManager;
use crate::state::{AppAction, AppContext};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use image::DynamicImage;
use snapshotty_annotate::{AnnotateState, AnnotationSessionData};
use snapshotty_config::{AnnotationToolType, ImageFormatOption};
use snapshotty_core::{
    CaptureKind, CaptureNamingContext, CaptureOutputNaming, Size, SnapshottyPaths,
};
use snapshotty_db::CaptureHistoryType;
use snapshotty_media::{ForegroundCutoutService, ImageEncoder};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

pub struct AnnotateWindowManager {
    app: gtk4::Application,
    ctx: Arc<AppContext>,
    pin_manager: Rc<QuickAccessPinManager>,
    windows: RefCell<HashMap<String, gtk4::Window>>,
    self_weak: RefCell<Option<std::rc::Weak<Self>>>,
}

impl AnnotateWindowManager {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        pin_manager: Rc<QuickAccessPinManager>,
    ) -> Rc<Self> {
        let mgr = Rc::new(Self {
            app: app.clone(),
            ctx,
            pin_manager,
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
            self.launch_editor(p, Vec::new(), quick_access_id);
        } else {
            let dialog = gtk4::FileDialog::builder()
                .title("Open Image to Annotate")
                .build();
            let this = self.clone();
            dialog.open(
                gtk4::Window::NONE,
                gtk4::gio::Cancellable::NONE,
                move |res| {
                    if let Ok(file) = res
                        && let Some(p) = file.path()
                    {
                        this.launch_editor(p, Vec::new(), quick_access_id);
                    }
                },
            );
        }
    }

    pub fn open_combine(self: &Rc<Self>, files: Vec<PathBuf>) {
        let Some(first) = files.first().cloned() else {
            self.open_file(None, None);
            return;
        };
        let extra = files.into_iter().skip(1).collect();
        self.launch_editor(first, extra, None);
    }

    fn launch_editor(
        self: &Rc<Self>,
        source_path: PathBuf,
        combine_extra: Vec<PathBuf>,
        _quick_access_id: Option<Uuid>,
    ) {
        let img = match decode_image_file(&source_path) {
            Ok(i) => i,
            Err(err) => {
                self.ctx.dispatch(AppAction::ShowToast {
                    title: "Cannot open image".into(),
                    body: Some(err.to_string()),
                    is_error: true,
                });
                return;
            }
        };

        let mut state = AnnotateState::new(img);
        if let Some(saved) = self.ctx.annotation_sessions.load(&source_path) {
            state.effects = saved.canvas_effects;
            state.crop_rect = saved.crop_rect;
            state.annotations.extend(saved.annotations);
        }
        if !combine_extra.is_empty() {
            state.is_combine_mode = true;
        }

        let core = EditorCore::new(self.ctx.clone(), state, Some(source_path.clone()));
        for extra_p in &combine_extra {
            let _ = core.add_embedded_image_file(extra_p, None);
        }

        let key = source_path.to_string_lossy().into_owned();
        let file_label = source_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Annotation Studio");

        let win = gtk4::Window::builder()
            .application(&self.app)
            .title(format!("{file_label} — Snapshotty Studio"))
            .default_width(1340)
            .default_height(820)
            .build();
        win.add_css_class("snapshotty-panel");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        let toolbar = self.build_toolbar(&core, &win, &source_path);
        root.append(&toolbar);

        let body = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        body.set_vexpand(true);
        body.set_hexpand(true);

        let left = build_left_sidebar(&core);
        let center = core.widget().clone();
        center.set_hexpand(true);
        center.set_vexpand(true);
        let right = build_right_sidebar(&core);

        body.append(&left);
        body.append(&center);
        body.append(&right);
        root.append(&body);

        // Status footer
        let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        footer.set_margin_top(4);
        footer.set_margin_bottom(6);
        footer.set_margin_start(12);
        footer.set_margin_end(12);
        let size_lbl = gtk4::Label::new(Some(&core.export_size_label()));
        size_lbl.add_css_class("snapshotty-muted");
        let zoom_lbl = gtk4::Label::new(Some(&core.zoom_percent_label()));
        zoom_lbl.add_css_class("snapshotty-muted");
        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        footer.append(&size_lbl);
        footer.append(&spacer);
        footer.append(&zoom_lbl);
        root.append(&footer);

        {
            let c = core.clone();
            let s_lbl = size_lbl.clone();
            let z_lbl = zoom_lbl.clone();
            core.add_listener(move |_| {
                s_lbl.set_text(&c.export_size_label());
                z_lbl.set_text(&c.zoom_percent_label());
            });
        }

        // Keyboard shortcuts
        let key_ctl = gtk4::EventControllerKey::new();
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            let sp = source_path.to_path_buf();
            key_ctl.connect_key_pressed(move |_, key, _, mods| {
                let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
                let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
                if ctrl && key == gdk::Key::z {
                    if shift {
                        c.redo();
                    } else {
                        c.undo();
                    }
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::y {
                    c.redo();
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::s {
                    let _ = save_annotation_file(&ctx, &c, &sp, false);
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::c {
                    if c.has_selection() {
                        c.copy_selection();
                    } else if let Ok(img) = c.export_image()
                        && let Ok(saved) = save_annotation_image_to(&ctx, &img, None)
                    {
                        let _ = SystemClipboard::copy_captured_image(
                            &ctx,
                            &saved,
                            ctx.prefs().capture.clipboard_content,
                        );
                    }
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::a {
                    c.select_all();
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::v {
                    c.paste_annotations();
                    return glib::Propagation::Stop;
                }
                if (key == gdk::Key::Delete || key == gdk::Key::BackSpace)
                    && !c.is_text_editing()
                    && c.has_selection()
                {
                    c.delete_selection();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
        }
        win.add_controller(key_ctl);

        {
            let mgr_weak = self.self_weak.borrow().clone();
            let k = key.clone();
            let c = core.clone();
            let ctx = self.ctx.clone();
            let sp = source_path.to_path_buf();
            win.connect_close_request(move |_| {
                persist_session(&ctx, &c, &sp);
                if let Some(m) = mgr_weak.as_ref().and_then(|w| w.upgrade()) {
                    m.windows.borrow_mut().remove(&k);
                }
                glib::Propagation::Proceed
            });
        }

        win.set_child(Some(&root));
        self.windows.borrow_mut().insert(key, win.clone());
        win.present();
        core.zoom_fit();
    }

    fn build_toolbar(
        &self,
        core: &Rc<EditorCore>,
        win: &gtk4::Window,
        source_path: &std::path::Path,
    ) -> gtk4::Box {
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        bar.set_margin_top(6);
        bar.set_margin_bottom(6);
        bar.set_margin_start(10);
        bar.set_margin_end(10);

        let tools = [
            (AnnotationToolType::Selection, "Select"),
            (AnnotationToolType::Arrow, "Arrow"),
            (AnnotationToolType::Line, "Line"),
            (AnnotationToolType::Rectangle, "Rect"),
            (AnnotationToolType::Oval, "Oval"),
            (AnnotationToolType::Pencil, "Draw"),
            (AnnotationToolType::Text, "Text"),
            (AnnotationToolType::Counter, "Step"),
            (AnnotationToolType::Blur, "Blur"),
            (AnnotationToolType::Highlighter, "Highlight"),
            (AnnotationToolType::Spotlight, "Spot"),
            (AnnotationToolType::Magnifier, "Zoom"),
            (AnnotationToolType::Measure, "Measure"),
            (AnnotationToolType::Crop, "Crop"),
        ];

        for (tool, label) in tools {
            let b = gtk4::Button::with_label(label);
            let c = core.clone();
            b.connect_clicked(move |_| c.set_tool(tool));
            bar.append(&b);
        }

        let sep = gtk4::Separator::new(gtk4::Orientation::Vertical);
        bar.append(&sep);

        let undo_btn = gtk4::Button::with_label("Undo");
        let redo_btn = gtk4::Button::with_label("Redo");
        let cutout_btn = gtk4::Button::with_label("Cutout");
        let copy_btn = gtk4::Button::with_label("Copy");
        let pin_btn = gtk4::Button::with_label("Pin");
        let upload_btn = gtk4::Button::with_label("Upload");
        let save_btn = gtk4::Button::with_label("Save");
        save_btn.add_css_class("suggested-action");

        {
            let c = core.clone();
            undo_btn.connect_clicked(move |_| c.undo());
        }
        {
            let c = core.clone();
            redo_btn.connect_clicked(move |_| c.redo());
        }
        {
            let c = core.clone();
            cutout_btn.connect_clicked(move |_| {
                let models_dir = c.ctx.paths.models_dir();
                let src = c.lock().source_image.clone();
                let c2 = c.clone();
                run_blocking(
                    move || {
                        let dyn_img = DynamicImage::ImageRgba8(src);
                        ForegroundCutoutService::extract_foreground(&dyn_img, Some(&models_dir))
                    },
                    move |res| {
                        if let Ok(cut) = res {
                            c2.mutate(ChangeKind::Base, |st| {
                                st.original_source_image
                                    .get_or_insert_with(|| st.source_image.clone());
                                st.cutout_image = Some(cut.image.clone());
                                st.has_subject_cutout = true;
                                st.source_image = cut.image;
                                st.effects.background = snapshotty_annotate::BackgroundStyle::None;
                            });
                        }
                    },
                );
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            copy_btn.connect_clicked(move |_| {
                if let Ok(img) = c.export_image()
                    && let Ok(tmp) = save_annotation_image_to(&ctx, &img, None)
                {
                    let ok = SystemClipboard::copy_captured_image(
                        &ctx,
                        &tmp,
                        ctx.prefs().capture.clipboard_content,
                    )
                    .is_ok();
                    ctx.dispatch(AppAction::ShowToast {
                        title: if ok {
                            "Copied annotated image".into()
                        } else {
                            "Copy failed".into()
                        },
                        body: None,
                        is_error: !ok,
                    });
                }
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            let pins = self.pin_manager.clone();
            pin_btn.connect_clicked(move |_| {
                if let Ok(img) = c.export_image()
                    && let Ok(tmp) = save_annotation_image_to(&ctx, &img, None)
                {
                    let _ = pins.pin_image(&tmp);
                }
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            upload_btn.connect_clicked(move |_| {
                if let Ok(img) = c.export_image()
                    && let Ok(tmp) = save_annotation_image_to(&ctx, &img, None)
                {
                    let ctx_w = ctx.clone();
                    let ctx_d = ctx.clone();
                    run_blocking(
                        move || upload_file_with_configured_provider(&ctx_w, &tmp),
                        move |res| match res {
                            Ok(up) => ctx_d.dispatch(AppAction::ShowToast {
                                title: "Uploaded — link copied".into(),
                                body: Some(up.public_url),
                                is_error: false,
                            }),
                            Err(e) => ctx_d.dispatch(AppAction::ShowToast {
                                title: "Upload failed".into(),
                                body: Some(e.to_string()),
                                is_error: true,
                            }),
                        },
                    );
                }
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            let sp = source_path.to_path_buf();
            let w = win.clone();
            save_btn.connect_clicked(move |_| match save_annotation_file(&ctx, &c, &sp, true) {
                Ok(out) => {
                    ctx.dispatch(AppAction::ShowToast {
                        title: "Saved annotated image".into(),
                        body: out.file_name().and_then(|n| n.to_str()).map(str::to_string),
                        is_error: false,
                    });
                    w.set_title(Some(&format!(
                        "{} — Snapshotty Studio",
                        out.file_name().and_then(|n| n.to_str()).unwrap_or("Saved")
                    )));
                }
                Err(e) => {
                    ctx.dispatch(AppAction::ShowToast {
                        title: "Save failed".into(),
                        body: Some(e.to_string()),
                        is_error: true,
                    });
                }
            });
        }

        bar.append(&undo_btn);
        bar.append(&redo_btn);
        bar.append(&cutout_btn);
        bar.append(&copy_btn);
        bar.append(&pin_btn);
        bar.append(&upload_btn);
        bar.append(&save_btn);
        bar
    }
}

fn persist_session(ctx: &AppContext, core: &EditorCore, source_path: &std::path::Path) {
    let st = core.lock();
    let orig = st
        .original_source_image
        .as_ref()
        .unwrap_or(&st.source_image);
    let dyn_orig = DynamicImage::ImageRgba8(orig.clone());
    let mut bytes = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut bytes);
    if dyn_orig
        .write_to(&mut cursor, image::ImageFormat::Png)
        .is_ok()
    {
        let mut data = AnnotationSessionData::new(bytes);
        data.source_logical_size = Some(Size::new(
            st.source_logical_size.width,
            st.source_logical_size.height,
        ));
        data.canvas_effects = st.effects.clone();
        data.crop_rect = st.crop_rect;
        data.annotations = st.annotations.clone();
        let _ = ctx.annotation_sessions.persist(&data, source_path);
    }
}

fn save_annotation_image_to(
    ctx: &AppContext,
    img: &image::RgbaImage,
    explicit_dest: Option<&std::path::Path>,
) -> anyhow::Result<PathBuf> {
    let dest = match explicit_dest {
        Some(p) => p.to_path_buf(),
        None => {
            let dir = ctx.paths.captures_dir();
            SnapshottyPaths::ensure_dir(&dir)?;
            let naming = CaptureNamingContext {
                kind: Some(CaptureKind::Screenshot),
                app_name: None,
                window_title: None,
                timestamp: None,
            };
            let stem = CaptureOutputNaming::render_relative_stem(
                &ctx.prefs().capture.screenshot_template,
                &naming,
            );
            CaptureOutputNaming::make_unique_file_path(&dir, &stem, "png")
        }
    };
    let dyn_img = DynamicImage::ImageRgba8(img.clone());
    ImageEncoder::encode_to_file(&dyn_img, &dest, ImageFormatOption::Png, 0.95, 1.0, false)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(dest)
}

fn save_annotation_file(
    ctx: &AppContext,
    core: &EditorCore,
    source_path: &std::path::Path,
    to_export: bool,
) -> anyhow::Result<PathBuf> {
    let img = core.export_image()?;
    let dest = if to_export {
        let prefs = ctx.prefs();
        let dir = if prefs.general.export_location.trim().is_empty() {
            ctx.paths.default_export_dir()
        } else {
            PathBuf::from(prefs.general.export_location.trim())
        };
        SnapshottyPaths::ensure_dir(&dir)?;
        let stem = source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Annotated");
        CaptureOutputNaming::make_unique_file_path(
            &dir,
            std::path::Path::new(&format!("{stem}-annotated")),
            "png",
        )
    } else {
        source_path.to_path_buf()
    };
    let out = save_annotation_image_to(ctx, &img, Some(&dest))?;
    let _ = fs::metadata(&out);
    if let Ok(rec) = ctx.history_store.add_capture(
        &out,
        CaptureHistoryType::Screenshot,
        Some(img.width()),
        Some(img.height()),
        None,
    ) {
        let _ = ctx.thumbnails.generate_from_image(
            rec.id,
            &DynamicImage::ImageRgba8(img),
            Some(&ctx.history_store),
        );
    }
    persist_session(ctx, core, &out);
    Ok(out)
}
