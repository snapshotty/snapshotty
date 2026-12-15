//! Video Editor Studio AI & Effects Panel: Studio Zoom / Auto-Focus / Motion Blur,
//! Cursor Styling & Click Sounds, Camera PiP Overlay, Audio Gain / Enhancement,
//! Offline/Whisper Transcript & Captions Editor (SRT / VTT export), and Canvas Framing.

use super::timeline_view::lock_state;
use crate::overlays::common::run_blocking;
use gtk4::prelude::*;
use snapshotty_annotate::{BackgroundStyle, GradientPreset};
use snapshotty_core::Point;
use snapshotty_video::{
    AutoFocusCameraSample, CameraShape, CursorClickEffect, ExportDimensionPreset, ExportQuality,
    VideoEditorAutoFocusEngine, VideoEditorState, ZoomSegment, ZoomType,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

pub type ToastFn = Rc<dyn Fn(&str, bool)>;

pub fn build_ai_inspector(
    state: Arc<Mutex<VideoEditorState>>,
    on_state_edited: Rc<dyn Fn()>,
    on_toast: ToastFn,
) -> gtk4::ScrolledWindow {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.set_size_request(290, -1);

    let syncing = Rc::new(Cell::new(false));

    // ---- 1. Studio Camera, Cursor & Motion Blur ----
    vbox.append(&heading("Studio Cursor & Motion Blur"));
    let show_cursor_sw = gtk4::Switch::new();
    let click_sound_sw = gtk4::Switch::new();
    let camera_blur_sw = gtk4::Switch::new();
    let cursor_blur_sw = gtk4::Switch::new();
    let shutter_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 1.0, 0.05);
    let cam_pip_sw = gtk4::Switch::new();
    {
        let st = lock_state(&state);
        show_cursor_sw.set_active(st.cursor_settings.show);
        click_sound_sw.set_active(st.cursor_settings.click_effect != CursorClickEffect::None);
        camera_blur_sw.set_active(st.motion_blur_settings.is_enabled);
        cursor_blur_sw.set_active(st.motion_blur_settings.cursor_blur_enabled);
        shutter_scale.set_value(st.motion_blur_settings.shutter_strength);
        cam_pip_sw.set_active(st.camera_settings.show);
    }

    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        show_cursor_sw.connect_active_notify(move |sw| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut cur = g.cursor_settings.clone();
                    cur.show = sw.is_active();
                    g.set_cursor_settings(cur);
                }
                cb();
            }
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        click_sound_sw.connect_active_notify(move |sw| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut cur = g.cursor_settings.clone();
                    cur.click_effect = if sw.is_active() {
                        CursorClickEffect::Ripple
                    } else {
                        CursorClickEffect::None
                    };
                    g.set_cursor_settings(cur);
                }
                cb();
            }
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        camera_blur_sw.connect_active_notify(move |sw| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut mb = g.motion_blur_settings;
                    mb.is_enabled = sw.is_active();
                    g.set_motion_blur_settings(mb);
                }
                cb();
            }
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        cursor_blur_sw.connect_active_notify(move |sw| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut mb = g.motion_blur_settings;
                    mb.cursor_blur_enabled = sw.is_active();
                    g.set_motion_blur_settings(mb);
                }
                cb();
            }
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        shutter_scale.connect_value_changed(move |sc| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut mb = g.motion_blur_settings;
                    mb.shutter_strength = sc.value();
                    g.set_motion_blur_settings(mb);
                }
                cb();
            }
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let syn = syncing.clone();
        cam_pip_sw.connect_active_notify(move |sw| {
            if !syn.get() {
                if let Ok(mut g) = s.lock() {
                    let mut cam = g.camera_settings.clone();
                    cam.show = sw.is_active();
                    if cam.shape == CameraShape::Circle && cam.size_fraction < 0.1 {
                        cam.size_fraction = 0.22;
                    }
                    g.set_camera_settings(cam);
                }
                cb();
            }
        });
    }

    vbox.append(&switch_row("Show Recorded Cursor", &show_cursor_sw));
    vbox.append(&switch_row("Click Ripple & Sound", &click_sound_sw));
    vbox.append(&switch_row("Camera Motion Blur", &camera_blur_sw));
    vbox.append(&switch_row("Cursor Motion Blur", &cursor_blur_sw));
    vbox.append(&labeled_row("Shutter Strength", &shutter_scale));
    vbox.append(&switch_row("Camera PiP Overlay", &cam_pip_sw));

    let smart_zoom_btn = gtk4::Button::with_label("Auto-Generate Smart Zoom");
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let toast = on_toast.clone();
        smart_zoom_btn.connect_clicked(move |_| {
            let mut created = false;
            if let Ok(mut g) = s.lock()
                && let Some(meta) = g.recording_metadata.clone()
                && !meta.mouse_samples.is_empty()
            {
                let mut seg = ZoomSegment::new(
                    0.0,
                    g.timeline_duration().max(ZoomSegment::MIN_DURATION),
                    ZoomSegment::DEFAULT_ZOOM_LEVEL,
                    Point::new(0.5, 0.5),
                    ZoomType::Auto,
                );
                let step = (meta.mouse_samples.len() / 16).max(1);
                let kfs: Vec<AutoFocusCameraSample> = meta
                    .mouse_samples
                    .iter()
                    .step_by(step)
                    .map(|sample| {
                        AutoFocusCameraSample::with_multiplier(
                            sample.time,
                            sample.normalized_point().clamped_unit(),
                            1.0,
                        )
                    })
                    .collect();
                if !kfs.is_empty() {
                    seg.smart_keyframes = Some(
                        VideoEditorAutoFocusEngine::build_smart_spline_path(&kfs, seg.zoom_level),
                    );
                    g.add_zoom_segment(seg);
                    created = true;
                }
            }
            if created {
                cb();
                toast("Added Smart Auto-Zoom spline segment", false);
            } else {
                toast("No recorded cursor telemetry in this video", true);
            }
        });
    }
    vbox.append(&smart_zoom_btn);

    let cur_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.5, 3.0, 0.1);
    cur_scale.set_value(lock_state(&state).cursor_settings.size);
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        cur_scale.connect_value_changed(move |sc| {
            if let Ok(mut g) = s.lock() {
                let mut cur = g.cursor_settings.clone();
                cur.size = sc.value();
                g.set_cursor_settings(cur);
            }
            cb();
        });
    }
    vbox.append(&labeled_row("Cursor Scale", &cur_scale));

    // ---- 2. Canvas & Background ----
    vbox.append(&heading("Canvas Frame & Background"));
    let bg_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let bg_none = gtk4::Button::with_label("None");
    let bg_grad1 = gtk4::Button::with_label("Blue");
    let bg_grad2 = gtk4::Button::with_label("Pink");
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        bg_none.connect_clicked(move |_| {
            if let Ok(mut g) = s.lock() {
                let mut eff = g.canvas_effects.clone();
                eff.background = BackgroundStyle::None;
                eff.padding = 0.0;
                g.set_canvas_effects(eff);
            }
            cb();
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        bg_grad1.connect_clicked(move |_| {
            if let Ok(mut g) = s.lock() {
                let mut eff = g.canvas_effects.clone();
                eff.background = BackgroundStyle::Gradient(GradientPreset::BluePurple);
                if eff.padding < 16.0 {
                    eff.padding = 48.0;
                }
                eff.corner_radius = 16.0;
                g.set_canvas_effects(eff);
            }
            cb();
        });
    }
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        bg_grad2.connect_clicked(move |_| {
            if let Ok(mut g) = s.lock() {
                let mut eff = g.canvas_effects.clone();
                eff.background = BackgroundStyle::Gradient(GradientPreset::PinkOrange);
                if eff.padding < 16.0 {
                    eff.padding = 48.0;
                }
                eff.corner_radius = 16.0;
                g.set_canvas_effects(eff);
            }
            cb();
        });
    }
    bg_row.append(&bg_none);
    bg_row.append(&bg_grad1);
    bg_row.append(&bg_grad2);
    vbox.append(&bg_row);

    // ---- 3. Audio & Export Preset ----
    vbox.append(&heading("Audio & Export"));
    let mute_sw = gtk4::Switch::new();
    mute_sw.set_active(lock_state(&state).is_muted);
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        mute_sw.connect_active_notify(move |sw| {
            if let Ok(mut g) = s.lock()
                && g.is_muted != sw.is_active()
            {
                g.toggle_mute();
            }
            cb();
        });
    }
    vbox.append(&switch_row("Mute Audio", &mute_sw));

    let vol_scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, 0.0, 2.0, 0.05);
    vol_scale.set_value(lock_state(&state).export_settings.audio_volume);
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        vol_scale.connect_value_changed(move |sc| {
            if let Ok(mut g) = s.lock() {
                let mut es = g.export_settings.clone();
                es.audio_volume = sc.value();
                g.set_export_settings(es);
            }
            cb();
        });
    }
    vbox.append(&labeled_row("Volume", &vol_scale));

    // Output quality and size. Dropdowns show the current choice and change one setting each.
    const QUALITIES: [(&str, ExportQuality); 3] = [
        ("High", ExportQuality::High),
        ("Medium", ExportQuality::Medium),
        ("Low (smallest file)", ExportQuality::Low),
    ];
    const SIZES: [(&str, ExportDimensionPreset); 9] = [
        ("Original", ExportDimensionPreset::Original),
        ("16:9 Landscape", ExportDimensionPreset::Ratio16x9),
        ("9:16 Vertical", ExportDimensionPreset::Ratio9x16),
        ("1:1 Square", ExportDimensionPreset::Ratio1x1),
        ("4:3", ExportDimensionPreset::Ratio4x3),
        ("80% size", ExportDimensionPreset::Percent80),
        ("60% size", ExportDimensionPreset::Percent60),
        ("50% size", ExportDimensionPreset::Percent50),
        ("30% size", ExportDimensionPreset::Percent30),
    ];
    let (cur_quality, cur_size, is_gif) = {
        let g = lock_state(&state);
        (
            g.export_settings.quality,
            g.export_settings.dimension_preset,
            g.is_gif,
        )
    };
    // GIF export only scales; aspect-ratio frames would stretch it.
    let sizes: Rc<Vec<(&str, ExportDimensionPreset)>> = Rc::new(
        SIZES
            .iter()
            .copied()
            .filter(|(_, d)| !is_gif || d.aspect_ratio().is_none())
            .collect(),
    );
    let quality_dd = gtk4::DropDown::from_strings(&QUALITIES.map(|(l, _)| l));
    quality_dd.set_selected(
        QUALITIES
            .iter()
            .position(|(_, q)| *q == cur_quality)
            .unwrap_or(0) as u32,
    );
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        quality_dd.connect_selected_notify(move |dd| {
            let Some((_, q)) = QUALITIES.get(dd.selected() as usize) else {
                return;
            };
            if let Ok(mut g) = s.lock() {
                let mut es = g.export_settings.clone();
                es.quality = *q;
                g.set_export_settings(es);
            }
            cb();
        });
    }
    vbox.append(&labeled_row("Quality", &quality_dd));

    let labels: Vec<&str> = sizes.iter().map(|(l, _)| *l).collect();
    let size_dd = gtk4::DropDown::from_strings(&labels);
    match sizes.iter().position(|(_, d)| *d == cur_size) {
        Some(i) => size_dd.set_selected(i as u32),
        // A preset this menu does not list (e.g. from an older session): leave it untouched.
        None => size_dd.set_selected(gtk4::INVALID_LIST_POSITION),
    }
    size_dd.set_tooltip_text(Some(
        "Aspect ratios fit the video inside the new frame. Percentages scale it down.",
    ));
    {
        let s = state.clone();
        let cb = on_state_edited.clone();
        let sizes = sizes.clone();
        size_dd.connect_selected_notify(move |dd| {
            let Some((_, d)) = sizes.get(dd.selected() as usize) else {
                return;
            };
            if let Ok(mut g) = s.lock() {
                let mut es = g.export_settings.clone();
                es.dimension_preset = *d;
                g.set_export_settings(es);
            }
            cb();
        });
    }
    vbox.append(&labeled_row("Size", &size_dd));

    // ---- 4. AI Transcription & Captions ----
    vbox.append(&heading("Transcript & Captions"));
    let caption_list = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    let gen_btn = gtk4::Button::with_label("Generate Captions");
    let srt_btn = gtk4::Button::with_label("Copy SRT");
    let vtt_btn = gtk4::Button::with_label("Copy VTT");
    let cap_btns = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    cap_btns.append(&gen_btn);
    cap_btns.append(&srt_btn);
    cap_btns.append(&vtt_btn);
    vbox.append(&cap_btns);
    vbox.append(&caption_list);

    rebuild_caption_list(&caption_list, &state, &on_state_edited);

    {
        let s = state.clone();
        let cl = caption_list.clone();
        let cb = on_state_edited.clone();
        let toast = on_toast.clone();
        gen_btn.connect_clicked(move |btn| {
            btn.set_sensitive(false);
            let btn_c = btn.clone();
            let s_bg = s.clone();
            let s_ui = s.clone();
            let cl_ui = cl.clone();
            let cb_ui = cb.clone();
            let toast_ui = toast.clone();
            run_blocking(
                move || -> anyhow::Result<usize> {
                    let mut g = s_bg.lock().map_err(|_| anyhow::anyhow!("state locked"))?;
                    g.generate_captions()
                },
                move |res| {
                    btn_c.set_sensitive(true);
                    match res {
                        Ok(n) => {
                            rebuild_caption_list(&cl_ui, &s_ui, &cb_ui);
                            cb_ui();
                            toast_ui(&format!("Generated {n} caption segment(s)"), false);
                        }
                        Err(e) => toast_ui(&format!("Captioning failed: {e}"), true),
                    }
                },
            );
        });
    }
    {
        let s = state.clone();
        let toast = on_toast.clone();
        srt_btn.connect_clicked(move |_| {
            if let Ok(g) = s.lock() {
                let srt = g.export_srt();
                let _ = crate::backend::SystemClipboard::copy_text(&srt);
                toast("Copied SRT subtitles to clipboard", false);
            }
        });
    }
    {
        let s = state.clone();
        let toast = on_toast.clone();
        vtt_btn.connect_clicked(move |_| {
            if let Ok(g) = s.lock() {
                let vtt = g.export_vtt();
                let _ = crate::backend::SystemClipboard::copy_text(&vtt);
                toast("Copied WebVTT subtitles to clipboard", false);
            }
        });
    }

    gtk4::ScrolledWindow::builder().child(&vbox).build()
}

