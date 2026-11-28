//! Annotation Studio Sidebars:
//! - Left sidebar: Background styles (None/Gradient/Wallpaper/Solid/Blurred), padding/inset/shadow/corner radius,
//!   aspect ratio & orientation, 3D Device Mockup presets, Image Adjustments, and Saved Canvas Presets.
//! - Right sidebar: Tool properties (stroke/fill color, favorite & custom palette, stroke width, font size,
//!   opacity, redact mode), Quick Cutout / Crop / OCR & Translate / AI Describe inspector, and layer actions.

use super::canvas_view::{ChangeKind, EditorCore, color_from_rgba, gdk_rgba};
use crate::overlays::common::run_blocking;
use crate::preferences_ui::ui_kit::asset_path;
use crate::state::AppAction;
use gtk4::prelude::*;
use snapshotty_agent::{AgentProviderResolver, AgentProviderSelection, AiDescribeRunner};
use snapshotty_annotate::{
    AnnotateColorPaletteStore, AnnotateColorRole, AnnotateEmojiCatalog, AnnotationArrangeAction,
    AspectRatioOption, BUNDLED_WALLPAPERS, BackgroundStyle, CanvasEffects, CanvasPreset,
    CanvasPresetPayload, GradientPreset, MockupPreset, StampAnnotation, StampContent,
};
use snapshotty_config::AnnotationToolType;
use snapshotty_core::Color;
use snapshotty_media::{
    OcrContentType, OcrProviderConfig, OcrService, SensitiveCategory, TranslationEngineResolver,
    TranslationEngineSelection,
};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

const PRESET_COLORS: [&str; 10] = [
    "#EF4444", "#F97316", "#F59E0B", "#22C55E", "#06B6D4", "#3B82F6", "#6366F1", "#EC4899",
    "#FFFFFF", "#111827",
];

