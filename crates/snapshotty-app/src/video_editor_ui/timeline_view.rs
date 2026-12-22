//! Multi-track Cairo timeline for the Video Editor (clips, zoom, speed, camera-hidden ranges,
//! captions) with scrubbing, edge trimming (any clip, or the GIF in/out points), Shift+drag range
//! or button-placed range selection with ripple cut, reordering, and 1×–20× timeline zoom.

use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use snapshotty_video::{
    TimelineClip, TimelinePlacement, TimelineSequence, TimelineViewport, VideoEditorState, ZoomType,
};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use uuid::Uuid;

const RULER_H: f64 = 24.0;
const ROW_GAP: f64 = 4.0;
const VIDEO_H: f64 = 58.0;
const ZOOM_H: f64 = 30.0;
const SPEED_H: f64 = 30.0;
const CAMERA_H: f64 = 26.0;
const CAPTION_H: f64 = 28.0;
const EDGE_PX: f64 = 7.0;

/// Callbacks the timeline needs from its hosting editor window.
pub trait TimelineHost {
    fn timeline_state(&self) -> Arc<Mutex<VideoEditorState>>;
    /// Moves the playhead (normalized by the host) and refreshes the preview.
    fn timeline_seek(&self, time: f64);
    /// The timeline mutated editor state (refresh preview, size estimate, undo buttons).
    fn timeline_edited(&self);
    /// A clip / zoom / speed / hidden range / caption selection changed.
    fn timeline_selection_changed(&self);
    /// Ends any pending coalesced undo group before a timeline gesture mutates state.
    fn timeline_flush_undo(&self);
    /// Crop pressed: open the crop frame on the preview, or apply it when it is already open.
    fn timeline_toggle_crop(&self);
    /// `+` pressed: pick a media file and insert it at the playhead.
    fn timeline_add_clip(&self);
    fn timeline_toast(&self, message: &str, is_error: bool);
}