fn rebuild_caption_list(
    list: &gtk4::Box,
    state: &Arc<Mutex<VideoEditorState>>,
    on_state_edited: &Rc<dyn Fn()>,
) {
    while let Some(ch) = list.first_child() {
        list.remove(&ch);
    }
    let segs = lock_state(state).captions.segments.clone();
    if segs.is_empty() {
        let empty = gtk4::Label::new(Some("No captions yet — click Generate Captions."));
        empty.add_css_class("snapshotty-muted");
        empty.set_xalign(0.0);
        empty.set_wrap(true);
        list.append(&empty);
        return;
    }
    for seg in segs {
        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        let entry = gtk4::Entry::builder().text(&seg.text).hexpand(true).build();
        let del = gtk4::Button::with_label("×");
        {
            let s = state.clone();
            let id = seg.id;
            let cb = on_state_edited.clone();
            entry.connect_changed(move |e| {
                if let Ok(mut g) = s.lock() {
                    g.update_caption_text(id, e.text().as_str());
                }
                cb();
            });
        }
        {
            let s = state.clone();
            let id = seg.id;
            let list_c = list.clone();
            let cb = on_state_edited.clone();
            del.connect_clicked(move |_| {
                if let Ok(mut g) = s.lock() {
                    g.delete_caption(id);
                }
                rebuild_caption_list(&list_c, &s, &cb);
                cb();
            });
        }
        row.append(&entry);
        row.append(&del);
        list.append(&row);
    }
}

fn heading(text: &str) -> gtk4::Label {
    let l = gtk4::Label::new(Some(text));
    l.add_css_class("snapshotty-section-heading");
    l.set_xalign(0.0);
    l
}

fn switch_row(label: &str, sw: &gtk4::Switch) -> gtk4::Box {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let lbl = gtk4::Label::new(Some(label));
    lbl.set_hexpand(true);
    lbl.set_xalign(0.0);
    sw.set_valign(gtk4::Align::Center);
    row.append(&lbl);
    row.append(sw);
    row
}

fn labeled_row(label: &str, w: &impl IsA<gtk4::Widget>) -> gtk4::Box {
    let box_v = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let lbl = gtk4::Label::new(Some(label));
    lbl.add_css_class("snapshotty-muted");
    lbl.set_xalign(0.0);
    box_v.append(&lbl);
    box_v.append(w);
    box_v
}