pub fn build_left_sidebar(core: &Rc<EditorCore>) -> gtk4::ScrolledWindow {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.set_size_request(252, -1);

    let bg_title = section_heading("Canvas Background");
    vbox.append(&bg_title);

    let bg_grid = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .max_children_per_line(4)
        .column_spacing(6)
        .row_spacing(6)
        .build();

    let none_btn = gtk4::Button::with_label("None");
    {
        let c = core.clone();
        none_btn.connect_clicked(move |_| {
            c.mutate(ChangeKind::Base, |st| {
                st.effects.background = BackgroundStyle::None;
                st.effects.is_blurred_background_enabled = false;
            });
        });
    }
    bg_grid.append(&none_btn);

    for (idx, preset) in GradientPreset::ALL.iter().enumerate() {
        let btn = gtk4::Button::with_label(&format!("G{}", idx + 1));
        btn.set_tooltip_text(Some(preset.raw_value()));
        let p = *preset;
        let c = core.clone();
        btn.connect_clicked(move |_| {
            c.mutate(ChangeKind::Base, |st| {
                st.effects.background = BackgroundStyle::Gradient(p);
                st.effects.is_blurred_background_enabled = false;
                if st.effects.padding < 16.0 {
                    st.effects.padding = 48.0;
                }
            });
        });
        bg_grid.append(&btn);
    }

    for wp in BUNDLED_WALLPAPERS.iter().take(4) {
        let btn = gtk4::Button::with_label(wp.id.trim_start_matches("wallpaper-"));
        btn.set_tooltip_text(Some(wp.display_name));
        let wp_path = asset_path(&format!("wallpapers/{}", wp.file_name))
            .unwrap_or_else(|| PathBuf::from(wp.file_name));
        let c = core.clone();
        btn.connect_clicked(move |_| {
            let p = wp_path.clone();
            c.mutate(ChangeKind::Base, |st| {
                st.effects.background = BackgroundStyle::Wallpaper(p);
                st.effects.is_blurred_background_enabled = false;
                if st.effects.padding < 16.0 {
                    st.effects.padding = 48.0;
                }
            });
        });
        bg_grid.append(&btn);
    }

    let blur_btn = gtk4::Button::with_label("Blur");
    {
        let c = core.clone();
        let default_blur_path = asset_path("wallpapers/wallpaper-01.jpg")
            .unwrap_or_else(|| PathBuf::from("wallpaper-01.jpg"));
        blur_btn.connect_clicked(move |_| {
            let p = default_blur_path.clone();
            c.mutate(ChangeKind::Base, |st| {
                st.effects.background = BackgroundStyle::Blurred(p);
                st.effects.is_blurred_background_enabled = true;
                if st.effects.padding < 16.0 {
                    st.effects.padding = 48.0;
                }
            });
        });
    }
    bg_grid.append(&blur_btn);
    vbox.append(&bg_grid);

    // Frame geometry sliders
    vbox.append(&section_heading("Frame & Shadow"));
    let syncing = Rc::new(Cell::new(false));
    let pad_scale = slider_row("Padding", 0.0, 160.0, 2.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Base, |st| st.effects.padding = v);
            }
        }
    });
    let inset_scale = slider_row("Inset", 0.0, 80.0, 1.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Base, |st| st.effects.inset = v);
            }
        }
    });
    let radius_scale = slider_row("Corners", 0.0, 48.0, 1.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Base, |st| st.effects.corner_radius = v);
            }
        }
    });
    let shadow_scale = slider_row("Shadow", 0.0, 60.0, 1.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Base, |st| st.effects.shadow = v);
            }
        }
    });
    vbox.append(&pad_scale.0);
    vbox.append(&inset_scale.0);
    vbox.append(&radius_scale.0);
    vbox.append(&shadow_scale.0);

    // Aspect Ratio & 3D Mockup
    vbox.append(&section_heading("Aspect Ratio & 3D"));
    let ratio_wrap = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    for (label, ratio) in [
        ("Auto", AspectRatioOption::Auto),
        ("16:9", AspectRatioOption::Ratio16x9),
        ("4:3", AspectRatioOption::Ratio4x3),
        ("1:1", AspectRatioOption::Square),
    ] {
        let b = gtk4::Button::with_label(label);
        let c = core.clone();
        b.connect_clicked(move |_| {
            c.mutate(ChangeKind::Base, |st| st.effects.aspect_ratio = ratio);
        });
        ratio_wrap.append(&b);
    }
    vbox.append(&ratio_wrap);

    let mockup_btn = gtk4::ToggleButton::with_label("3D Tilt Perspective");
    {
        let c = core.clone();
        mockup_btn.connect_toggled(move |b| {
            c.mutate(ChangeKind::Base, |st| {
                st.mockup_preset = if b.is_active() {
                    MockupPreset::LeftTilt
                } else {
                    MockupPreset::Flat
                };
            });
        });
    }
    vbox.append(&mockup_btn);

    // Canvas Presets
    vbox.append(&section_heading("Saved Canvas Presets"));
    let preset_list = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    let save_preset_btn = gtk4::Button::with_label("Save Current Style as Preset");
    {
        let c = core.clone();
        let pl = preset_list.clone();
        save_preset_btn.connect_clicked(move |_| {
            let effects = c.lock().effects.clone();
            let mut presets = c.ctx.canvas_presets.load_presets();
            let preset = CanvasPreset::new(
                format!("Preset {}", presets.len() + 1),
                CanvasPresetPayload::from_effects(&effects),
            );
            presets.push(preset);
            let _ = c.ctx.canvas_presets.save_presets(&presets);
            populate_presets(&pl, &c);
        });
    }
    vbox.append(&save_preset_btn);
    populate_presets(&preset_list, core);
    vbox.append(&preset_list);

    {
        let c = core.clone();
        let p_s = pad_scale.1.clone();
        let i_s = inset_scale.1.clone();
        let r_s = radius_scale.1.clone();
        let sh_s = shadow_scale.1.clone();
        let sync_c = syncing.clone();
        core.add_listener(move |_| {
            sync_c.set(true);
            let st = c.lock();
            p_s.set_value(st.effects.padding);
            i_s.set_value(st.effects.inset);
            r_s.set_value(st.effects.corner_radius);
            sh_s.set_value(st.effects.shadow);
            sync_c.set(false);
        });
    }

    gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_width(268)
        .child(&vbox)
        .build()
}

