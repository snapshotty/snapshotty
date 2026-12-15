//! Floating Capture History Panel: searchable grid/list of screenshots, videos, and GIFs
//! with Compact & Expanded view modes, thumbnails, type filter chips, restore-to-Quick-Access,
//! copy, annotate/video-edit, pin, reveal, cloud upload, delete, and clear history.

use super::upload_file_with_configured_provider;
use crate::backend::SystemClipboard;
use crate::overlays::common::{pill_button, rgba_to_texture, run_blocking};
use crate::quick_access::{QuickAccessPinManager, restore_to_quick_access};
use crate::state::{AppAction, AppContext};
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_db::{CaptureHistoryRecord, CaptureHistoryType};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryViewMode {
    Compact,
    Expanded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeFilter {
    All,
    Screenshot,
    Video,
    Gif,
}

pub struct HistoryFloatingPanel {
    ctx: Arc<AppContext>,
    pin_manager: Rc<QuickAccessPinManager>,
    window: gtk4::Window,
    view_mode: Cell<HistoryViewMode>,
    filter: Cell<TypeFilter>,
    query: RefCell<String>,
    flow: gtk4::FlowBox,
    count_label: gtk4::Label,
    self_weak: RefCell<Option<std::rc::Weak<Self>>>,
}

impl HistoryFloatingPanel {
    pub fn new(
        app: &gtk4::Application,
        ctx: Arc<AppContext>,
        pin_manager: Rc<QuickAccessPinManager>,
    ) -> Rc<Self> {
        let win = gtk4::Window::builder()
            .application(app)
            .title("Capture History")
            .default_width(740)
            .default_height(560)
            .hide_on_close(true)
            .build();
        win.add_css_class("snapshotty-panel");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.set_margin_top(14);
        root.set_margin_bottom(14);
        root.set_margin_start(14);
        root.set_margin_end(14);

        let top = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search captures by filename..."));
        search.set_hexpand(true);

        let all_btn = gtk4::ToggleButton::with_label("All");
        all_btn.set_active(true);
        let img_btn = gtk4::ToggleButton::with_label("Images");
        img_btn.set_group(Some(&all_btn));
        let vid_btn = gtk4::ToggleButton::with_label("Videos");
        vid_btn.set_group(Some(&all_btn));
        let gif_btn = gtk4::ToggleButton::with_label("GIFs");
        gif_btn.set_group(Some(&all_btn));

        let mode_btn = pill_button("Compact", false);
        let clear_btn = pill_button("Clear", false);

        top.append(&search);
        top.append(&all_btn);
        top.append(&img_btn);
        top.append(&vid_btn);
        top.append(&gif_btn);
        top.append(&mode_btn);
        top.append(&clear_btn);
        root.append(&top);

        let count_label = gtk4::Label::new(Some("0 captures"));
        count_label.add_css_class("snapshotty-muted");
        count_label.set_xalign(0.0);
        root.append(&count_label);

        let flow = gtk4::FlowBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .column_spacing(10)
            .row_spacing(10)
            .homogeneous(false)
            .valign(gtk4::Align::Start)
            .build();
        let scroller = gtk4::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&flow)
            .build();
        root.append(&scroller);
        win.set_child(Some(&root));

        let panel = Rc::new(Self {
            ctx,
            pin_manager,
            window: win.clone(),
            view_mode: Cell::new(HistoryViewMode::Expanded),
            filter: Cell::new(TypeFilter::All),
            query: RefCell::new(String::new()),
            flow,
            count_label,
            self_weak: RefCell::new(None),
        });
        *panel.self_weak.borrow_mut() = Some(Rc::downgrade(&panel));

        {
            let p = panel.clone();
            search.connect_search_changed(move |entry| {
                *p.query.borrow_mut() = entry.text().to_string();
                p.refresh();
            });
        }
        for (btn, filter) in [
            (&all_btn, TypeFilter::All),
            (&img_btn, TypeFilter::Screenshot),
            (&vid_btn, TypeFilter::Video),
            (&gif_btn, TypeFilter::Gif),
        ] {
            let p = panel.clone();
            btn.connect_toggled(move |b| {
                if b.is_active() {
                    p.filter.set(filter);
                    p.refresh();
                }
            });
        }
        {
            let p = panel.clone();
            mode_btn.connect_clicked(move |b| {
                let next = match p.view_mode.get() {
                    HistoryViewMode::Compact => HistoryViewMode::Expanded,
                    HistoryViewMode::Expanded => HistoryViewMode::Compact,
                };
                p.view_mode.set(next);
                b.set_label(match next {
                    HistoryViewMode::Compact => "Expanded",
                    HistoryViewMode::Expanded => "Compact",
                });
                p.refresh();
            });
        }
        {
            let p = panel.clone();
            clear_btn.connect_clicked(move |_| {
                let count = p.ctx.history_store.fetch_all().map_or(0, |r| r.len());
                if count == 0 {
                    return;
                }
                let dialog = gtk4::AlertDialog::builder()
                    .modal(true)
                    .message("Clear all history?")
                    .detail(format!(
                        "{count} capture{} will be removed from the history. The files stay on disk.",
                        if count == 1 { "" } else { "s" }
                    ))
                    .buttons(["Cancel", "Clear History"])
                    .cancel_button(0)
                    .default_button(0)
                    .build();
                let p = p.clone();
                dialog.choose(Some(&p.window.clone()), gtk4::gio::Cancellable::NONE, move |res| {
                    if matches!(res, Ok(1)) {
                        let _ = p.ctx.history_store.clear_all();
                        let _ = p
                            .ctx
                            .thumbnails
                            .clear_all_thumbnails(Some(&p.ctx.history_store));
                        p.refresh();
                    }
                });
            });
        }

        let key_ctl = gtk4::EventControllerKey::new();
        let win_esc = win.clone();
        key_ctl.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                win_esc.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        win.add_controller(key_ctl);

        panel.refresh();
        panel
    }

    pub fn toggle(&self) {
        if self.window.is_visible() {
            self.hide();
        } else {
            self.show();
        }
    }

    pub fn show(&self) {
        self.refresh();
        self.window.present();
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }

    pub fn refresh(&self) {
        while let Some(child) = self.flow.first_child() {
            self.flow.remove(&child);
        }

        let query = self.query.borrow().trim().to_ascii_lowercase();
        let records = self.ctx.history_store.recent(240).unwrap_or_default();
        let filtered: Vec<CaptureHistoryRecord> = records
            .into_iter()
            .filter(|r| match self.filter.get() {
                TypeFilter::All => true,
                TypeFilter::Screenshot => r.capture_type == CaptureHistoryType::Screenshot,
                TypeFilter::Video => r.capture_type == CaptureHistoryType::Video,
                TypeFilter::Gif => r.capture_type == CaptureHistoryType::Gif,
            })
            .filter(|r| query.is_empty() || r.file_name.to_ascii_lowercase().contains(&query))
            .collect();

        self.count_label
            .set_text(&format!("{} capture(s)", filtered.len()));

        let compact = self.view_mode.get() == HistoryViewMode::Compact;
        for rec in filtered {
            let card = self.build_card(rec, compact);
            self.flow.append(&card);
        }
    }

    fn build_card(&self, rec: CaptureHistoryRecord, compact: bool) -> gtk4::Box {
        let card = gtk4::Box::new(
            if compact {
                gtk4::Orientation::Horizontal
            } else {
                gtk4::Orientation::Vertical
            },
            8,
        );
        card.add_css_class("snapshotty-card");
        card.set_size_request(if compact { 660 } else { 216 }, -1);
        card.set_margin_top(6);
        card.set_margin_bottom(6);
        card.set_margin_start(6);
        card.set_margin_end(6);

        let thumb = gtk4::Picture::new();
        thumb.set_can_shrink(true);
        thumb.set_size_request(
            if compact { 72 } else { 196 },
            if compact { 48 } else { 122 },
        );
        if let Some(thumb_path) = rec.existing_thumbnail_path() {
            if let Ok(img) = image::open(thumb_path) {
                let tex = rgba_to_texture(&img.to_rgba8());
                thumb.set_paintable(Some(&tex));
            }
        } else if rec.capture_type == CaptureHistoryType::Screenshot
            && rec.file_exists()
            && let Ok(img) = image::open(&rec.file_path)
        {
            let resized = img.thumbnail(320, 200).to_rgba8();
            let tex = rgba_to_texture(&resized);
            thumb.set_paintable(Some(&tex));
        }

        let info = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        info.set_hexpand(true);
        let name_lbl = gtk4::Label::new(Some(&rec.file_name));
        name_lbl.set_xalign(0.0);
        name_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        name_lbl.set_max_width_chars(if compact { 38 } else { 24 });

        let mut meta_parts = vec![rec.capture_type.as_str().to_string()];
        if let (Some(w), Some(h)) = (rec.width, rec.height) {
            meta_parts.push(format!("{w}×{h}"));
        }
        if let Some(dur) = rec.formatted_duration() {
            meta_parts.push(dur);
        }
        let meta_lbl = gtk4::Label::new(Some(&meta_parts.join(" · ")));
        meta_lbl.add_css_class("snapshotty-muted");
        meta_lbl.set_xalign(0.0);
        info.append(&name_lbl);
        info.append(&meta_lbl);

        let btns = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        let open_btn = pill_button("Open", true);
        let copy_btn = pill_button("Copy", false);
        let qa_btn = pill_button("QA", false);
        qa_btn.set_tooltip_text(Some("Restore to Quick Access"));
        let pin_btn = pill_button("Pin", false);
        let upload_btn = pill_button("Upload", false);
        let del_btn = pill_button("×", false);

        {
            let ctx = self.ctx.clone();
            let p = rec.file_path.clone();
            let ctype = rec.capture_type;
            open_btn.connect_clicked(move |_| match ctype {
                CaptureHistoryType::Screenshot => ctx.dispatch(AppAction::OpenAnnotate {
                    path: Some(p.clone()),
                    quick_access_id: None,
                }),
                CaptureHistoryType::Video | CaptureHistoryType::Gif => {
                    ctx.dispatch(AppAction::OpenVideoEditor {
                        path: Some(p.clone()),
                        quick_access_id: None,
                    });
                }
            });
        }
        {
            let ctx = self.ctx.clone();
            let p = rec.file_path.clone();
            let is_img = rec.capture_type == CaptureHistoryType::Screenshot;
            copy_btn.connect_clicked(move |_| {
                let ok = if is_img {
                    SystemClipboard::copy_captured_image(
                        &ctx,
                        &p,
                        ctx.prefs().capture.clipboard_content,
                    )
                    .is_ok()
                } else {
                    SystemClipboard::copy_file_uri(&ctx, &p).is_ok()
                };
                ctx.dispatch(AppAction::ShowToast {
                    title: if ok {
                        "Copied to clipboard".into()
                    } else {
                        "Copy failed".into()
                    },
                    body: Some(p.file_name().and_then(|n| n.to_str()).unwrap_or("").into()),
                    is_error: !ok,
                });
            });
        }
        {
            let ctx = self.ctx.clone();
            let p = rec.file_path.clone();
            qa_btn.connect_clicked(move |_| {
                let _ = restore_to_quick_access(&ctx, &p);
            });
        }
        {
            let pins = self.pin_manager.clone();
            let p = rec.file_path.clone();
            let is_img = rec.capture_type == CaptureHistoryType::Screenshot;
            pin_btn.set_sensitive(is_img);
            pin_btn.connect_clicked(move |_| {
                let _ = pins.pin_image(&p);
            });
        }
        {
            let ctx = self.ctx.clone();
            let p = rec.file_path.clone();
            upload_btn.connect_clicked(move |_| {
                let ctx_w = ctx.clone();
                let ctx_d = ctx.clone();
                let p_w = p.clone();
                run_blocking(
                    move || upload_file_with_configured_provider(&ctx_w, &p_w),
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
            });
        }
        {
            let ctx = self.ctx.clone();
            let id = rec.id;
            let weak = self.self_weak.borrow().clone();
            del_btn.connect_clicked(move |_| {
                let _ = ctx.history_store.remove_by_id(id);
                let _ = ctx.thumbnails.delete_thumbnail(id);
                if let Some(p) = weak.as_ref().and_then(|w| w.upgrade()) {
                    p.refresh();
                }
            });
        }

        btns.append(&open_btn);
        btns.append(&copy_btn);
        btns.append(&qa_btn);
        btns.append(&pin_btn);
        btns.append(&upload_btn);
        btns.append(&del_btn);

        card.append(&thumb);
        card.append(&info);
        card.append(&btns);
        card
    }
}