/// Formats seconds as `M:SS` / `M:SS.d` / `H:MM:SS`.
pub fn format_time(seconds: f64, with_tenths: bool) -> String {
    let safe = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let total_tenths = (safe * 10.0).round() as u64;
    let secs_total = total_tenths / 10;
    let tenth = total_tenths % 10;
    let h = secs_total / 3600;
    let m = (secs_total % 3600) / 60;
    let s = secs_total % 60;
    let base = if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    };
    if with_tenths {
        format!("{base}.{tenth}")
    } else {
        base
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= KB * KB * KB {
        format!("{:.2} GB", b / (KB * KB * KB))
    } else if b >= KB * KB {
        format!("{:.1} MB", b / (KB * KB))
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    Video,
    Zoom,
    Speed,
    Camera,
    Captions,
}

#[derive(Debug, Clone, Copy)]
struct RowRect {
    kind: RowKind,
    y: f64,
    h: f64,
}

fn compute_rows(state: &VideoEditorState) -> Vec<RowRect> {
    let mut rows = Vec::new();
    let mut y = RULER_H + ROW_GAP;
    let mut push = |kind: RowKind, h: f64, y: &mut f64| {
        rows.push(RowRect { kind, y: *y, h });
        *y += h + ROW_GAP;
    };
    push(RowKind::Video, VIDEO_H, &mut y);
    if !state.is_gif {
        push(RowKind::Zoom, ZOOM_H, &mut y);
        push(RowKind::Speed, SPEED_H, &mut y);
        if state.has_editable_camera() {
            push(RowKind::Camera, CAMERA_H, &mut y);
        }
        if !state.captions.segments.is_empty() {
            push(RowKind::Captions, CAPTION_H, &mut y);
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Body,
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Hit {
    Ruler,
    Clip(Uuid, Part),
    Zoom(Uuid, Part),
    Speed(Uuid, Part),
    Hidden(Uuid),
    Caption(Uuid),
    /// GIF in (`true`) or out (`false`) handle.
    GifEdge(bool),
    Empty(RowKind),
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelKind {
    Clip,
    Zoom,
    Speed,
    Hidden,
    Caption,
}

#[derive(Debug, Clone)]
enum Drag {
    None,
    Scrub,
    ClipTrim {
        id: Uuid,
        start_edge: bool,
        origin: f64,
    },
    ClipMove {
        id: Uuid,
        dx: f64,
    },
    GifTrim {
        start_edge: bool,
        origin: f64,
    },
    /// Range selection (Shift+drag, or dragging one of its edges) anchored at `anchor` seconds.
    Range {
        anchor: f64,
    },
    Zoom {
        id: Uuid,
        part: Part,
        orig_start: f64,
        orig_dur: f64,
    },
    Speed {
        id: Uuid,
        part: Part,
        orig_start: f64,
        orig_dur: f64,
    },
}

struct TimelineInner {
    host: Weak<dyn TimelineHost>,
    state: Arc<Mutex<VideoEditorState>>,
    area: gtk4::DrawingArea,
    drag: RefCell<Drag>,
    drag_start: Cell<(f64, f64)>,
    selected_hidden: Cell<Option<Uuid>>,
    selected_caption: Cell<Option<Uuid>>,
    sel_kind: Cell<SelKind>,
    last_press: Cell<Option<(Instant, f64, f64)>>,
    /// Selected time range (structural seconds) for Cut; change it with [`Self::set_range`].
    range: Cell<Option<(f64, f64)>>,
    cut_btn: gtk4::Button,
    crop_btn: gtk4::Button,
    size_label: gtk4::Label,
    zoom_label: gtk4::Label,
    pointer_x: Cell<f64>,
}

fn pill(label: &str, tip: &str) -> gtk4::Button {
    let b = gtk4::Button::with_label(label);
    b.add_css_class("snapshotty-pill");
    b.set_tooltip_text(Some(tip));
    b.set_focus_on_click(false);
    b
}

/// Highlights a pill button while its tool is active.
pub(super) fn set_pill_active(button: &gtk4::Button, active: bool) {
    if active {
        button.add_css_class("active");
    } else {
        button.remove_css_class("active");
    }
}

/// Range the Cut button places when nothing is selected yet: 15 % of the visible timeline from the
/// playhead, or up to the end when the playhead is close to it.
fn default_cut_range(playhead: f64, duration: f64, visible: f64) -> Option<(f64, f64)> {
    let len = (visible * 0.15).max(0.2).min(duration * 0.5);
    if !len.is_finite() || len < TimelineClip::MIN_DURATION {
        return None;
    }
    let start = playhead.clamp(0.0, duration - len);
    Some((start, start + len))
}

/// Cairo timeline widget plus its header action bar.
#[derive(Clone)]
pub struct TimelineView {
    pub widget: gtk4::Box,
    inner: Rc<TimelineInner>,
}

/// Locks the editor state, ignoring poisoning: a panic elsewhere must not cascade into the UI thread.
pub(super) fn lock_state(state: &Arc<Mutex<VideoEditorState>>) -> MutexGuard<'_, VideoEditorState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Projects a primary-asset source range onto structural timeline ranges.
fn source_to_structural(placements: &[TimelinePlacement], start: f64, end: f64) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    for p in placements {
        if !p.clip.is_primary() {
            continue;
        }
        let s0 = start.max(p.source_axis_start);
        let s1 = end.min(p.source_axis_end);
        if s1 - s0 > 0.0005 {
            out.push((p.sequence_time_at_source(s0), p.sequence_time_at_source(s1)));
        }
    }
    out
}

fn clip_label(clip: &TimelineClip) -> String {
    match clip.path() {
        Some(p) => p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Clip".into()),
        None => "Recording".into(),
    }
}

fn set_rgba(cr: &cairo::Context, r: f64, g: f64, b: f64, a: f64) {
    cr.set_source_rgba(r, g, b, a);
}

fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    crate::design_system::rounded_rect_path(cr, x, y, w.max(0.5), h.max(0.5), r);
}

fn draw_label(cr: &cairo::Context, text: &str, x: f64, y: f64, size: f64, clip_w: f64) {
    if clip_w < 12.0 {
        return;
    }
    cr.save().ok();
    cr.rectangle(x, y - size - 2.0, clip_w, size + 6.0);
    cr.clip();
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(size);
    cr.move_to(x, y);
    let _ = cr.show_text(text);
    cr.restore().ok();
}

impl TimelineView {
    pub fn new(host: Weak<dyn TimelineHost>, state: Arc<Mutex<VideoEditorState>>) -> Self {
        let area = gtk4::DrawingArea::new();
        area.set_content_height(236);
        area.set_hexpand(true);
        area.set_vexpand(false);
        area.set_focusable(true);
        area.set_can_focus(true);

        let size_label = gtk4::Label::new(None);
        size_label.add_css_class("snapshotty-muted");
        let zoom_label = gtk4::Label::new(Some("1.0×"));
        zoom_label.add_css_class("snapshotty-muted");

        let inner = Rc::new(TimelineInner {
            host,
            state,
            area: area.clone(),
            drag: RefCell::new(Drag::None),
            drag_start: Cell::new((0.0, 0.0)),
            selected_hidden: Cell::new(None),
            selected_caption: Cell::new(None),
            sel_kind: Cell::new(SelKind::Clip),
            last_press: Cell::new(None),
            range: Cell::new(None),
            cut_btn: pill(
                "Cut",
                "Cut a part out and close the gap (X). Press once to mark the part, drag its \
                 yellow edges, then press again to remove it. Shift+drag on the timeline also \
                 marks a part; Esc cancels.",
            ),
            crop_btn: pill(
                "Crop",
                "Crop the picture (C): drag the frame on the preview, then press Apply",
            ),
            size_label,
            zoom_label,
            pointer_x: Cell::new(0.0),
        });

        let view_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        view_box.add_css_class("snapshotty-bottombar");
        let this = Self {
            widget: view_box.clone(),
            inner: inner.clone(),
        };

        view_box.append(&this.build_header());
        view_box.append(&area);

        // Draw
        {
            let inner = inner.clone();
            area.set_draw_func(move |_a, cr, w, h| {
                inner.draw(cr, w, h);
            });
        }

        // Drag gesture (scrub / trim / move / resize)
        let drag = gtk4::GestureDrag::new();
        drag.set_button(1);
        {
            let inner = inner.clone();
            drag.connect_drag_begin(move |g, x, y| {
                let shift = g
                    .current_event_state()
                    .contains(gdk::ModifierType::SHIFT_MASK);
                inner.on_press(x, y, shift);
            });
        }
        {
            let inner = inner.clone();
            drag.connect_drag_update(move |_g, ox, oy| {
                inner.on_drag(ox, oy);
            });
        }
        {
            let inner = inner.clone();
            drag.connect_drag_end(move |_g, ox, oy| {
                inner.on_release(ox, oy);
            });
        }
        area.add_controller(drag);

        // Hover cursor
        let motion = gtk4::EventControllerMotion::new();
        {
            let inner = inner.clone();
            motion.connect_motion(move |_c, x, y| {
                inner.pointer_x.set(x);
                inner.on_hover(x, y);
            });
        }
        area.add_controller(motion);

        // Scroll: Ctrl+wheel zooms at cursor, wheel pans.
        let scroll = gtk4::EventControllerScroll::new(gtk4::EventControllerScrollFlags::BOTH_AXES);
        {
            let inner = inner.clone();
            scroll.connect_scroll(move |c, dx, dy| {
                let ctrl = c
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK);
                inner.on_scroll(dx, dy, ctrl);
                glib::Propagation::Stop
            });
        }
        area.add_controller(scroll);

        this.refresh_labels();
        this
    }

    fn build_header(&self) -> gtk4::Box {
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.set_margin_bottom(4);

        let mk = pill;

        let split = mk("Split", "Split the clip at the playhead (S)");
        let delete = mk(
            "Delete",
            "Delete the selected clip, segment, or range (Delete / Backspace)",
        );
        let trim_in = mk(
            "Trim Start",
            "Cut everything before the playhead from this clip (I or [). \
             You can also drag a clip's left edge.",
        );
        let trim_out = mk(
            "Trim End",
            "Cut everything after the playhead from this clip (O or ]). \
             You can also drag a clip's right edge.",
        );
        let cut = self.inner.cut_btn.clone();
        let crop = self.inner.crop_btn.clone();
        let add_clip = mk("+ Clip", "Insert a video clip at the playhead (+)");
        let add_zoom = mk("+ Zoom", "Add a zoom segment at the playhead");
        let add_speed = mk("+ Speed", "Add a speed segment at the playhead");
        let hide_cam = mk("Hide Camera", "Hide the camera overlay from the playhead");

        let t = self.clone();
        split.connect_clicked(move |_| t.split());
        let t = self.clone();
        delete.connect_clicked(move |_| t.delete_selection());
        let t = self.clone();
        trim_in.connect_clicked(move |_| t.trim_in());
        let t = self.clone();
        trim_out.connect_clicked(move |_| t.trim_out());
        let t = self.clone();
        cut.connect_clicked(move |_| t.cut_range());
        let t = self.clone();
        crop.connect_clicked(move |_| t.request_crop());
        let t = self.clone();
        add_clip.connect_clicked(move |_| t.request_add_clip());
        let t = self.clone();
        add_zoom.connect_clicked(move |_| t.add_zoom());
        let t = self.clone();
        add_speed.connect_clicked(move |_| t.add_speed());
        let t = self.clone();
        hide_cam.connect_clicked(move |_| t.hide_camera());

        for b in [
            &split, &trim_in, &trim_out, &cut, &crop, &delete, &add_clip, &add_zoom, &add_speed,
            &hide_cam,
        ] {
            bar.append(b);
        }

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        bar.append(&spacer);

        bar.append(&self.inner.size_label);

        let zoom_out = gtk4::Button::from_icon_name("zoom-out-symbolic");
        zoom_out.add_css_class("snapshotty-squircle");
        zoom_out.set_tooltip_text(Some("Zoom timeline out"));
        let zoom_in = gtk4::Button::from_icon_name("zoom-in-symbolic");
        zoom_in.add_css_class("snapshotty-squircle");
        zoom_in.set_tooltip_text(Some("Zoom timeline in (up to 20×)"));
        let fit = mk("Fit", "Fit the whole timeline");
        let t = self.clone();
        zoom_out.connect_clicked(move |_| t.zoom_out());
        let t = self.clone();
        zoom_in.connect_clicked(move |_| t.zoom_in());
        let t = self.clone();
        fit.connect_clicked(move |_| t.fit());
        bar.append(&zoom_out);
        bar.append(&self.inner.zoom_label);
        bar.append(&zoom_in);
        bar.append(&fit);
        bar
    }

    // -- public queries -------------------------------------------------------

    pub fn selected_hidden(&self) -> Option<Uuid> {
        self.inner.selected_hidden.get()
    }

    pub fn selected_caption(&self) -> Option<Uuid> {
        self.inner.selected_caption.get()
    }

    pub fn queue_redraw(&self) {
        self.inner.area.queue_draw();
    }

    /// Refreshes labels, redraws, and tells the host that state changed outside the timeline.
    pub fn notify_edited(&self) {
        self.after_edit(true);
    }

    /// Clears the Shift+drag range selection. Returns `true` when one was showing.
    pub fn clear_range(&self) -> bool {
        let had = self.inner.range.get().is_some();
        if had {
            self.inner.set_range(None);
            self.inner.area.queue_draw();
        }
        had
    }

    /// Ripple-deletes the marked range (zoom/speed segments shift with it). Without one, marks a
    /// range at the playhead for the user to adjust first.
    pub fn cut_range(&self) {
        let is_gif = lock_state(&self.inner.state).is_gif;
        if is_gif {
            if let Some(h) = self.host() {
                h.timeline_toast(
                    "GIFs can only be trimmed at the start or end. Drag the GIF's edges or use Trim Start / Trim End.",
                    true,
                );
            }
            return;
        }
        let Some((a, b)) = self.inner.range.get() else {
            self.mark_cut_range();
            return;
        };
        let removed = self.mutate(|st| st.cut_range((a, b), true).is_some());
        self.inner.set_range(None);
        if removed {
            self.inner.sel_kind.set(SelKind::Clip);
            self.after_edit(true);
        } else if let Some(h) = self.host() {
            h.timeline_toast("Nothing to cut in the selected range.", true);
        }
    }

    fn mark_cut_range(&self) {
        let range = {
            let st = lock_state(&self.inner.state);
            let dur = st.timeline_duration();
            let visible = dur / st.timeline_viewport.zoom_level.max(1.0);
            default_cut_range(st.playhead, dur, visible)
        };
        self.inner.set_range(range);
        self.inner.area.queue_draw();
        if let Some(h) = self.host() {
            if range.is_some() {
                h.timeline_toast(
                    "Drag the yellow edges over the part to remove, then press Cut again.",
                    false,
                );
            } else {
                h.timeline_toast("This video is too short to cut.", true);
            }
        }
    }

    pub fn request_crop(&self) {
        if let Some(h) = self.host() {
            h.timeline_toggle_crop();
        }
    }

    /// Highlights the Crop button while the crop frame is open.
    pub fn set_crop_active(&self, active: bool) {
        set_pill_active(&self.inner.crop_btn, active);
    }

    /// Updates the live output file-size estimate and timeline zoom label.
    pub fn refresh_labels(&self) {
        let st = lock_state(&self.inner.state);
        let est = st.estimated_output_file_size();
        self.inner.size_label.set_text(&if est > 0 {
            format!("Est. output ≈ {}", format_bytes(est))
        } else {
            String::new()
        });
        self.inner
            .zoom_label
            .set_text(&format!("{:.1}×", st.timeline_viewport.zoom_level));
    }

    /// Scrolls the viewport so the playhead stays visible during playback.
    pub fn follow_playhead(&self) {
        let mut st = lock_state(&self.inner.state);
        let w = f64::from(self.inner.area.width());
        let dur = st.timeline_duration().max(0.001);
        st.timeline_viewport.set_geometry(w, dur);
        let x = st.timeline_viewport.x_for_time(st.playhead);
        if let Some(target) = st.timeline_viewport.target_scroll_to_keep_visible(x, 60.0) {
            st.timeline_viewport.set_scroll_offset(target);
        }
        drop(st);
        self.inner.area.queue_draw();
    }

    // -- actions (also used by window shortcuts) ------------------------------

    fn host(&self) -> Option<Rc<dyn TimelineHost>> {
        self.inner.host.upgrade()
    }

    fn mutate<R>(&self, f: impl FnOnce(&mut VideoEditorState) -> R) -> R {
        if let Some(h) = self.host() {
            h.timeline_flush_undo();
        }
        let mut st = lock_state(&self.inner.state);
        f(&mut st)
    }

    fn after_edit(&self, selection: bool) {
        self.refresh_labels();
        self.inner.area.queue_draw();
        if let Some(h) = self.host() {
            h.timeline_edited();
            if selection {
                h.timeline_selection_changed();
            }
        }
    }

    pub fn split(&self) {
        let (done, is_gif) = self.mutate(|st| (st.split_at_playhead().is_some(), st.is_gif));
        if done {
            self.inner.sel_kind.set(SelKind::Clip);
            self.after_edit(true);
        } else if let Some(h) = self.host() {
            h.timeline_toast(
                if is_gif {
                    "GIFs can't be split. Use Trim Start / Trim End or drag the GIF's edges."
                } else {
                    "Move the playhead into a clip first. Split needs at least 0.1 s on each side."
                },
                true,
            );
        }
    }

    pub fn delete_selection(&self) {
        if self.inner.range.get().is_some() {
            self.cut_range();
            return;
        }
        let kind = self.inner.sel_kind.get();
        let hidden = self.inner.selected_hidden.get();
        let caption = self.inner.selected_caption.get();
        let removed = self.mutate(|st| match kind {
            SelKind::Clip => st.delete_selected_clip(),
            SelKind::Zoom => st.selected_zoom_id.is_some_and(|id| st.remove_zoom(id)),
            SelKind::Speed => st.selected_speed_id.is_some_and(|id| st.remove_speed(id)),
            SelKind::Hidden => hidden.is_some_and(|id| st.remove_camera_hidden_range(id)),
            SelKind::Caption => caption.is_some_and(|id| st.delete_caption(id)),
        });
        if removed {
            match kind {
                SelKind::Hidden => self.inner.selected_hidden.set(None),
                SelKind::Caption => self.inner.selected_caption.set(None),
                _ => {}
            }
            self.after_edit(true);
        } else if kind == SelKind::Clip
            && let Some(h) = self.host()
        {
            h.timeline_toast("The timeline needs at least one clip.", true);
        }
    }

    pub fn trim_in(&self) {
        let changed = self.mutate(|st| {
            let t = st.playhead;
            if st.is_gif {
                return st.set_gif_trim(Some(t), None);
            }
            let placements = st.placements();
            let target = st
                .selected_clip_id
                .and_then(|id| placements.iter().find(|p| p.clip.id == id))
                .or_else(|| TimelineSequence::active_placement_at(t, &placements))
                .cloned();
            let Some(p) = target else { return false };
            let src_t = p.source_time_at(t);
            st.trim_clip(p.clip.id, Some(src_t), None)
        });
        if changed {
            self.after_edit(false);
        } else if let Some(h) = self.host() {
            h.timeline_toast(
                "Put the playhead inside the clip where it should start, then Trim Start.",
                true,
            );
        }
    }

    pub fn trim_out(&self) {
        let changed = self.mutate(|st| {
            let t = st.playhead;
            if st.is_gif {
                return st.set_gif_trim(None, Some(t));
            }
            let placements = st.placements();
            let target = st
                .selected_clip_id
                .and_then(|id| placements.iter().find(|p| p.clip.id == id))
                .or_else(|| TimelineSequence::active_placement_at(t, &placements))
                .cloned();
            let Some(p) = target else { return false };
            let src_t = p.source_time_at(t);
            st.trim_clip(p.clip.id, None, Some(src_t))
        });
        if changed {
            self.after_edit(false);
        } else if let Some(h) = self.host() {
            h.timeline_toast(
                "Put the playhead inside the clip where it should end, then Trim End.",
                true,
            );
        }
    }

    pub fn request_add_clip(&self) {
        if let Some(h) = self.host() {
            h.timeline_add_clip();
        }
    }

    pub fn add_zoom(&self) {
        let added = self.mutate(|st| {
            let t = st.playhead;
            st.add_zoom(t).is_some()
        });
        if added {
            self.inner.sel_kind.set(SelKind::Zoom);
            self.after_edit(true);
        }
    }

    pub fn add_speed(&self) {
        let added = self.mutate(|st| {
            let t = st.playhead;
            st.add_speed(t).is_some()
        });
        if added {
            self.inner.sel_kind.set(SelKind::Speed);
            self.after_edit(true);
        } else if let Some(h) = self.host() {
            h.timeline_toast(
                "No room for a speed segment here (segments cannot overlap).",
                true,
            );
        }
    }

    pub fn hide_camera(&self) {
        let id = self.mutate(|st| st.hide_camera_at(None));
        if let Some(id) = id {
            self.inner.selected_hidden.set(Some(id));
            self.inner.sel_kind.set(SelKind::Hidden);
            self.after_edit(true);
        }
    }

    pub fn zoom_in(&self) {
        {
            let mut st = lock_state(&self.inner.state);
            let anchor = st.playhead;
            let w = f64::from(self.inner.area.width());
            let dur = st.timeline_duration().max(0.001);
            st.timeline_viewport.set_geometry(w, dur);
            st.timeline_viewport.zoom_in(anchor);
        }
        self.refresh_labels();
        self.inner.area.queue_draw();
    }

    pub fn zoom_out(&self) {
        {
            let mut st = lock_state(&self.inner.state);
            let anchor = st.playhead;
            let w = f64::from(self.inner.area.width());
            let dur = st.timeline_duration().max(0.001);
            st.timeline_viewport.set_geometry(w, dur);
            st.timeline_viewport.zoom_out(anchor);
        }
        self.refresh_labels();
        self.inner.area.queue_draw();
    }

    pub fn fit(&self) {
        {
            let mut st = lock_state(&self.inner.state);
            st.timeline_viewport.fit();
        }
        self.refresh_labels();
        self.inner.area.queue_draw();
    }
}

// =============================================================================
// Drawing & interaction
// =============================================================================

impl TimelineInner {
    fn host(&self) -> Option<Rc<dyn TimelineHost>> {
        self.host.upgrade()
    }

    fn set_range(&self, range: Option<(f64, f64)>) {
        self.range.set(range);
        set_pill_active(&self.cut_btn, range.is_some());
    }

    /// Edge of the marked range under `x`, as the time of the *opposite* edge (which stays put
    /// while this one is dragged).
    fn range_edge_anchor(&self, st: &VideoEditorState, x: f64) -> Option<f64> {
        let (a, b) = self.range.get()?;
        let vp = &st.timeline_viewport;
        let da = (vp.x_for_time(a) - vp.scroll_offset - x).abs();
        let db = (vp.x_for_time(b) - vp.scroll_offset - x).abs();
        if da.min(db) > EDGE_PX {
            None
        } else if da < db {
            Some(b)
        } else {
            Some(a)
        }
    }

    fn draw(&self, cr: &cairo::Context, w: i32, h: i32) {
        let width = f64::from(w);
        let height = f64::from(h);
        let mut st = lock_state(&self.state);
        let dur = st.timeline_duration().max(0.001);
        st.timeline_viewport.set_geometry(width, dur);
        let vp: TimelineViewport = st.timeline_viewport.clone();
        let scroll = vp.scroll_offset;
        let xt = |t: f64| vp.x_for_time(t) - scroll;
        let placements = st.placements();
        let rows = compute_rows(&st);

        // Background
        set_rgba(cr, 0.07, 0.075, 0.10, 1.0);
        cr.rectangle(0.0, 0.0, width, height);
        let _ = cr.fill();

        // Ruler
        set_rgba(cr, 0.11, 0.12, 0.16, 1.0);
        cr.rectangle(0.0, 0.0, width, RULER_H);
        let _ = cr.fill();
        let pps = vp.pixels_per_second().max(0.0001);
        let steps = [
            0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
        ];
        let step = steps
            .iter()
            .copied()
            .find(|s| s * pps >= 70.0)
            .unwrap_or(3600.0);
        let first = (vp.time_for_x(scroll) / step).floor() * step;
        let mut t = first;
        let last_visible = vp.time_for_x(scroll + width) + step;
        while t <= last_visible && t <= dur + step {
            let x = xt(t);
            set_rgba(cr, 1.0, 1.0, 1.0, 0.35);
            cr.set_line_width(1.0);
            cr.move_to(x.round() + 0.5, RULER_H - 9.0);
            cr.line_to(x.round() + 0.5, RULER_H);
            let _ = cr.stroke();
            set_rgba(cr, 1.0, 1.0, 1.0, 0.65);
            draw_label(
                cr,
                &format_time(t, step < 1.0),
                x + 3.0,
                RULER_H - 9.0,
                10.0,
                80.0,
            );
            t += step;
        }

        for row in &rows {
            // Track lane
            set_rgba(cr, 1.0, 1.0, 1.0, 0.035);
            rounded(cr, 0.0, row.y, width, row.h, 6.0);
            let _ = cr.fill();
            match row.kind {
                RowKind::Video => self.draw_video_row(cr, &st, &placements, row, &xt, width),
                RowKind::Zoom => {
                    set_rgba(cr, 1.0, 1.0, 1.0, 0.3);
                    draw_label(cr, "ZOOM", 6.0, row.y + 11.0, 8.0, 50.0);
                    for z in &st.zoom_segments {
                        let x0 = xt(z.start_time);
                        let x1 = xt(z.end_time());
                        if x1 < -4.0 || x0 > width + 4.0 {
                            continue;
                        }
                        let selected = st.selected_zoom_id == Some(z.id);
                        let (r, g, b) = match (z.zoom_type, z.is_enabled) {
                            (_, false) => (0.35, 0.36, 0.42),
                            (ZoomType::Auto, true) => (0.62, 0.36, 0.95),
                            (ZoomType::Manual, true) => (0.20, 0.52, 0.98),
                        };
                        set_rgba(cr, r, g, b, 0.85);
                        rounded(cr, x0, row.y + 2.0, x1 - x0, row.h - 4.0, 6.0);
                        let _ = cr.fill_preserve();
                        if selected {
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                            cr.set_line_width(2.0);
                        } else {
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.25);
                            cr.set_line_width(1.0);
                        }
                        let _ = cr.stroke();
                        set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                        let label = if z.zoom_type == ZoomType::Auto {
                            format!("Auto {:.1}×", z.zoom_level)
                        } else {
                            format!("{:.1}×", z.zoom_level)
                        };
                        draw_label(
                            cr,
                            &label,
                            x0 + 6.0,
                            row.y + row.h * 0.5 + 4.0,
                            11.0,
                            x1 - x0 - 8.0,
                        );
                    }
                }
                RowKind::Speed => {
                    set_rgba(cr, 1.0, 1.0, 1.0, 0.3);
                    draw_label(cr, "SPEED", 6.0, row.y + 11.0, 8.0, 50.0);
                    for s in &st.speed_segments {
                        let x0 = xt(s.start_time);
                        let x1 = xt(s.end_time());
                        if x1 < -4.0 || x0 > width + 4.0 {
                            continue;
                        }
                        let selected = st.selected_speed_id == Some(s.id);
                        let (r, g, b) = if !s.is_enabled {
                            (0.35, 0.36, 0.42)
                        } else if s.rate >= 1.0 {
                            (0.96, 0.58, 0.12)
                        } else {
                            (0.14, 0.72, 0.58)
                        };
                        set_rgba(cr, r, g, b, 0.88);
                        rounded(cr, x0, row.y + 2.0, x1 - x0, row.h - 4.0, 6.0);
                        let _ = cr.fill_preserve();
                        if selected {
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                            cr.set_line_width(2.0);
                        } else {
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.25);
                            cr.set_line_width(1.0);
                        }
                        let _ = cr.stroke();
                        set_rgba(cr, 0.05, 0.05, 0.07, 0.95);
                        draw_label(
                            cr,
                            &format!("{}×", trim_float(s.rate)),
                            x0 + 6.0,
                            row.y + row.h * 0.5 + 4.0,
                            11.0,
                            x1 - x0 - 8.0,
                        );
                    }
                }
                RowKind::Camera => {
                    set_rgba(cr, 1.0, 1.0, 1.0, 0.3);
                    draw_label(cr, "CAMERA", 6.0, row.y + 11.0, 8.0, 60.0);
                    for r in &st.camera_settings.hidden_ranges {
                        for (a, b) in source_to_structural(&placements, r.start, r.end) {
                            let x0 = xt(a);
                            let x1 = xt(b);
                            let selected = self.selected_hidden.get() == Some(r.id);
                            set_rgba(cr, 0.92, 0.28, 0.32, 0.8);
                            rounded(cr, x0, row.y + 2.0, x1 - x0, row.h - 4.0, 6.0);
                            let _ = cr.fill_preserve();
                            if selected {
                                set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                                cr.set_line_width(2.0);
                            } else {
                                set_rgba(cr, 1.0, 1.0, 1.0, 0.25);
                                cr.set_line_width(1.0);
                            }
                            let _ = cr.stroke();
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                            draw_label(
                                cr,
                                "Camera hidden",
                                x0 + 6.0,
                                row.y + row.h * 0.5 + 4.0,
                                10.0,
                                x1 - x0 - 8.0,
                            );
                        }
                    }
                }
                RowKind::Captions => {
                    set_rgba(cr, 1.0, 1.0, 1.0, 0.3);
                    draw_label(cr, "CAPTIONS", 6.0, row.y + 11.0, 8.0, 60.0);
                    for seg in &st.captions.segments {
                        for (a, b) in
                            source_to_structural(&placements, seg.start_source, seg.end_source)
                        {
                            let x0 = xt(a);
                            let x1 = xt(b);
                            if x1 < -4.0 || x0 > width + 4.0 {
                                continue;
                            }
                            let selected = self.selected_caption.get() == Some(seg.id);
                            set_rgba(cr, 0.16, 0.62, 0.82, 0.85);
                            rounded(cr, x0, row.y + 2.0, x1 - x0, row.h - 4.0, 5.0);
                            let _ = cr.fill_preserve();
                            if selected {
                                set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                                cr.set_line_width(2.0);
                            } else {
                                set_rgba(cr, 1.0, 1.0, 1.0, 0.22);
                                cr.set_line_width(1.0);
                            }
                            let _ = cr.stroke();
                            set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
                            draw_label(
                                cr,
                                seg.text.trim(),
                                x0 + 5.0,
                                row.y + row.h * 0.5 + 4.0,
                                10.0,
                                x1 - x0 - 6.0,
                            );
                        }
                    }
                }
            }
        }

        // Range marked for Cut
        if let Some((a, b)) = self.range.get() {
            let (x0, x1) = (xt(a), xt(b));
            set_rgba(cr, 0.98, 0.80, 0.25, 0.16);
            cr.rectangle(x0, 0.0, x1 - x0, height);
            let _ = cr.fill();
            set_rgba(cr, 0.98, 0.80, 0.25, 0.95);
            cr.set_line_width(1.5);
            for x in [x0, x1] {
                cr.move_to(x, 0.0);
                cr.line_to(x, height);
            }
            let _ = cr.stroke();
            // Grips: both edges can be dragged.
            set_rgba(cr, 0.98, 0.80, 0.25, 1.0);
            for x in [x0, x1] {
                rounded(cr, x - 3.0, height * 0.5 - 14.0, 6.0, 28.0, 3.0);
                let _ = cr.fill();
            }
            // On a solid strip, so the ruler's own labels never show through.
            cr.rectangle(x0, 0.0, x1 - x0, RULER_H - 6.0);
            let _ = cr.fill();
            set_rgba(cr, 0.08, 0.07, 0.02, 1.0);
            draw_label(
                cr,
                &format!("Cut {}  (X)", format_time(b - a, true)),
                x0 + 9.0,
                RULER_H - 11.0,
                10.0,
                (x1 - x0 - 11.0).max(0.0),
            );
        }

        // Playhead
        let px = xt(st.playhead);
        if px >= -2.0 && px <= width + 2.0 {
            set_rgba(cr, 1.0, 0.27, 0.32, 1.0);
            cr.set_line_width(2.0);
            cr.move_to(px, 0.0);
            cr.line_to(px, height);
            let _ = cr.stroke();
            cr.move_to(px - 6.0, 0.0);
            cr.line_to(px + 6.0, 0.0);
            cr.line_to(px, 10.0);
            cr.close_path();
            let _ = cr.fill();
        }

        // Clip move ghost
        if let Drag::ClipMove { id, dx } = &*self.drag.borrow()
            && let Some(p) = placements.iter().find(|p| p.clip.id == *id)
            && let Some(video_row) = rows.iter().find(|r| r.kind == RowKind::Video)
        {
            set_rgba(cr, 1.0, 1.0, 1.0, 0.9);
            cr.set_line_width(2.0);
            cr.set_dash(&[5.0, 4.0], 0.0);
            rounded(
                cr,
                xt(p.active_start()) + dx,
                video_row.y + 1.0,
                xt(p.active_end()) - xt(p.active_start()),
                video_row.h - 2.0,
                8.0,
            );
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
    }

    fn draw_video_row(
        &self,
        cr: &cairo::Context,
        st: &VideoEditorState,
        placements: &[TimelinePlacement],
        row: &RowRect,
        xt: &dyn Fn(f64) -> f64,
        width: f64,
    ) {
        if st.is_gif {
            let (ts, te) = st.gif_trim();
            // Full GIF (dim) with the kept range on top.
            set_rgba(cr, 1.0, 1.0, 1.0, 0.08);
            rounded(
                cr,
                xt(0.0),
                row.y + 1.0,
                xt(st.duration) - xt(0.0),
                row.h - 2.0,
                8.0,
            );
            let _ = cr.fill();
            let (x0, x1) = (xt(ts), xt(te));
            set_rgba(cr, 0.20, 0.52, 0.95, 0.9);
            rounded(cr, x0, row.y + 1.0, x1 - x0, row.h - 2.0, 8.0);
            let _ = cr.fill();
            set_rgba(cr, 1.0, 1.0, 1.0, 0.95);
            draw_label(
                cr,
                &format!(
                    "GIF · {} frames · {}",
                    st.gif_frame_count,
                    format_time(te - ts, true)
                ),
                x0 + 12.0,
                row.y + row.h * 0.5 + 4.0,
                12.0,
                x1 - x0 - 18.0,
            );
            draw_trim_handles(cr, x0, x1, row, true);
            return;
        }
        for p in placements {
            let sx0 = xt(p.start);
            let sx1 = xt(p.end);
            if sx1 < -4.0 || sx0 > width + 4.0 {
                continue;
            }
            // Fixed structural slot (trimmed-out footage appears dim).
            set_rgba(cr, 1.0, 1.0, 1.0, 0.08);
            rounded(cr, sx0, row.y + 1.0, sx1 - sx0, row.h - 2.0, 8.0);
            let _ = cr.fill();
            let ax0 = xt(p.active_start());
            let ax1 = xt(p.active_end());
            let selected = st.selected_clip_id == Some(p.clip.id);
            if p.clip.is_primary() {
                set_rgba(cr, 0.31, 0.27, 0.90, 0.92);
            } else {
                set_rgba(cr, 0.07, 0.62, 0.62, 0.92);
            }
            rounded(cr, ax0, row.y + 1.0, ax1 - ax0, row.h - 2.0, 8.0);
            let _ = cr.fill_preserve();
            if selected {
                set_rgba(cr, 1.0, 1.0, 1.0, 1.0);
                cr.set_line_width(2.0);
            } else {
                set_rgba(cr, 1.0, 1.0, 1.0, 0.28);
                cr.set_line_width(1.0);
            }
            let _ = cr.stroke();

            set_rgba(cr, 1.0, 1.0, 1.0, 0.97);
            draw_label(
                cr,
                &clip_label(&p.clip),
                ax0 + 12.0,
                row.y + 21.0,
                12.0,
                ax1 - ax0 - 18.0,
            );
            set_rgba(cr, 1.0, 1.0, 1.0, 0.65);
            draw_label(
                cr,
                &format!(
                    "{} – {}  ({})",
                    format_time(p.clip.source_start, true),
                    format_time(p.clip.source_end, true),
                    format_time(p.clip.duration(), true)
                ),
                ax0 + 12.0,
                row.y + 38.0,
                10.0,
                ax1 - ax0 - 18.0,
            );

            draw_trim_handles(cr, ax0, ax1, row, selected);
        }
    }

    fn hit_test(&self, st: &VideoEditorState, x: f64, y: f64) -> Hit {
        if y < RULER_H {
            return Hit::Ruler;
        }
        let vp = &st.timeline_viewport;
        let scroll = vp.scroll_offset;
        let xt = |t: f64| vp.x_for_time(t) - scroll;
        let placements = st.placements();
        let rows = compute_rows(st);
        let Some(row) = rows
            .iter()
            .find(|r| y >= r.y && y <= r.y + r.h + ROW_GAP * 0.5)
        else {
            return Hit::Nothing;
        };
        let part_of = |x0: f64, x1: f64| -> Part {
            if (x - x0).abs() <= EDGE_PX && (x1 - x0) > 3.0 * EDGE_PX {
                Part::Start
            } else if (x - x1).abs() <= EDGE_PX && (x1 - x0) > 3.0 * EDGE_PX {
                Part::End
            } else {
                Part::Body
            }
        };
        match row.kind {
            RowKind::Video => {
                if st.is_gif {
                    let (ts, te) = st.gif_trim();
                    return match part_of(xt(ts), xt(te)) {
                        Part::Start => Hit::GifEdge(true),
                        Part::End => Hit::GifEdge(false),
                        Part::Body => Hit::Empty(RowKind::Video),
                    };
                }
                for p in placements.iter().rev() {
                    let ax0 = xt(p.active_start());
                    let ax1 = xt(p.active_end());
                    if x >= ax0 - EDGE_PX && x <= ax1 + EDGE_PX {
                        // Every clip's edges trim; tiny clips are only movable.
                        let part = if ax1 - ax0 <= 3.0 * EDGE_PX {
                            Part::Body
                        } else if (x - ax0).abs() <= EDGE_PX {
                            Part::Start
                        } else if (x - ax1).abs() <= EDGE_PX {
                            Part::End
                        } else {
                            Part::Body
                        };
                        if x >= ax0 && x <= ax1 || part != Part::Body {
                            return Hit::Clip(p.clip.id, part);
                        }
                    }
                }
                Hit::Empty(RowKind::Video)
            }
            RowKind::Zoom => {
                for z in st.zoom_segments.iter().rev() {
                    let x0 = xt(z.start_time);
                    let x1 = xt(z.end_time());
                    if x >= x0 - 2.0 && x <= x1 + 2.0 {
                        return Hit::Zoom(z.id, part_of(x0, x1));
                    }
                }
                Hit::Empty(RowKind::Zoom)
            }
            RowKind::Speed => {
                for s in st.speed_segments.iter().rev() {
                    let x0 = xt(s.start_time);
                    let x1 = xt(s.end_time());
                    if x >= x0 - 2.0 && x <= x1 + 2.0 {
                        return Hit::Speed(s.id, part_of(x0, x1));
                    }
                }
                Hit::Empty(RowKind::Speed)
            }
            RowKind::Camera => {
                for r in &st.camera_settings.hidden_ranges {
                    for (a, b) in source_to_structural(&placements, r.start, r.end) {
                        if x >= xt(a) && x <= xt(b) {
                            return Hit::Hidden(r.id);
                        }
                    }
                }
                Hit::Empty(RowKind::Camera)
            }
            RowKind::Captions => {
                for seg in &st.captions.segments {
                    for (a, b) in
                        source_to_structural(&placements, seg.start_source, seg.end_source)
                    {
                        if x >= xt(a) && x <= xt(b) {
                            return Hit::Caption(seg.id);
                        }
                    }
                }
                Hit::Empty(RowKind::Captions)
            }
        }
    }

    fn time_at(st: &VideoEditorState, x: f64) -> f64 {
        st.timeline_viewport
            .time_for_x(st.timeline_viewport.scroll_offset + x)
    }

    fn on_hover(&self, x: f64, y: f64) {
        let name = {
            let st = lock_state(&self.state);
            match self.hit_test(&st, x, y) {
                _ if self.range_edge_anchor(&st, x).is_some() => "ew-resize",
                Hit::Clip(_, Part::Start | Part::End)
                | Hit::GifEdge(_)
                | Hit::Zoom(_, Part::Start | Part::End)
                | Hit::Speed(_, Part::Start | Part::End) => "ew-resize",
                Hit::Clip(..) | Hit::Zoom(..) | Hit::Speed(..) => "grab",
                Hit::Ruler => "col-resize",
                _ => "default",
            }
        };
        self.area.set_cursor_from_name(Some(name));
    }

    fn on_scroll(&self, dx: f64, dy: f64, ctrl: bool) {
        {
            let mut st = lock_state(&self.state);
            let w = f64::from(self.area.width());
            let dur = st.timeline_duration().max(0.001);
            st.timeline_viewport.set_geometry(w, dur);
            if ctrl {
                if let Some(factor) = TimelineViewport::scroll_zoom_factor(-dy * 8.0, false) {
                    st.timeline_viewport
                        .zoom_at_cursor(factor, self.pointer_x.get());
                }
            } else {
                let off = st.timeline_viewport.scroll_offset + (dx + dy) * 48.0;
                st.timeline_viewport.set_scroll_offset(off);
            }
        }
        self.area.queue_draw();
        if let Some(w) = self.host().map(|h| h.timeline_state()) {
            let _ = w;
        }
        self.refresh_zoom_label();
    }

    fn refresh_zoom_label(&self) {
        let st = lock_state(&self.state);
        self.zoom_label
            .set_text(&format!("{:.1}×", st.timeline_viewport.zoom_level));
    }

    fn on_press(&self, x: f64, y: f64, shift: bool) {
        self.area.grab_focus();
        if let Some(h) = self.host() {
            h.timeline_flush_undo();
        }
        self.drag_start.set((x, y));

        // Double-click detection for adding items.
        let double = self.last_press.get().is_some_and(|(when, lx, ly)| {
            when.elapsed().as_millis() < 380 && (lx - x).abs() < 6.0 && (ly - y).abs() < 6.0
        });
        self.last_press.set(Some((Instant::now(), x, y)));

        let mut seek_to: Option<f64> = None;
        let mut selection_changed = false;
        let mut edited = false;
        let mut new_drag = Drag::None;
        {
            let mut st = lock_state(&self.state);
            let w = f64::from(self.area.width());
            let dur = st.timeline_duration().max(0.001);
            st.timeline_viewport.set_geometry(w, dur);
            let hit = self.hit_test(&st, x, y);
            let t = Self::time_at(&st, x).clamp(0.0, dur);
            // The marked range's edges are draggable and scrubbing on the ruler keeps it; any other
            // plain click drops it. Shift+drag starts a new one.
            let range_anchor = (!shift).then(|| self.range_edge_anchor(&st, x)).flatten();
            if range_anchor.is_none() && (shift || hit != Hit::Ruler) && self.range.get().is_some()
            {
                self.set_range(None);
                selection_changed = true;
            }
            let on_range = shift || range_anchor.is_some();
            let hit = if on_range { Hit::Nothing } else { hit };
            if let Some(anchor) = range_anchor {
                new_drag = Drag::Range { anchor };
            } else if shift {
                new_drag = Drag::Range { anchor: t };
                seek_to = Some(t);
            }
            match hit {
                Hit::Nothing if on_range => {}
                Hit::GifEdge(start_edge) => {
                    let (ts, te) = st.gif_trim();
                    st.begin_undo_group();
                    new_drag = Drag::GifTrim {
                        start_edge,
                        origin: if start_edge { ts } else { te },
                    };
                }
                Hit::Ruler | Hit::Nothing => {
                    new_drag = Drag::Scrub;
                    seek_to = Some(t);
                }
                Hit::Empty(kind) => {
                    if double {
                        match kind {
                            RowKind::Zoom => {
                                if st.add_zoom(t).is_some() {
                                    self.sel_kind.set(SelKind::Zoom);
                                    selection_changed = true;
                                    edited = true;
                                }
                            }
                            RowKind::Speed => {
                                if st.add_speed(t).is_some() {
                                    self.sel_kind.set(SelKind::Speed);
                                    selection_changed = true;
                                    edited = true;
                                }
                            }
                            RowKind::Camera => {
                                if let Some(id) = st.hide_camera_at(Some(t)) {
                                    self.selected_hidden.set(Some(id));
                                    self.sel_kind.set(SelKind::Hidden);
                                    selection_changed = true;
                                    edited = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    if !edited {
                        new_drag = Drag::Scrub;
                        seek_to = Some(t);
                    }
                }
                Hit::Clip(id, part) => {
                    let changed =
                        st.selected_clip_id != Some(id) || self.sel_kind.get() != SelKind::Clip;
                    st.selected_clip_id = Some(id);
                    self.sel_kind.set(SelKind::Clip);
                    selection_changed = changed;
                    match part {
                        Part::Body => {
                            seek_to = Some(t);
                            new_drag = Drag::ClipMove { id, dx: 0.0 };
                        }
                        Part::Start | Part::End => {
                            if let Some(clip) = st.clips.iter().find(|c| c.id == id).cloned() {
                                st.begin_clip_trim(id);
                                let start_edge = part == Part::Start;
                                new_drag = Drag::ClipTrim {
                                    id,
                                    start_edge,
                                    origin: if start_edge {
                                        clip.source_start
                                    } else {
                                        clip.source_end
                                    },
                                };
                            }
                        }
                    }
                }
                Hit::Zoom(id, part) => {
                    st.selected_zoom_id = Some(id);
                    self.sel_kind.set(SelKind::Zoom);
                    selection_changed = true;
                    if let Some(z) = st.zoom_segments.iter().find(|z| z.id == id).cloned() {
                        st.begin_undo_group();
                        new_drag = Drag::Zoom {
                            id,
                            part,
                            orig_start: z.start_time,
                            orig_dur: z.duration,
                        };
                        if part == Part::Body {
                            seek_to = Some(t);
                        }
                    }
                }
                Hit::Speed(id, part) => {
                    st.selected_speed_id = Some(id);
                    self.sel_kind.set(SelKind::Speed);
                    selection_changed = true;
                    if let Some(s) = st.speed_segments.iter().find(|s| s.id == id).cloned() {
                        st.begin_undo_group();
                        new_drag = Drag::Speed {
                            id,
                            part,
                            orig_start: s.start_time,
                            orig_dur: s.duration,
                        };
                        if part == Part::Body {
                            seek_to = Some(t);
                        }
                    }
                }
                Hit::Hidden(id) => {
                    self.selected_hidden.set(Some(id));
                    self.sel_kind.set(SelKind::Hidden);
                    selection_changed = true;
                    new_drag = Drag::Scrub;
                    seek_to = Some(t);
                }
                Hit::Caption(id) => {
                    self.selected_caption.set(Some(id));
                    self.sel_kind.set(SelKind::Caption);
                    selection_changed = true;
                    new_drag = Drag::Scrub;
                    seek_to = Some(t);
                }
            }
        }
        *self.drag.borrow_mut() = new_drag;
        if let Some(h) = self.host() {
            if let Some(t) = seek_to {
                h.timeline_seek(t);
            }
            if edited {
                h.timeline_edited();
            }
            if selection_changed {
                h.timeline_selection_changed();
            }
        }
        self.area.queue_draw();
    }

    fn on_drag(&self, ox: f64, _oy: f64) {
        let drag = self.drag.borrow().clone();
        let (sx, _sy) = self.drag_start.get();
        let mut seek_to = None;
        let mut edited = false;
        {
            let mut st = lock_state(&self.state);
            let pps = st.timeline_viewport.pixels_per_second().max(0.0001);
            let dsec = ox / pps;
            match drag {
                Drag::None => {}
                Drag::Range { anchor } => {
                    let dur = st.timeline_duration();
                    let t = Self::time_at(&st, (sx + ox).clamp(0.0, f64::from(self.area.width())))
                        .clamp(0.0, dur);
                    let (a, b) = if t < anchor { (t, anchor) } else { (anchor, t) };
                    self.set_range((b - a >= 0.05).then_some((a, b)));
                    seek_to = Some(t);
                }
                Drag::GifTrim { start_edge, origin } => {
                    let v = origin + dsec;
                    edited = if start_edge {
                        st.set_gif_trim(Some(v), None)
                    } else {
                        st.set_gif_trim(None, Some(v))
                    };
                    let (ts, te) = st.gif_trim();
                    seek_to = Some(if start_edge { ts } else { te });
                }
                Drag::Scrub => {
                    seek_to = Some(Self::time_at(
                        &st,
                        (sx + ox).clamp(0.0, f64::from(self.area.width())),
                    ));
                }
                Drag::ClipTrim {
                    id,
                    start_edge,
                    origin,
                } => {
                    let changed = if start_edge {
                        st.trim_clip(id, Some(origin + dsec), None)
                    } else {
                        st.trim_clip(id, None, Some(origin + dsec))
                    };
                    edited = changed;
                }
                Drag::ClipMove { id, .. } => {
                    *self.drag.borrow_mut() = Drag::ClipMove { id, dx: ox };
                }
                Drag::Zoom {
                    id,
                    part,
                    orig_start,
                    orig_dur,
                } => {
                    let (start, dur) = match part {
                        Part::Body => (Some(orig_start + dsec), None),
                        Part::Start => (Some(orig_start + dsec), Some(orig_dur - dsec)),
                        Part::End => (None, Some(orig_dur + dsec)),
                    };
                    edited = st.update_zoom(id, start, dur, None, None, None, None, None, None);
                }
                Drag::Speed {
                    id,
                    part,
                    orig_start,
                    orig_dur,
                } => {
                    let (start, dur) = match part {
                        Part::Body => (Some(orig_start + dsec), None),
                        Part::Start => (Some(orig_start + dsec), Some(orig_dur - dsec)),
                        Part::End => (None, Some(orig_dur + dsec)),
                    };
                    edited = st.update_speed(id, None, start, dur);
                }
            }
        }
        if let Some(h) = self.host() {
            if let Some(t) = seek_to {
                h.timeline_seek(t);
            }
            if edited {
                h.timeline_edited();
            }
        }
        self.area.queue_draw();
    }

    fn on_release(&self, ox: f64, _oy: f64) {
        let drag = std::mem::replace(&mut *self.drag.borrow_mut(), Drag::None);
        let mut edited = false;
        {
            let mut st = lock_state(&self.state);
            match drag {
                Drag::ClipTrim { .. } => {
                    st.end_clip_trim();
                    edited = true;
                }
                Drag::ClipMove { id, .. } => {
                    if ox.abs() > 4.0 {
                        let placements = st.placements();
                        let vp = st.timeline_viewport.clone();
                        if let Some(me) = placements.iter().find(|p| p.clip.id == id) {
                            let mid_x = vp.x_for_time((me.active_start() + me.active_end()) * 0.5)
                                - vp.scroll_offset
                                + ox;
                            let target = placements
                                .iter()
                                .filter(|p| p.clip.id != id)
                                .filter(|p| {
                                    vp.x_for_time((p.active_start() + p.active_end()) * 0.5)
                                        - vp.scroll_offset
                                        < mid_x
                                })
                                .count();
                            edited = st.move_clip(id, target);
                        }
                    }
                }
                Drag::Zoom { .. } | Drag::Speed { .. } | Drag::GifTrim { .. } => {
                    let _ = st.end_undo_group();
                    edited = true;
                }
                Drag::None | Drag::Scrub | Drag::Range { .. } => {}
            }
        }
        if edited && let Some(h) = self.host() {
            h.timeline_edited();
            h.timeline_selection_changed();
        }
        self.area.queue_draw();
    }
}

/// Grip bars at both edges of a trimmable block (brighter when selected).
fn draw_trim_handles(cr: &cairo::Context, x0: f64, x1: f64, row: &RowRect, selected: bool) {
    if x1 - x0 < 3.0 * EDGE_PX {
        return;
    }
    set_rgba(cr, 1.0, 1.0, 1.0, if selected { 0.95 } else { 0.45 });
    for hx in [x0 + 3.0, x1 - 6.0] {
        rounded(cr, hx, row.y + row.h * 0.5 - 12.0, 3.0, 24.0, 1.5);
        let _ = cr.fill();
    }
}

fn trim_float(v: f64) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::default_cut_range;

    #[test]
    fn the_cut_button_marks_a_part_inside_the_video() {
        // From the playhead, 15 % of what is visible.
        assert_eq!(default_cut_range(20.0, 100.0, 100.0), Some((20.0, 35.0)));
        // Zoomed in: a shorter part.
        assert_eq!(default_cut_range(20.0, 100.0, 10.0), Some((20.0, 21.5)));
        // At the end it is placed before the playhead instead of outside the video.
        assert_eq!(default_cut_range(100.0, 100.0, 100.0), Some((85.0, 100.0)));
        // Never the whole of a short video, and nothing when there is no room for a cut.
        assert_eq!(default_cut_range(0.0, 0.3, 0.3), Some((0.0, 0.15)));
        assert_eq!(default_cut_range(0.0, 0.1, 0.1), None);
        assert_eq!(default_cut_range(0.0, 0.0, 0.0), None);
    }
}