pub fn build_right_sidebar(core: &Rc<EditorCore>) -> gtk4::ScrolledWindow {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(12);
    vbox.set_margin_start(12);
    vbox.set_margin_end(12);
    vbox.set_size_request(256, -1);

    vbox.append(&section_heading("Stroke & Fill Color"));
    let color_grid = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .max_children_per_line(5)
        .column_spacing(6)
        .row_spacing(6)
        .build();

    for hex in PRESET_COLORS {
        let color = Color::from_hex_str(hex).unwrap_or(Color::WHITE);
        let btn = gtk4::Button::new();
        btn.set_size_request(30, 26);
        let swatch = gtk4::DrawingArea::new();
        swatch.set_content_width(22);
        swatch.set_content_height(18);
        swatch.set_draw_func(move |_, cr, w, h| {
            cr.set_source_rgba(color.r, color.g, color.b, 1.0);
            cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
            let _ = cr.fill();
        });
        btn.set_child(Some(&swatch));
        let c = core.clone();
        btn.connect_clicked(move |_| {
            c.mutate(ChangeKind::Annotations, |st| {
                st.creation_context.properties.stroke_color = color;
            });
            let _ = c.edit_selected("color", |item| {
                item.properties.stroke_color = color;
            });
        });
        color_grid.append(&btn);
    }
    vbox.append(&color_grid);

    let picker_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let custom_color_btn = gtk4::ColorDialogButton::new(Some(gtk4::ColorDialog::new()));
    custom_color_btn.set_rgba(&gdk_rgba(
        core.lock().creation_context.properties.stroke_color,
    ));
    {
        let c = core.clone();
        custom_color_btn.connect_rgba_notify(move |btn| {
            let color = color_from_rgba(&btn.rgba());
            c.mutate(ChangeKind::Annotations, |st| {
                st.creation_context.properties.stroke_color = color;
            });
            let _ = c.edit_selected("custom_color", |item| {
                item.properties.stroke_color = color;
            });
        });
    }
    let eyedrop_btn = gtk4::Button::with_label("Eyedropper");
    {
        let c = core.clone();
        let cb_btn = custom_color_btn.clone();
        eyedrop_btn.connect_clicked(move |_| {
            let c2 = c.clone();
            let cb_btn2 = cb_btn.clone();
            c.start_eyedropper(move |sampled| {
                cb_btn2.set_rgba(&gdk_rgba(sampled));
                c2.mutate(ChangeKind::Annotations, |st| {
                    st.creation_context.properties.stroke_color = sampled;
                });
                let _ = c2.edit_selected("eyedropper", |item| {
                    item.properties.stroke_color = sampled;
                });
            });
        });
    }
    let fav_btn = gtk4::Button::with_label("★ Save");
    let custom_swatch_box = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .max_children_per_line(6)
        .column_spacing(4)
        .row_spacing(4)
        .build();
    rebuild_palette_swatches(&custom_swatch_box, core);
    {
        let c = core.clone();
        let sw_box = custom_swatch_box.clone();
        fav_btn.connect_clicked(move |_| {
            let color = c.lock().creation_context.properties.stroke_color;
            let _ = c.ctx.prefs_store.update(|p| {
                let mut store = AnnotateColorPaletteStore::from_preferences(
                    &p.annotate.custom_colors,
                    &p.annotate.favorite_colors_by_role,
                );
                store.add_color(color);
                store.add_favorite(color, AnnotateColorRole::AnnotationStroke);
                let (custom, favs) = store.to_preferences();
                p.annotate.custom_colors = custom;
                p.annotate.favorite_colors_by_role = favs;
            });
            rebuild_palette_swatches(&sw_box, &c);
        });
    }
    picker_row.append(&custom_color_btn);
    picker_row.append(&eyedrop_btn);
    picker_row.append(&fav_btn);
    vbox.append(&picker_row);
    vbox.append(&custom_swatch_box);

    // Stroke Width, Font Size, Opacity
    let syncing = Rc::new(Cell::new(false));
    let stroke_row = slider_row("Stroke", 1.0, 28.0, 1.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Annotations, |st| {
                    st.creation_context.properties.stroke_width = v;
                });
                let _ = c.edit_selected("stroke_width", |item| item.properties.stroke_width = v);
            }
        }
    });
    let font_row = slider_row("Text Size", 10.0, 96.0, 1.0, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Annotations, |st| {
                    st.creation_context.properties.font_size = v;
                });
                let _ = c.edit_selected("font_size", |item| item.properties.font_size = v);
            }
        }
    });
    let opacity_row = slider_row("Opacity", 0.1, 1.0, 0.05, {
        let c = core.clone();
        let s = syncing.clone();
        move |v| {
            if !s.get() {
                c.mutate(ChangeKind::Annotations, |st| {
                    st.creation_context.properties.opacity = v;
                });
                let _ = c.edit_selected("opacity", |item| item.properties.opacity = v);
            }
        }
    });
    vbox.append(&stroke_row.0);
    vbox.append(&font_row.0);
    vbox.append(&opacity_row.0);

    // Arrange / Layer controls
    vbox.append(&section_heading("Selection & Layers"));
    let arrange_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
    for (lbl, act) in [
        ("Front", AnnotationArrangeAction::BringToFront),
        ("Back", AnnotationArrangeAction::SendToBack),
        ("Dup", AnnotationArrangeAction::BringForward),
    ] {
        let b = gtk4::Button::with_label(lbl);
        let c = core.clone();
        if lbl == "Dup" {
            b.connect_clicked(move |_| c.duplicate_selection());
        } else {
            b.connect_clicked(move |_| c.arrange(act));
        }
        arrange_row.append(&b);
    }
    let del_btn = gtk4::Button::with_label("Del");
    {
        let c = core.clone();
        del_btn.connect_clicked(move |_| c.delete_selection());
    }
    arrange_row.append(&del_btn);
    vbox.append(&arrange_row);

    // Searchable Emoji Stamps
    vbox.append(&section_heading("Emoji Stamps"));
    let emoji_search = gtk4::SearchEntry::builder()
        .placeholder_text("Search emoji stamps…")
        .build();
    let emoji_grid = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .max_children_per_line(6)
        .column_spacing(4)
        .row_spacing(4)
        .build();
    populate_emoji_grid(&emoji_grid, core, "");
    {
        let c = core.clone();
        let grid = emoji_grid.clone();
        emoji_search.connect_search_changed(move |entry| {
            populate_emoji_grid(&grid, &c, entry.text().as_str());
        });
    }
    vbox.append(&emoji_search);
    vbox.append(&emoji_grid);

    // Smart Tools: Crop, Sensitive Redaction, OCR + Translate, AI Describe
    vbox.append(&section_heading("Smart Tools & AI"));
    let crop_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let crop_btn = gtk4::Button::with_label("Toggle Crop");
    {
        let c = core.clone();
        crop_btn.connect_clicked(move |_| {
            let cur = c.tool();
            c.set_tool(if cur == AnnotationToolType::Crop {
                AnnotationToolType::Selection
            } else {
                AnnotationToolType::Crop
            });
        });
    }
    let redact_btn = gtk4::Button::with_label("Auto Redact");
    {
        let c = core.clone();
        redact_btn.connect_clicked(move |_| {
            let Ok(img) = c.export_image() else {
                return;
            };
            let models_dir = c.ctx.paths.models_dir();
            let models_dir_bg = models_dir.clone();
            c.set_status(Some("Scanning for sensitive text...".into()));
            let c2 = c.clone();
            run_blocking(
                move || -> anyhow::Result<snapshotty_media::ocr::OcrResult> {
                    let dyn_img = image::DynamicImage::ImageRgba8(img);
                    OcrService::recognize_layout(&dyn_img, None, Some(&models_dir_bg))
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
                move |res| {
                    c2.set_status(None);
                    if let Ok(ocr) = res {
                        let categories = [
                            SensitiveCategory::Emails,
                            SensitiveCategory::Credentials,
                            SensitiveCategory::PaymentCards,
                            SensitiveCategory::PhoneNumbers,
                            SensitiveCategory::Urls,
                        ];
                        let report = c2.mutate(ChangeKind::Annotations, |st| {
                            let blur = st.creation_context.blur_type;
                            st.apply_sensitive_redaction(
                                &ocr.words,
                                &ocr.lines,
                                &categories,
                                blur,
                                Some(&models_dir),
                            )
                        });
                        c2.ctx.dispatch(AppAction::ShowToast {
                            title: "Auto-redaction complete".into(),
                            body: Some(format!("Added {} redaction mask(s)", report.region_count)),
                            is_error: false,
                        });
                    }
                },
            );
        });
    }
    crop_row.append(&crop_btn);
    crop_row.append(&redact_btn);
    vbox.append(&crop_row);

    let ai_out = gtk4::Label::new(Some("AI / OCR output appears here"));
    ai_out.set_wrap(true);
    ai_out.set_xalign(0.0);
    ai_out.set_selectable(true);
    ai_out.add_css_class("snapshotty-muted");

    let ai_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    let ocr_btn = gtk4::Button::with_label("OCR");
    let trans_btn = gtk4::Button::with_label("Translate");
    let ai_btn = gtk4::Button::with_label("AI Describe");
    {
        let c = core.clone();
        let out = ai_out.clone();
        ocr_btn.connect_clicked(move |_| {
            let Ok(img) = c.export_image() else {
                return;
            };
            c.set_status(Some("Running OCR...".into()));
            let ctx = c.ctx.clone();
            let c_done = c.clone();
            let out2 = out.clone();
            run_blocking(
                move || {
                    let dyn_img = image::DynamicImage::ImageRgba8(img);
                    let prefs = ctx.prefs();
                    let cfg = OcrProviderConfig::from_selection(
                        &prefs.ocr_translate.ocr_selected_model,
                        &prefs.ocr_translate.ocr_custom_models,
                        |id| {
                            ctx.secrets
                                .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                                .ok()
                                .flatten()
                        },
                        Some(ctx.paths.models_dir()),
                    );
                    OcrService::recognize_with_content_type(
                        &dyn_img,
                        None,
                        OcrContentType::InterfaceText,
                        &cfg,
                        false,
                    )
                    .ok()
                    .map(|r| r.text)
                    .unwrap_or_default()
                },
                move |txt| {
                    c_done.set_status(None);
                    out2.set_text(if txt.trim().is_empty() {
                        "No text recognized"
                    } else {
                        &txt
                    });
                },
            );
        });
    }
    {
        let c = core.clone();
        let out = ai_out.clone();
        trans_btn.connect_clicked(move |_| {
            let txt = out.text().to_string();
            if txt.trim().is_empty() {
                return;
            }
            let ctx = c.ctx.clone();
            let out2 = out.clone();
            run_blocking(
                move || {
                    let prefs = ctx.prefs();
                    let target = prefs
                        .ocr_translate
                        .translate_target_language
                        .as_deref()
                        .unwrap_or("en");
                    let engine = TranslationEngineSelection::from_persisted(
                        &prefs.ocr_translate.translate_selected_engine,
                    );
                    let key = match &engine {
                        TranslationEngineSelection::Custom(id) => ctx
                            .secrets
                            .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                            .ok()
                            .flatten(),
                        TranslationEngineSelection::Builtin => None,
                    };
                    TranslationEngineResolver::translate_text(
                        &txt,
                        target,
                        &engine,
                        &prefs.ocr_translate.ocr_custom_models,
                        key.as_deref(),
                    )
                    .map(|r| r.translated_text)
                    .unwrap_or_else(|e| format!("Translation error: {e}"))
                },
                move |res| out2.set_text(&res),
            );
        });
    }
    {
        let c = core.clone();
        let out = ai_out.clone();
        ai_btn.connect_clicked(move |_| {
            let Ok(img) = c.export_image() else {
                return;
            };
            let ctx = c.ctx.clone();
            let out2 = out.clone();
            run_blocking(
                move || {
                    let prefs = ctx.prefs();
                    let sel = AgentProviderSelection::from_persisted(&prefs.annotate.ai_provider);
                    let prov = AgentProviderResolver::resolve(
                        &sel,
                        &prefs.annotate,
                        &prefs.ocr_translate.ocr_custom_models,
                        |id| {
                            ctx.secrets
                                .get("snapshotty.ai", &format!("ai_endpoint:{id}"))
                                .ok()
                                .flatten()
                        },
                        &ctx.agent_bridge,
                        &ctx.paths,
                        &ctx.endpoint_caps,
                        None,
                    );
                    let Ok(p) = prov else {
                        return "No AI provider configured".to_string();
                    };
                    let runner = AiDescribeRunner::new();
                    let mut consent = ctx
                        .agent_consent
                        .read()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    runner
                        .run_interactive(
                            &*p,
                            &img,
                            "Describe and analyze this screenshot concisely.",
                            &mut consent,
                            |_, _| true,
                        )
                        .unwrap_or_else(|e| format!("AI error: {e}"))
                },
                move |res| out2.set_text(&res),
            );
        });
    }

    ai_row.append(&ocr_btn);
    ai_row.append(&trans_btn);
    ai_row.append(&ai_btn);
    vbox.append(&ai_row);
    vbox.append(&ai_out);

    {
        let c = core.clone();
        let s1 = stroke_row.1.clone();
        let f1 = font_row.1.clone();
        let o1 = opacity_row.1.clone();
        let sync_c = syncing.clone();
        core.add_listener(move |_| {
            sync_c.set(true);
            let st = c.lock();
            s1.set_value(st.creation_context.properties.stroke_width);
            f1.set_value(st.creation_context.properties.font_size);
            o1.set_value(st.creation_context.properties.opacity);
            sync_c.set(false);
        });
    }

    gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .min_content_width(272)
        .child(&vbox)
        .build()
}

