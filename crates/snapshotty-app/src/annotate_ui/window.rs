//! Annotation Studio Window & Multi-Window Manager.

use super::canvas_view::{ChangeKind, EditorCore, decode_image_file};
use super::sidebars::{build_left_sidebar, build_right_sidebar};
use crate::backend::SystemClipboard;
use crate::design_system::attach_file_drag_source;
use crate::history::upload_file_with_configured_provider;
use crate::overlays::common::run_blocking;
use crate::quick_access::QuickAccessPinManager;
use crate::state::{AppAction, AppContext};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use image::DynamicImage;
use snapshotty_annotate::{
    AnnotateState, AnnotationKind, AnnotationSessionData, PersistedCombineSession,
};
use snapshotty_config::{AnnotateClipboardImageBehavior, AnnotationToolType, ImageFormatOption};
use snapshotty_core::{
    CaptureKind, CaptureNamingContext, CaptureOutputNaming, Size, SnapshottyPaths,
};
use snapshotty_db::CaptureHistoryType;
use snapshotty_media::{ForegroundCutoutService, ImageEncoder, ImageEncoderSupport};
use std::cell::RefCell;
use std::collections::HashMap;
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
            self.open_without_a_file(quick_access_id);
        }
    }

    /// Opened with no file: depending on the "clipboard image" setting, annotate the image on the
    /// clipboard (after asking, or at once) or go straight to the file picker.
    fn open_without_a_file(self: &Rc<Self>, quick_access_id: Option<Uuid>) {
        let behavior = self.ctx.prefs().annotate.clipboard_image_open_behavior;
        if behavior == AnnotateClipboardImageBehavior::DoNothing {
            self.pick_file(quick_access_id);
            return;
        }
        let this = self.clone();
        run_blocking(
            SystemClipboard::read_image_rgba,
            move |image| match clipboard_open_plan(behavior, image.is_some()) {
                ClipboardOpenPlan::PickFile => this.pick_file(quick_access_id),
                ClipboardOpenPlan::OpenClipboard => {
                    if let Some(image) = image {
                        this.open_clipboard_image(image, quick_access_id);
                    }
                }
                ClipboardOpenPlan::Ask => {
                    let Some(image) = image else { return };
                    let dialog = gtk4::AlertDialog::builder()
                        .modal(false)
                        .message("Annotate the image on the clipboard?")
                        .detail(format!(
                            "The clipboard holds a {}×{} image.",
                            image.width(),
                            image.height()
                        ))
                        .buttons(["Choose a File…", "Annotate Clipboard Image"])
                        .cancel_button(0)
                        .default_button(1)
                        .build();
                    let this2 = this.clone();
                    dialog.choose(
                        gtk4::Window::NONE,
                        gtk4::gio::Cancellable::NONE,
                        move |choice| match choice {
                            Ok(1) => this2.open_clipboard_image(image, quick_access_id),
                            Ok(_) => this2.pick_file(quick_access_id),
                            Err(_) => {}
                        },
                    );
                }
            },
        );
    }

    fn open_clipboard_image(
        self: &Rc<Self>,
        image: image::RgbaImage,
        quick_access_id: Option<Uuid>,
    ) {
        match save_annotation_image_to(&self.ctx, &image, None) {
            Ok(path) => self.launch_editor(path, Vec::new(), quick_access_id),
            Err(err) => toast(
                &self.ctx,
                "Cannot open the clipboard image",
                Some(err.to_string()),
                true,
            ),
        }
    }

    fn pick_file(self: &Rc<Self>, quick_access_id: Option<Uuid>) {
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
        quick_access_id: Option<Uuid>,
    ) {
        let file_img = match decode_image_file(&source_path) {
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

        // A saved session keeps the untouched original. Build on it: the file on disk may already
        // contain the annotations, background and crop from an in-place save, and applying the saved
        // edits to those pixels again would double them.
        let session = self.ctx.annotation_sessions.load(&source_path);
        let img = session
            .as_ref()
            .and_then(|s| image::load_from_memory(&s.original_image_data).ok())
            .map_or(file_img, |i| i.to_rgba8());

        let mut state = AnnotateState::new(img);
        {
            let prefs = self.ctx.prefs();
            let annotate = prefs.annotate;
            state.auto_expand_canvas = annotate.auto_expand_canvas;
            state.crop_snap_to_edges = annotate.crop_snap_to_edges;
            state.selected_tool = starting_tool(
                annotate.default_tool,
                annotate
                    .remember_last_tool
                    .then_some(annotate.last_used_tool)
                    .flatten(),
                &prefs.shortcuts,
            );
        }
        if let Some(saved) = session {
            restore_session(&mut state, saved);
        }
        if !combine_extra.is_empty() {
            state.is_combine_mode = true;
        }

        let qa_id = quick_access_id;
        if let Some(id) = qa_id {
            self.ctx
                .dispatch(AppAction::QuickAccessEditing { id, editing: true });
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
                    match save_annotation_file(&ctx, &c, &sp, false) {
                        Ok(out) => {
                            toast(&ctx, "Saved annotated image", file_name(&out), false);
                            if let Some(id) = qa_id {
                                ctx.dispatch(AppAction::QuickAccessRefresh { id, path: out });
                            }
                        }
                        Err(e) => toast(&ctx, "Save failed", Some(e.to_string()), true),
                    }
                    return glib::Propagation::Stop;
                }
                if ctrl && key == gdk::Key::c {
                    if c.has_selection() {
                        c.copy_selection();
                    } else {
                        copy_export_to_clipboard(&ctx, &c);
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
                // One-letter tool keys (rebindable in Settings → Shortcuts).
                if !mods.intersects(
                    gdk::ModifierType::CONTROL_MASK
                        | gdk::ModifierType::ALT_MASK
                        | gdk::ModifierType::SUPER_MASK
                        | gdk::ModifierType::SHIFT_MASK,
                ) && !c.is_text_editing()
                    && let Some(ch) = key.to_unicode()
                    && let Some(tool) = tool_for_key(&ctx.prefs().shortcuts, ch)
                {
                    c.set_tool(tool);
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
                // A window that was only looked at must not leave a session (a full PNG) behind.
                if c.dirty.get() {
                    persist_session(&ctx, &c, &sp);
                }
                if let Some(id) = quick_access_id {
                    ctx.dispatch(AppAction::QuickAccessEditing { id, editing: false });
                }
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

        let shortcuts = self.ctx.prefs().shortcuts;
        for (tool, label) in STUDIO_TOOLS {
            // Tools switched off in Settings → Shortcuts leave the toolbar.
            if !shortcuts.is_annotate_tool_enabled(tool) {
                continue;
            }
            let b = gtk4::Button::with_label(label);
            b.set_tooltip_text(Some(&match shortcuts.annotate_tool_key(tool) {
                Some(key) => format!("{} ({})", tool.display_name(), key.to_ascii_uppercase()),
                None => tool.display_name().to_string(),
            }));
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
                    move |res| match res {
                        Ok(cut) => {
                            c2.mutate(ChangeKind::Base, |st| {
                                st.original_source_image
                                    .get_or_insert_with(|| st.source_image.clone());
                                st.cutout_image = Some(cut.image.clone());
                                st.has_subject_cutout = true;
                                st.source_image = cut.image;
                                st.effects.background = snapshotty_annotate::BackgroundStyle::None;
                            });
                        }
                        Err(e) => toast(&c2.ctx, "Cutout failed", Some(e.to_string()), true),
                    },
                );
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            copy_btn.connect_clicked(move |_| copy_export_to_clipboard(&ctx, &c));
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            let pins = self.pin_manager.clone();
            pin_btn.connect_clicked(move |_| match export_temp_png(&ctx, &c) {
                Ok(tmp) => {
                    if let Err(e) = pins.pin_image(&tmp) {
                        toast(&ctx, "Pin failed", Some(e.to_string()), true);
                    }
                }
                Err(e) => toast(&ctx, "Pin failed", Some(e), true),
            });
        }
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            upload_btn.connect_clicked(move |_| {
                let tmp = match export_temp_png(&ctx, &c) {
                    Ok(tmp) => tmp,
                    Err(e) => {
                        toast(&ctx, "Upload failed", Some(e), true);
                        return;
                    }
                };
                let ctx_w = ctx.clone();
                let ctx_d = ctx.clone();
                run_blocking(
                    move || upload_file_with_configured_provider(&ctx_w, &tmp),
                    move |res| match res {
                        Ok(up) => {
                            toast(&ctx_d, "Uploaded — link copied", Some(up.public_url), false)
                        }
                        Err(e) => toast(&ctx_d, "Upload failed", Some(e.to_string()), true),
                    },
                );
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
        let drag_chip = gtk4::Button::with_label("Drag");
        drag_chip.set_tooltip_text(Some(
            "Drag the annotated image into another app, a browser or a folder",
        ));
        {
            let c = core.clone();
            let ctx = self.ctx.clone();
            let win = win.clone();
            attach_file_drag_source(
                &drag_chip,
                {
                    let c = c.clone();
                    let ctx = ctx.clone();
                    move || export_temp_png(&ctx, &c).ok()
                },
                move || {
                    if ctx.prefs().annotate.close_after_drag {
                        win.close();
                    }
                },
            );
        }
        bar.append(&upload_btn);
        bar.append(&drag_chip);
        bar.append(&save_btn);
        bar
    }
}

/// What to do when Annotation Studio is opened without a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardOpenPlan {
    PickFile,
    OpenClipboard,
    Ask,
}

fn clipboard_open_plan(
    behavior: AnnotateClipboardImageBehavior,
    clipboard_has_image: bool,
) -> ClipboardOpenPlan {
    match (behavior, clipboard_has_image) {
        (AnnotateClipboardImageBehavior::DoNothing, _) | (_, false) => ClipboardOpenPlan::PickFile,
        (AnnotateClipboardImageBehavior::LoadAutomatically, true) => {
            ClipboardOpenPlan::OpenClipboard
        }
        (AnnotateClipboardImageBehavior::Ask, true) => ClipboardOpenPlan::Ask,
    }
}

/// Tools on the Studio toolbar, in order. Cut Out is the toolbar's own button and Stamp comes
/// from the stamp library in the sidebar, but both still have a key.
const STUDIO_TOOLS: [(AnnotationToolType, &str); 16] = [
    (AnnotationToolType::Selection, "Select"),
    (AnnotationToolType::Arrow, "Arrow"),
    (AnnotationToolType::Line, "Line"),
    (AnnotationToolType::Rectangle, "Rect"),
    (AnnotationToolType::FilledRectangle, "Fill"),
    (AnnotationToolType::Oval, "Oval"),
    (AnnotationToolType::Pencil, "Draw"),
    (AnnotationToolType::Text, "Text"),
    (AnnotationToolType::Counter, "Step"),
    (AnnotationToolType::Blur, "Blur"),
    (AnnotationToolType::Highlighter, "Highlight"),
    (AnnotationToolType::Spotlight, "Spot"),
    (AnnotationToolType::Magnifier, "Zoom"),
    (AnnotationToolType::Measure, "Measure"),
    (AnnotationToolType::Watermark, "Mark"),
    (AnnotationToolType::Crop, "Crop"),
];

/// The tool whose one-letter key is `ch`, if that tool is on and the key is bound.
fn tool_for_key(
    shortcuts: &snapshotty_config::ShortcutPreferences,
    ch: char,
) -> Option<AnnotationToolType> {
    let ch = ch.to_ascii_lowercase();
    AnnotationToolType::CONFIGURABLE_TOOLS
        .into_iter()
        .find(|tool| {
            // Cut Out is a different kind of action here (the toolbar's Cutout button).
            *tool != AnnotationToolType::CutOut
                && shortcuts.is_annotate_tool_enabled(*tool)
                && shortcuts
                    .annotate_tool_key(*tool)
                    .map(|k| k.to_ascii_lowercase())
                    == Some(ch)
        })
}

/// The tool selected when an editor opens: the last one used when "remember last tool" is on,
/// otherwise the default tool from Settings, and the selection tool if that tool is switched off.
fn starting_tool(
    default_tool: AnnotationToolType,
    remembered: Option<AnnotationToolType>,
    shortcuts: &snapshotty_config::ShortcutPreferences,
) -> AnnotationToolType {
    let usable = |t: AnnotationToolType| {
        t.is_configurable()
            && t != AnnotationToolType::CutOut
            && shortcuts.is_annotate_tool_enabled(t)
    };
    remembered
        .filter(|t| usable(*t))
        .or(Some(default_tool).filter(|t| usable(*t)))
        .unwrap_or(AnnotationToolType::Selection)
}

fn persist_session(ctx: &AppContext, core: &EditorCore, source_path: &std::path::Path) {
    let st = core.lock();
    if let Some(data) = build_session_data(&st) {
        let _ = ctx.annotation_sessions.persist(&data, source_path);
    }
}

fn png_bytes(img: &image::RgbaImage) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    DynamicImage::ImageRgba8(img.clone())
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .ok()?;
    Some(bytes)
}

/// Everything needed to reopen the editor exactly as it was: the untouched original, the edits,
/// the images that were combined or pasted in as layers, and the combine layout.
fn build_session_data(st: &AnnotateState) -> Option<AnnotationSessionData> {
    let orig = st
        .original_source_image
        .as_ref()
        .unwrap_or(&st.source_image);
    let mut data = AnnotationSessionData::new(png_bytes(orig)?);
    data.source_logical_size = Some(Size::new(
        st.source_logical_size.width,
        st.source_logical_size.height,
    ));
    data.canvas_effects = st.effects.clone();
    data.crop_rect = st.crop_rect;
    data.annotations = st.annotations.clone();
    data.image_adjustments = st.image_adjustments;
    if st.has_subject_cutout
        && let Some(cut_bytes) = st.cutout_image.as_ref().and_then(png_bytes)
    {
        data.is_cutout_applied = true;
        data.cutout_image_data = Some(cut_bytes);
    }
    // Only layers that annotations still point at are kept; undone ones are not saved.
    for item in &st.annotations {
        if let AnnotationKind::EmbeddedImage(id) = item.kind
            && let Some(bytes) = st.embedded_images.get(&id).and_then(png_bytes)
        {
            data.embedded_image_assets_data.insert(id, bytes);
        }
    }
    if st.is_combine_mode {
        data.combine_session = Some(PersistedCombineSession {
            mode_raw_value: "stitch".to_string(),
            direction_raw_value: "auto".to_string(),
            gap: st.combine_gap,
            free_bounds_by_annotation_id: Default::default(),
            stitch_rows: None,
            overlay_annotation_ids: None,
            layout_revision: Some(1),
        });
    }
    Some(data)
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
    encode_image_to(img, &dest, ImageFormatOption::Png)?;
    Ok(dest)
}

fn encode_image_to(
    img: &image::RgbaImage,
    dest: &std::path::Path,
    format: ImageFormatOption,
) -> anyhow::Result<()> {
    let dyn_img = DynamicImage::ImageRgba8(img.clone());
    ImageEncoder::encode_to_file(&dyn_img, dest, format, 0.95, 1.0, false)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Where an in-place save writes and in which format: the source file itself when it is a format we
/// can encode (so a `.jpg` stays a real JPEG), otherwise a new PNG next to it. A source is never
/// overwritten with data in a different format.
fn in_place_target(
    source: &std::path::Path,
    can_encode: impl Fn(ImageFormatOption) -> bool,
) -> (PathBuf, ImageFormatOption) {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let same_file = match ext.as_str() {
        "png" => Some(ImageFormatOption::Png),
        "jpg" | "jpeg" => Some(ImageFormatOption::Jpeg),
        "webp" => Some(ImageFormatOption::Webp),
        _ => None,
    }
    .filter(|f| can_encode(*f));
    match same_file {
        Some(format) => (source.to_path_buf(), format),
        None => {
            let dir = source.parent().unwrap_or_else(|| std::path::Path::new("."));
            let stem = source
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Annotated");
            (
                CaptureOutputNaming::make_unique_file_path(dir, std::path::Path::new(stem), "png"),
                ImageFormatOption::Png,
            )
        }
    }
}

/// Rebuilds the editor from a saved session on top of the original image.
fn restore_session(state: &mut AnnotateState, saved: AnnotationSessionData) {
    if saved.is_cutout_applied
        && let Some(bytes) = &saved.cutout_image_data
        && let Ok(cut) = image::load_from_memory(bytes)
    {
        let cut = cut.to_rgba8();
        state
            .original_source_image
            .get_or_insert_with(|| state.source_image.clone());
        state.cutout_image = Some(cut.clone());
        state.has_subject_cutout = true;
        state.source_image = cut;
    }
    state.effects = saved.canvas_effects;
    state.crop_rect = saved.crop_rect;
    state.image_adjustments = saved.image_adjustments;
    // Combined and pasted images: the annotations only refer to them by id.
    for (id, bytes) in &saved.embedded_image_assets_data {
        if let Ok(img) = image::load_from_memory(bytes) {
            state.embedded_images.insert(*id, img.to_rgba8());
        }
    }
    if let Some(combine) = &saved.combine_session {
        state.is_combine_mode = true;
        state.combine_gap = combine.gap;
    }
    state.annotations.extend(saved.annotations);
}

fn toast(ctx: &AppContext, title: &str, body: Option<String>, is_error: bool) {
    ctx.dispatch(AppAction::ShowToast {
        title: title.to_string(),
        body,
        is_error,
    });
}

fn file_name(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
}

/// Renders the current result to a temporary PNG (for copy, pin and upload).
fn export_temp_png(ctx: &AppContext, core: &EditorCore) -> Result<PathBuf, String> {
    let img = core
        .export_image()
        .map_err(|e| format!("Could not render the image: {e}"))?;
    save_annotation_image_to(ctx, &img, None)
        .map_err(|e| format!("Could not save a temporary copy: {e}"))
}

fn copy_export_to_clipboard(ctx: &AppContext, core: &EditorCore) {
    match export_temp_png(ctx, core).and_then(|tmp| {
        SystemClipboard::copy_captured_image(ctx, &tmp, ctx.prefs().capture.clipboard_content)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }) {
        Ok(()) => toast(ctx, "Copied annotated image", None, false),
        Err(e) => toast(ctx, "Copy failed", Some(e), true),
    }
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
        let dir = ctx
            .paths
            .export_dir_for(&prefs.general.export_location, false);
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
    let (dest, format) = if to_export {
        (dest, ImageFormatOption::Png)
    } else {
        in_place_target(&dest, ImageEncoderSupport::can_encode)
    };
    encode_image_to(&img, &dest, format)?;
    let out = dest;
    if let Some(rec) = ctx.record_history(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn all(_: ImageFormatOption) -> bool {
        true
    }

    #[test]
    fn in_place_save_keeps_the_real_format_of_the_source() {
        let dir = tempfile::tempdir().unwrap();
        for (name, format) in [
            ("a.png", ImageFormatOption::Png),
            ("b.JPG", ImageFormatOption::Jpeg),
            ("c.jpeg", ImageFormatOption::Jpeg),
            ("d.webp", ImageFormatOption::Webp),
        ] {
            let src = dir.path().join(name);
            let (target, fmt) = in_place_target(&src, all);
            assert_eq!(target, src, "{name} is saved in place");
            assert_eq!(fmt, format, "{name}");
        }
    }

    #[test]
    fn unsupported_sources_are_never_overwritten_with_other_data() {
        let dir = tempfile::tempdir().unwrap();
        // A format we cannot encode (or an unknown one) becomes a new PNG next to the source.
        for name in ["photo.heic", "shot.bmp", "noext"] {
            let src = dir.path().join(name);
            let (target, fmt) = in_place_target(&src, |f| f == ImageFormatOption::Png);
            assert_ne!(target, src, "{name}");
            assert_eq!(fmt, ImageFormatOption::Png);
            assert_eq!(target.extension().and_then(|e| e.to_str()), Some("png"));
            assert_eq!(target.parent(), Some(dir.path()));
        }
        // A webp the platform cannot encode falls back the same way, and never clobbers an
        // existing sibling PNG.
        std::fs::write(dir.path().join("pic.png"), b"x").unwrap();
        let src = dir.path().join("pic.webp");
        let (target, fmt) = in_place_target(&src, |f| f == ImageFormatOption::Png);
        assert_eq!(fmt, ImageFormatOption::Png);
        assert_ne!(target, dir.path().join("pic.png"));
        assert!(!target.exists());
    }

    #[test]
    fn reopening_restores_edits_on_the_original_not_the_flattened_file() {
        use snapshotty_annotate::{BackgroundStyle, GradientPreset};
        let original = image::RgbaImage::from_pixel(40, 30, image::Rgba([10, 20, 30, 255]));
        let mut state = AnnotateState::new(original.clone());

        let cutout = image::RgbaImage::from_pixel(40, 30, image::Rgba([200, 0, 0, 255]));
        let mut cut_bytes = Vec::new();
        DynamicImage::ImageRgba8(cutout.clone())
            .write_to(
                &mut std::io::Cursor::new(&mut cut_bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
        let mut saved = AnnotationSessionData::new(Vec::new());
        saved.is_cutout_applied = true;
        saved.cutout_image_data = Some(cut_bytes);
        saved.canvas_effects.background = BackgroundStyle::Gradient(GradientPreset::default());
        saved.canvas_effects.padding = 12.0;
        saved.crop_rect = Some(snapshotty_core::Rect::new(1.0, 2.0, 20.0, 10.0));
        let annotations_before = state.annotations.len();

        restore_session(&mut state, saved);

        assert_eq!(state.original_source_image.as_ref(), Some(&original));
        assert_eq!(state.source_image, cutout);
        assert!(state.has_subject_cutout);
        assert_eq!(state.effects.padding, 12.0);
        assert!(state.crop_rect.is_some());
        assert_eq!(state.annotations.len(), annotations_before);
    }

    /// Combine three images, paste a fourth, save the session, reopen it: the editor must render
    /// exactly what it rendered before, instead of dropping the extra images (the annotations only
    /// refer to them by id).
    #[test]
    fn combined_and_pasted_images_survive_a_save_and_reopen() {
        use snapshotty_annotate::{AnnotationSessionStore, EditorMode};
        let solid = |w, h, c: [u8; 4]| image::RgbaImage::from_pixel(w, h, image::Rgba(c));
        let base = solid(60, 40, [200, 30, 30, 255]);

        let mut state = AnnotateState::new(base.clone());
        state.is_combine_mode = true;
        state.combine_gap = 10.0;
        let tall = snapshotty_core::Rect::new(0.0, 0.0, 60.0, 40.0);
        for (i, color) in [[30, 200, 30, 255], [30, 30, 200, 255], [220, 200, 30, 255]]
            .into_iter()
            .enumerate()
        {
            state.add_embedded_image_at(
                solid(60, 40, color),
                snapshotty_core::Rect::new(0.0, 50.0 * (i as f64 + 1.0), tall.width, tall.height),
                None,
            );
        }
        let before = state.export_final_image(EditorMode::Annotate).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = AnnotationSessionStore::new(dir.path().join("sessions"));
        let source = dir.path().join("shot.png");
        base.save(&source).unwrap();
        store
            .persist(&build_session_data(&state).unwrap(), &source)
            .unwrap();

        let saved = store.load(&source).expect("session was saved");
        assert_eq!(saved.embedded_image_assets_data.len(), 3);
        let mut reopened = AnnotateState::new(base);
        restore_session(&mut reopened, saved);

        assert_eq!(reopened.embedded_images.len(), 3);
        assert!(reopened.is_combine_mode);
        assert_eq!(reopened.combine_gap, 10.0);
        let after = reopened.export_final_image(EditorMode::Annotate).unwrap();
        assert_eq!(
            (after.width(), after.height()),
            (before.width(), before.height())
        );
        assert_eq!(
            after, before,
            "the reopened editor renders the same picture"
        );
    }

    #[test]
    fn tool_keys_follow_the_shortcut_settings() {
        let mut shortcuts = snapshotty_config::ShortcutPreferences::default();
        assert_eq!(
            tool_for_key(&shortcuts, 'r'),
            Some(AnnotationToolType::Rectangle)
        );
        assert_eq!(
            tool_for_key(&shortcuts, 'R'),
            Some(AnnotationToolType::Rectangle)
        );
        assert_eq!(
            tool_for_key(&shortcuts, 'w'),
            Some(AnnotationToolType::Watermark)
        );
        assert_eq!(
            tool_for_key(&shortcuts, 'x'),
            None,
            "Cut Out is not a drawing tool here"
        );
        assert_eq!(tool_for_key(&shortcuts, '1'), None);

        shortcuts.set_annotate_tool_enabled(AnnotationToolType::Rectangle, false);
        assert_eq!(
            tool_for_key(&shortcuts, 'r'),
            None,
            "a disabled tool has no key"
        );

        shortcuts.set_annotate_tool_key(AnnotationToolType::Oval, Some('e'));
        assert_eq!(
            tool_for_key(&shortcuts, 'e'),
            Some(AnnotationToolType::Oval)
        );
        assert_eq!(tool_for_key(&shortcuts, 'o'), None, "the old key is gone");
    }

    #[test]
    fn the_editor_opens_with_the_remembered_or_default_tool() {
        use AnnotationToolType::*;
        let mut shortcuts = snapshotty_config::ShortcutPreferences::default();
        assert_eq!(starting_tool(Arrow, None, &shortcuts), Arrow);
        assert_eq!(starting_tool(Arrow, Some(Blur), &shortcuts), Blur);
        shortcuts.set_annotate_tool_enabled(Blur, false);
        assert_eq!(starting_tool(Arrow, Some(Blur), &shortcuts), Arrow);
        shortcuts.set_annotate_tool_enabled(Arrow, false);
        assert_eq!(starting_tool(Arrow, Some(Blur), &shortcuts), Selection);
        assert_eq!(starting_tool(Mockup, None, &shortcuts), Selection);
    }

    #[test]
    fn the_clipboard_setting_decides_how_a_file_less_open_starts() {
        use AnnotateClipboardImageBehavior as B;
        use ClipboardOpenPlan as P;
        assert_eq!(clipboard_open_plan(B::DoNothing, true), P::PickFile);
        assert_eq!(clipboard_open_plan(B::Ask, false), P::PickFile);
        assert_eq!(
            clipboard_open_plan(B::LoadAutomatically, false),
            P::PickFile
        );
        assert_eq!(
            clipboard_open_plan(B::LoadAutomatically, true),
            P::OpenClipboard
        );
        assert_eq!(clipboard_open_plan(B::Ask, true), P::Ask);
    }
}