fn rebuild_palette_swatches(grid: &gtk4::FlowBox, core: &Rc<EditorCore>) {
    while let Some(ch) = grid.first_child() {
        grid.remove(&ch);
    }
    let prefs = core.ctx.prefs();
    let store = AnnotateColorPaletteStore::from_preferences(
        &prefs.annotate.custom_colors,
        &prefs.annotate.favorite_colors_by_role,
    );
    let mut colors = store
        .favorites_for(AnnotateColorRole::AnnotationStroke)
        .to_vec();
    for c in store.custom_colors {
        if !colors.contains(&c) {
            colors.push(c);
        }
    }
    for color in colors {
        let btn = gtk4::Button::new();
        btn.set_size_request(26, 22);
        btn.set_tooltip_text(Some(&color.to_hex_alpha()));
        let swatch = gtk4::DrawingArea::new();
        swatch.set_content_width(18);
        swatch.set_content_height(14);
        swatch.set_draw_func(move |_, cr, w, h| {
            cr.set_source_rgba(color.r, color.g, color.b, color.a);
            cr.rectangle(0.0, 0.0, f64::from(w), f64::from(h));
            let _ = cr.fill();
        });
        btn.set_child(Some(&swatch));
        let c_core = core.clone();
        btn.connect_clicked(move |_| {
            c_core.mutate(ChangeKind::Annotations, |st| {
                st.creation_context.properties.stroke_color = color;
            });
            let _ = c_core.edit_selected("palette_color", |item| {
                item.properties.stroke_color = color;
            });
        });
        grid.append(&btn);
    }
}

fn populate_emoji_grid(grid: &gtk4::FlowBox, core: &Rc<EditorCore>, query: &str) {
    while let Some(ch) = grid.first_child() {
        grid.remove(&ch);
    }
    for entry in AnnotateEmojiCatalog::search(query) {
        let btn = gtk4::Button::with_label(entry.glyph);
        btn.set_tooltip_text(Some(entry.keywords));
        let glyph = entry.glyph.to_string();
        let c = core.clone();
        btn.connect_clicked(move |_| {
            let g = glyph.clone();
            c.set_tool(AnnotationToolType::Stamp);
            c.mutate(ChangeKind::Annotations, |st| {
                st.creation_context.stamp =
                    Some(StampAnnotation::new(StampContent::Emoji(g), false));
            });
        });
        grid.append(&btn);
    }
}

fn populate_presets(container: &gtk4::Box, core: &Rc<EditorCore>) {
    while let Some(ch) = container.first_child() {
        container.remove(&ch);
    }
    let presets = core.ctx.canvas_presets.load_presets();
    for preset in presets {
        let b = gtk4::Button::with_label(&preset.name);
        let eff: CanvasEffects = preset.payload.to_canvas_effects();
        let c = core.clone();
        b.connect_clicked(move |_| {
            let eff_c = eff.clone();
            c.mutate(ChangeKind::Base, |st| st.effects = eff_c);
        });
        container.append(&b);
    }
}

fn section_heading(text: &str) -> gtk4::Label {
    let lbl = gtk4::Label::new(Some(text));
    lbl.add_css_class("snapshotty-section-heading");
    lbl.set_xalign(0.0);
    lbl
}

fn slider_row(
    label: &str,
    min: f64,
    max: f64,
    step: f64,
    on_change: impl Fn(f64) + 'static,
) -> (gtk4::Box, gtk4::Scale) {
    let box_v = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let lbl = gtk4::Label::new(Some(label));
    lbl.set_xalign(0.0);
    lbl.add_css_class("snapshotty-muted");
    let scale = gtk4::Scale::with_range(gtk4::Orientation::Horizontal, min, max, step);
    scale.set_draw_value(true);
    scale.set_value_pos(gtk4::PositionType::Right);
    scale.connect_value_changed(move |s| on_change(s.value()));
    box_v.append(&lbl);
    box_v.append(&scale);
    (box_v, scale)
}
