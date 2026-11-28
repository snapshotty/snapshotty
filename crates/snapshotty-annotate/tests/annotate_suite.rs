use std::collections::HashMap;

use image::{Rgba, RgbaImage};
use snapshotty_annotate::{
    AnnotateAutoTranslateLayout, AnnotateCutOutTransform, AnnotateExporter,
    AnnotateImageAdjustmentRenderer, AnnotateImageRotation, AnnotateRenderSnapshot,
    AnnotateSensitiveRedactionService, AnnotateState, AnnotateTextSnapping,
    AnnotateTranslationStyleSampler, AnnotationArrangeAction, AnnotationCreationContext,
    AnnotationFactory, AnnotationItem, AnnotationKind, AnnotationProperties, AnnotationSessionData,
    AnnotationSessionStore, ArrowEndpointStyle, ArrowGeometry, ArrowStyle, ArrowType,
    AspectRatioOption, AspectRatioOrientation, BUNDLED_WALLPAPERS, BackgroundStyle, BlurType,
    BlurredBackgroundEffect, CanvasEffects, CanvasPreset, CanvasPresetPayload, CanvasPresetStore,
    CombineDropEdge, CombineDropResolver, CombineDropResult, CombineImagesLayout, CombineSnapping,
    CropContentAnalyzer, CutOutMode, CutOutOrientation, GradientPreset, ImageAdjustments,
    ImageAlignment, ImageFilterPreset, ImageFlipAxis, ImageRotationDirection, LineDashStyle,
    MagnifierGeometry, MagnifierShape, MeasureGeometry, MockupPreset, PersistedAnnotationSession,
    PersistedFileSignature, StampAnnotation, StampContent, StampImage, StampSticker, TextStyle,
    TranslatedTextBlock, TranslationCoverStyle, TranslationTextAlignment, WatermarkStyle,
    render_background_and_frame,
};
use snapshotty_config::AnnotationToolType;
use snapshotty_core::{Color, Point, Rect, Size};
use snapshotty_measure::{MeasureAxis, MeasureUnit};
use snapshotty_media::{OcrLine, OcrTextBlock, OcrWord, SensitiveCategory};
use uuid::Uuid;

fn make_patterned_rgba(width: u32, height: u32) -> RgbaImage {
    let mut img = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let r = ((x * 5 + y * 2) % 255) as u8;
            let g = ((x * 2 + y * 7) % 255) as u8;
            let b = ((x * 3 + y * 11 + 80) % 255) as u8;
            img.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    img
}

fn has_non_transparent_pixels(img: &RgbaImage) -> bool {
    img.pixels().any(|p| p[3] > 0)
}

fn image_diff_sum(a: &RgbaImage, b: &RgbaImage) -> u64 {
    assert_eq!(a.dimensions(), b.dimensions());
    a.as_raw()
        .iter()
        .zip(b.as_raw().iter())
        .map(|(&x, &y)| (i32::from(x) - i32::from(y)).unsigned_abs() as u64)
        .sum()
}

#[test]
fn all_19_tools_and_annotation_types_render_to_non_empty_rgba() {
    let all_19_tools = [
        AnnotationToolType::Selection,
        AnnotationToolType::Crop,
        AnnotationToolType::CutOut,
        AnnotationToolType::Rectangle,
        AnnotationToolType::FilledRectangle,
        AnnotationToolType::Oval,
        AnnotationToolType::Arrow,
        AnnotationToolType::Line,
        AnnotationToolType::Text,
        AnnotationToolType::Highlighter,
        AnnotationToolType::Blur,
        AnnotationToolType::Spotlight,
        AnnotationToolType::Counter,
        AnnotationToolType::Watermark,
        AnnotationToolType::Pencil,
        AnnotationToolType::Measure,
        AnnotationToolType::Magnifier,
        AnnotationToolType::Stamp,
        AnnotationToolType::Mockup,
    ];
    assert_eq!(all_19_tools.len(), 19);

    let source = make_patterned_rgba(320, 240);
    let mut ctx = AnnotationCreationContext {
        active_annotation_bounds: Rect::new(0.0, 0.0, 320.0, 240.0),
        ..AnnotationCreationContext::default()
    };

    // Exercise factory creation across all 19 tools
    let mut created = Vec::new();
    for tool in all_19_tools {
        let path = vec![
            Point::new(30.0, 30.0),
            Point::new(70.0, 50.0),
            Point::new(110.0, 75.0),
        ];
        ctx.counter_value = 4;
        if let Some(item) = AnnotationFactory::create(
            tool,
            Point::new(30.0, 30.0),
            Point::new(150.0, 110.0),
            &path,
            &ctx,
        ) {
            assert_eq!(item.kind.tool_type(), tool);
            created.push(item);
        }
    }
    // Selection, Crop, CutOut, Text, Measure, Mockup are mode/click/scan-driven tools;
    // the 13 drag-drawn tools return items from AnnotationFactory::create.
    assert_eq!(created.len(), 13);

    // Add the remaining item kinds (EmbeddedImage & Translation), curved/outlined/tapered arrows,
    // label & callout text bubbles, magnifier callout, counter with pointer, and rotated item.
    let emb_id = Uuid::new_v4();
    let mut embedded_images = HashMap::new();
    embedded_images.insert(emb_id, make_patterned_rgba(64, 48));

    let mut rotated_rect = AnnotationItem::new(
        AnnotationKind::Rectangle,
        Rect::new(180.0, 40.0, 60.0, 40.0),
        AnnotationProperties {
            rotation_degrees: 30.0,
            line_style: LineDashStyle::Dashed,
            corner_radius: 8.0,
            ..AnnotationProperties::default()
        },
    );
    rotated_rect.properties.stroke_color = Color::from_hex_u32(0x22C55E);
    created.push(rotated_rect);

    created.push(AnnotationItem::new(
        AnnotationKind::EmbeddedImage(emb_id),
        Rect::new(200.0, 120.0, 80.0, 60.0),
        AnnotationProperties::default(),
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Translation(TranslatedTextBlock {
            source_text: "Hello".to_string(),
            translated_text: "Bonjour monde".to_string(),
            source_language: None,
            target_language: "fr".to_string(),
            cover: TranslationCoverStyle::Frosted,
            alignment: TranslationTextAlignment::Center,
            is_bold: true,
            is_font_size_manual: true,
            base_font_size: 14.0,
            group_id: Uuid::new_v4(),
        }),
        Rect::new(20.0, 170.0, 130.0, 40.0),
        AnnotationProperties {
            fill_color: Color::WHITE,
            stroke_color: Color::BLACK,
            font_size: 14.0,
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Arrow(ArrowGeometry::new(
            Point::new(20.0, 20.0),
            Point::new(220.0, 180.0),
            ArrowStyle::CurvedRight,
            None,
            ArrowType::Outlined,
            ArrowEndpointStyle::Dot,
            ArrowEndpointStyle::FilledArrow,
        )),
        Rect::new(20.0, 20.0, 200.0, 160.0),
        AnnotationProperties {
            line_style: LineDashStyle::Dotted,
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Text("Callout!".to_string()),
        Rect::new(80.0, 120.0, 100.0, 38.0),
        AnnotationProperties {
            text_style: TextStyle::Callout,
            callout_tail_target: Some(Point::new(40.0, 200.0)),
            fill_color: Color::from_hex_u32(0xFDE047),
            stroke_color: Color::BLACK,
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Magnifier(MagnifierGeometry::new(
            Rect::new(190.0, 140.0, 72.0, 72.0),
            Point::new(80.0, 80.0),
            2.5,
            MagnifierShape::Circle,
            true,
            true,
        )),
        Rect::new(190.0, 140.0, 72.0, 72.0),
        AnnotationProperties {
            stroke_color: Color::WHITE,
            stroke_width: 3.0,
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Counter(7),
        Rect::new(150.0, 20.0, 30.0, 30.0),
        AnnotationProperties {
            counter_arrow_target: Some(Point::new(110.0, 60.0)),
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Watermark("Snapshotty".to_string()),
        Rect::new(0.0, 0.0, 320.0, 240.0),
        AnnotationProperties {
            watermark_style: WatermarkStyle::Tiled,
            opacity: 0.3,
            ..AnnotationProperties::default()
        },
    ));

    created.push(AnnotationItem::new(
        AnnotationKind::Measurement(MeasureGeometry::r#box(
            Rect::new(40.0, 40.0, 80.0, 50.0),
            Size::new(1.0, 1.0),
            MeasureUnit::Pixels,
        )),
        Rect::new(40.0, 40.0, 80.0, 50.0),
        AnnotationProperties::default(),
    ));

    // Spotlight renders through clear-blend union overlay
    created.push(AnnotationItem::new(
        AnnotationKind::Spotlight,
        Rect::new(50.0, 50.0, 90.0, 60.0),
        AnnotationProperties {
            spotlight_opacity: 0.55,
            ..AnnotationProperties::default()
        },
    ));

    let mut snap = AnnotateRenderSnapshot::new(source);
    snap.annotations = created;
    snap.embedded_images = embedded_images;
    let rendered = AnnotateExporter::render_final_image(&snap).expect("export final image");
    assert_eq!(rendered.dimensions(), (320, 240));
    assert!(has_non_transparent_pixels(&rendered));

    // Also render each item individually onto its own canvas to guarantee none errors or blanks out
    for (idx, item) in snap.annotations.iter().enumerate() {
        let mut single = AnnotateRenderSnapshot::new(make_patterned_rgba(320, 240));
        single.embedded_images = snap.embedded_images.clone();
        single.annotations = vec![item.clone()];
        let out = AnnotateExporter::render_final_image(&single)
            .unwrap_or_else(|e| panic!("item #{idx} ({:?}) failed to render: {e}", item.kind));
        assert!(has_non_transparent_pixels(&out));
    }
}

#[test]
fn all_8_blur_and_redaction_filters_modify_region_distinctly() {
    assert_eq!(BlurType::ALL.len(), 8);
    let source = make_patterned_rgba(200, 140);
    let region = Rect::new(30.0, 20.0, 120.0, 90.0);

    let mut outputs = Vec::new();
    for &blur_type in &BlurType::ALL {
        let mut snap = AnnotateRenderSnapshot::new(source.clone());
        let item = AnnotationItem::new(
            AnnotationKind::Blur(blur_type),
            region,
            AnnotationProperties {
                stroke_width: 24.0,
                corner_radius: 6.0,
                ..AnnotationProperties::default()
            },
        );
        snap.annotations.push(item);
        let out = AnnotateExporter::render_final_image(&snap).expect("blur render");
        assert!(
            image_diff_sum(&source, &out) > 1000,
            "blur {:?} did not modify pixels",
            blur_type
        );
        outputs.push((blur_type, out));
    }

    // Every pair of blur filters should produce distinct output
    for i in 0..outputs.len() {
        for j in (i + 1)..outputs.len() {
            let diff = image_diff_sum(&outputs[i].1, &outputs[j].1);
            assert!(
                diff > 100,
                "blur {:?} and {:?} produced nearly identical output",
                outputs[i].0,
                outputs[j].0
            );
        }
    }
}

#[test]
fn all_27_stickers_emoji_and_image_stamps_render_with_die_cut_shadow() {
    assert_eq!(StampSticker::ALL.len(), 27);
    let source = RgbaImage::from_pixel(240, 240, Rgba([40, 60, 90, 255]));

    for &sticker in &StampSticker::ALL {
        let stamp = StampAnnotation::new(StampContent::Sticker(sticker), true);
        let bounds =
            StampAnnotation::bounds_for_size(&stamp.content, 120.0, Point::new(120.0, 120.0));
        let item = AnnotationItem::new(
            AnnotationKind::Stamp(stamp),
            bounds,
            AnnotationProperties::default(),
        );
        let mut snap = AnnotateRenderSnapshot::new(source.clone());
        snap.annotations.push(item);
        let out = AnnotateExporter::render_final_image(&snap).expect("render sticker");
        assert!(
            image_diff_sum(&source, &out) > 5000,
            "sticker {:?} failed to draw",
            sticker
        );
        // Sticker die-cut adds white border pixels cleanly above pure background
        let center_px = out.get_pixel(120, 120);
        assert_ne!(*center_px, Rgba([40, 60, 90, 255]));
    }

    // Unicode emoji stamp
    let emoji_stamp = StampAnnotation::new(StampContent::Emoji("🔥".to_string()), true);
    let bounds =
        StampAnnotation::bounds_for_size(&emoji_stamp.content, 96.0, Point::new(120.0, 120.0));
    let mut snap = AnnotateRenderSnapshot::new(source.clone());
    snap.annotations.push(AnnotationItem::new(
        AnnotationKind::Stamp(emoji_stamp),
        bounds,
        AnnotationProperties::default(),
    ));
    let out_emoji = AnnotateExporter::render_final_image(&snap).expect("render emoji");
    assert!(image_diff_sum(&source, &out_emoji) > 2000);

    // Custom PNG StampImage resized cleanly <= 1024px
    let large_png_src = make_patterned_rgba(1400, 700);
    let stamp_img = StampImage::from_rgba_image(&large_png_src).expect("stamp image encode");
    assert!(stamp_img.pixel_size.width <= 1024.0);
    assert!(stamp_img.pixel_size.height <= 1024.0);
    let mut snap2 = AnnotateRenderSnapshot::new(source.clone());
    snap2.annotations.push(AnnotationItem::new(
        AnnotationKind::Stamp(StampAnnotation::new(StampContent::Image(stamp_img), true)),
        Rect::new(60.0, 80.0, 120.0, 60.0),
        AnnotationProperties::default(),
    ));
    let out_img = AnnotateExporter::render_final_image(&snap2).expect("render stamp image");
    assert!(image_diff_sum(&source, &out_img) > 5000);
}

#[test]
fn background_gradients_blur_effects_presets_and_3d_mockups() {
    assert_eq!(GradientPreset::ALL.len(), 8);
    assert_eq!(BlurredBackgroundEffect::ALL.len(), 4);
    assert_eq!(MockupPreset::ALL.len(), 8);
    assert_eq!(BUNDLED_WALLPAPERS.len(), 12);

    let source = make_patterned_rgba(180, 120);

    for &preset in &GradientPreset::ALL {
        let effects = CanvasEffects {
            background: BackgroundStyle::Gradient(preset),
            padding: 24.0,
            inset: 8.0,
            shadow: 0.5,
            corner_radius: 12.0,
            aspect_ratio: AspectRatioOption::Ratio16x9,
            orientation: AspectRatioOrientation::Horizontal,
            alignment: ImageAlignment::BottomRight,
            ..CanvasEffects::default()
        };
        let framed = render_background_and_frame(&source, &effects, None).expect("gradient frame");
        assert!(framed.width() > source.width());
        assert!(framed.height() > source.height());
        let ratio = f64::from(framed.width()) / f64::from(framed.height());
        assert!((ratio - 16.0 / 9.0).abs() < 0.08);
    }

    // Blurred wallpaper effect using a temporary image file
    let tmp = tempfile::tempdir().expect("tempdir");
    let wallpaper_path = tmp.path().join("wall.png");
    make_patterned_rgba(320, 240)
        .save(&wallpaper_path)
        .expect("save wallpaper");

    for &blur_fx in &BlurredBackgroundEffect::ALL {
        let effects = CanvasEffects {
            background: BackgroundStyle::Blurred(wallpaper_path.clone()),
            is_blurred_background_enabled: true,
            blur_effect: blur_fx,
            padding: 32.0,
            ..CanvasEffects::default()
        };
        assert!(effects.is_blurred_background_active());
        let framed = render_background_and_frame(&source, &effects, None).expect("blurred frame");
        assert!(has_non_transparent_pixels(&framed));
    }

    // 3D Mockup transforms across all 8 presets
    for &mockup_preset in &MockupPreset::ALL {
        let tr = mockup_preset.to_transform(0.35);
        let effects = CanvasEffects {
            background: BackgroundStyle::SolidColor(Color::from_hex_u32(0x0F172A)),
            padding: tr.padding,
            shadow: tr.shadow,
            corner_radius: 10.0,
            ..CanvasEffects::default()
        };
        let out = render_background_and_frame(&source, &effects, Some(&tr)).expect("mockup frame");
        assert!(has_non_transparent_pixels(&out));
    }

    // CanvasPresetStore persistence round-trip
    let store_path = tmp.path().join("canvas-presets.json");
    let store = CanvasPresetStore::new(store_path);
    let payload = CanvasPresetPayload::from_effects(&CanvasEffects {
        background: BackgroundStyle::Gradient(GradientPreset::BluePurple),
        padding: 40.0,
        ..CanvasEffects::default()
    });
    let preset = CanvasPreset::new("Ocean Hero", payload.clone());
    store
        .save_presets(std::slice::from_ref(&preset))
        .expect("save preset store");
    store
        .save_default_preset_id(Some(preset.id))
        .expect("save default preset id");
    let reloaded = store.load_presets();
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].name, "Ocean Hero");
    assert!(reloaded[0].payload.approximately_equals(&payload, 1e-6));
    assert_eq!(store.load_default_preset_id(&reloaded), Some(preset.id));
}

#[test]
fn all_15_filter_presets_and_14_sliders_preserve_alpha_and_make_thumbnail() {
    assert_eq!(ImageFilterPreset::ALL.len(), 15);
    assert!(ImageAdjustments::IDENTITY.is_identity());

    // Build an image with translucent edges to verify alpha preservation
    let mut source = make_patterned_rgba(240, 160);
    for y in 0..20 {
        for x in 0..240 {
            let p = source.get_pixel_mut(x, y);
            p[3] = 96;
        }
    }

    // Identity fast-path preserves exact pixels
    let id_out = AnnotateImageAdjustmentRenderer::apply(&source, &ImageAdjustments::IDENTITY);
    assert_eq!(id_out.as_raw(), source.as_raw());

    for &preset in &ImageFilterPreset::ALL {
        let adj = ImageAdjustments {
            preset,
            preset_intensity: 85.0,
            ..ImageAdjustments::default()
        };
        let out = AnnotateImageAdjustmentRenderer::apply(&source, &adj);
        assert_eq!(out.dimensions(), source.dimensions());
        assert_eq!(out.get_pixel(5, 5)[3], 96);
        if preset != ImageFilterPreset::None {
            assert!(
                image_diff_sum(&source, &out) > 1000,
                "preset {:?} did not alter image",
                preset
            );
        }
    }

    // Exercise all 14 sliders clamped (-100..=100, sharpness 0..=100, preset_intensity 0..=100)
    let extreme = ImageAdjustments {
        exposure: 150.0,
        brightness: 30.0,
        contrast: 40.0,
        highlights: -40.0,
        shadows: 50.0,
        whites: 30.0,
        blacks: -30.0,
        temperature: 40.0,
        tint: -20.0,
        saturation: 50.0,
        vibrance: 60.0,
        clarity: 70.0,
        sharpness: 80.0,
        vignette: 60.0,
        preset: ImageFilterPreset::Warm,
        preset_intensity: 150.0,
    }
    .clamped();
    assert!(!extreme.is_identity());
    assert!((extreme.exposure - 100.0).abs() < 1e-9);
    assert!((extreme.preset_intensity - 100.0).abs() < 1e-9);

    let slider_out = AnnotateImageAdjustmentRenderer::apply(&source, &extreme);
    assert_eq!(slider_out.get_pixel(5, 5)[3], 96);
    assert!(image_diff_sum(&source, &slider_out) > 5000);

    let thumb_small = AnnotateImageAdjustmentRenderer::make_thumbnail_base(
        &source,
        AnnotateImageAdjustmentRenderer::DEFAULT_THUMBNAIL_SIZE,
    );
    assert_eq!(thumb_small.dimensions(), (160, 160));
    let thumb_large = AnnotateImageAdjustmentRenderer::make_thumbnail_base(
        &make_patterned_rgba(400, 300),
        AnnotateImageAdjustmentRenderer::DEFAULT_THUMBNAIL_SIZE,
    );
    assert_eq!(
        thumb_large.dimensions(),
        (
            AnnotateImageAdjustmentRenderer::DEFAULT_THUMBNAIL_SIZE,
            AnnotateImageAdjustmentRenderer::DEFAULT_THUMBNAIL_SIZE
        )
    );
}

#[test]
fn auto_expand_canvas_crop_baseline_arrange_edge_selection_and_clipboard() {
    let source = make_patterned_rgba(200, 150);
    let mut state = AnnotateState::new(source);

    // 1. Auto-expand canvas + crop_baseline_footprints:
    // Item placed before crop gets captured in baseline -> after crop it does NOT auto-expand
    // until touched/moved or resized, while a brand new out-of-bounds item expands canvas.
    let rect_before_crop = AnnotationItem::new(
        AnnotationKind::Rectangle,
        Rect::new(10.0, 10.0, 120.0, 100.0),
        AnnotationProperties::default(),
    );
    let before_id = state.add_annotation(rect_before_crop);

    assert!(state.apply_crop(Rect::new(40.0, 40.0, 100.0, 80.0)));
    assert_eq!(state.auto_expanded_canvas_rect(), None);

    // Moving the baselined item out of crop changes its footprint from baseline -> triggers expansion
    assert!(state.move_annotation(before_id, -30.0, 0.0));
    let expanded = state
        .auto_expanded_canvas_rect()
        .expect("moving baselined item should expand canvas");
    assert!(expanded.min_x() < 40.0);

    // 2. Arrange (tiers + overlapping-aware Forward/Backward):
    state.clear_crop();
    let r1 = state.add_annotation(AnnotationItem::new(
        AnnotationKind::Rectangle,
        Rect::new(10.0, 10.0, 50.0, 50.0),
        AnnotationProperties::default(),
    ));
    let r2_non_overlap = state.add_annotation(AnnotationItem::new(
        AnnotationKind::Oval,
        Rect::new(120.0, 10.0, 50.0, 50.0),
        AnnotationProperties::default(),
    ));
    let r3_overlap = state.add_annotation(AnnotationItem::new(
        AnnotationKind::FilledRectangle,
        Rect::new(25.0, 20.0, 50.0, 50.0),
        AnnotationProperties::default(),
    ));
    state.select_single(Some(r1));
    assert!(state.arrange_selection(AnnotationArrangeAction::BringForward));
    let pos_r1 = state.annotations.iter().position(|a| a.id == r1).unwrap();
    let pos_r3 = state
        .annotations
        .iter()
        .position(|a| a.id == r3_overlap)
        .unwrap();
    assert!(pos_r1 > pos_r3);
    let _ = r2_non_overlap;

    // 3. Edge-click selection while drawing tool active:
    // Center of r1 is empty inside Rectangle, only edge band selects; opaque FilledRectangle occludes below
    state.select_single(Some(r3_overlap));
    state.arrange_selection(AnnotationArrangeAction::BringToFront);
    let center_of_filled = Point::new(50.0, 45.0);
    // Point on edge of FilledRectangle hits FilledRectangle
    assert_eq!(
        state.hit_test_annotation_edge(Point::new(25.0, 45.0), 4.0),
        Some(r3_overlap)
    );
    // Interior of FilledRectangle returns None for edge-click (occluding items underneath)
    assert_eq!(state.hit_test_annotation_edge(center_of_filled, 4.0), None);

    // 4. Copy / Paste / Duplicate (+10pt offset)
    state.select_single(Some(r1));
    let orig_bounds = state
        .annotations
        .iter()
        .find(|a| a.id == r1)
        .unwrap()
        .bounds;
    assert_eq!(state.duplicate_selected_annotations(), 1);
    let dup_id = state.selected_annotation_id.unwrap();
    let dup_bounds = state
        .annotations
        .iter()
        .find(|a| a.id == dup_id)
        .unwrap()
        .bounds;
    assert!((dup_bounds.x - (orig_bounds.x + 10.0)).abs() < 1e-6);
    assert!((dup_bounds.y - (orig_bounds.y + 10.0)).abs() < 1e-6);

    assert_eq!(state.copy_selected_annotations(), 1);
    assert_eq!(state.paste_from_clipboard(None), 1);

    // 5. CropContentAnalyzer auto-crop: uniform border around crisp central box
    let mut border_img = RgbaImage::from_pixel(200, 200, Rgba([240, 240, 240, 255]));
    for y in 40..160 {
        for x in 50..150 {
            border_img.put_pixel(x, y, Rgba([20, 30, 120, 255]));
        }
    }
    let mut crop_state = AnnotateState::new(border_img.clone());
    let detected = crop_state.auto_crop_to_content().expect("auto crop bounds");
    assert!(detected.width < 150.0 && detected.width >= 90.0);
    assert!(detected.height < 160.0 && detected.height >= 110.0);
    let profile =
        CropContentAnalyzer::edge_profile(&border_img, Size::new(200.0, 200.0), 1024).unwrap();
    assert!(!profile.vertical.is_empty());
    assert!(!profile.horizontal.is_empty());
}

#[test]
fn cutout_horizontal_and_vertical_shift_annotations_plus_rotate_flip_and_undo() {
    let source = make_patterned_rgba(200, 160);
    let mut state = AnnotateState::new(source);

    // Add annotations above, below, and to the right of cutout strips, plus a crop rect
    let top_id = state.add_annotation(AnnotationItem::new(
        AnnotationKind::Rectangle,
        Rect::new(20.0, 10.0, 40.0, 20.0),
        AnnotationProperties::default(),
    ));
    let bottom_id = state.add_annotation(AnnotationItem::new(
        AnnotationKind::Arrow(ArrowGeometry::new(
            Point::new(30.0, 120.0),
            Point::new(140.0, 140.0),
            ArrowStyle::Straight,
            None,
            ArrowType::Classic,
            ArrowEndpointStyle::None,
            ArrowEndpointStyle::Arrow,
        )),
        Rect::new(30.0, 120.0, 110.0, 20.0),
        AnnotationProperties::default(),
    ));
    state.crop_rect = Some(Rect::new(10.0, 10.0, 180.0, 140.0));

    // Horizontal Remove [y=50..80] (height 30)
    assert!(state.apply_cutout(
        Rect::new(0.0, 50.0, 200.0, 30.0),
        CutOutOrientation::Horizontal,
        CutOutMode::Remove,
    ));
    assert_eq!(state.source_image.dimensions(), (200, 130));
    let top_item = state.annotations.iter().find(|a| a.id == top_id).unwrap();
    assert!((top_item.bounds.y - 10.0).abs() < 1e-6);
    let bottom_item = state
        .annotations
        .iter()
        .find(|a| a.id == bottom_id)
        .unwrap();
    if let AnnotationKind::Arrow(ref geom) = bottom_item.kind {
        assert!((geom.start.y - 90.0).abs() < 1e-6);
        assert!((geom.end.y - 110.0).abs() < 1e-6);
    } else {
        panic!("expected Arrow");
    }
    let crop = state.crop_rect.unwrap();
    assert!((crop.height - 110.0).abs() < 1e-6);

    // Undo restores original dimensions and arrow coordinates
    assert!(state.undo());
    assert_eq!(state.source_image.dimensions(), (200, 160));
    assert!(state.redo());
    assert_eq!(state.source_image.dimensions(), (200, 130));
    assert!(state.undo());

    // Vertical Insert [x=60..80] (width 20)
    assert!(state.apply_cutout(
        Rect::new(60.0, 0.0, 20.0, 160.0),
        CutOutOrientation::Vertical,
        CutOutMode::Insert,
    ));
    assert_eq!(state.source_image.dimensions(), (220, 160));
    // Verify transparent gap pixels at x=65
    assert_eq!(state.source_image.get_pixel(65, 20)[3], 0);
    let bottom_after_v = state
        .annotations
        .iter()
        .find(|a| a.id == bottom_id)
        .unwrap();
    if let AnnotationKind::Arrow(ref geom) = bottom_after_v.kind {
        assert!((geom.start.x - 30.0).abs() < 1e-6);
        assert!((geom.end.x - 160.0).abs() < 1e-6);
    }

    // Verify helper for non-crossing strip is normalized
    assert!(
        AnnotateCutOutTransform::full_crossing_strip(
            Rect::new(0.0, 10.0, 50.0, 2.0),
            Size::new(200.0, 160.0),
            CutOutOrientation::Horizontal
        )
        .is_none()
    );

    // Rotate 90° Right & Flip Horizontal (including negation of rotation_degrees on rotatable items)
    let rot_text_id = state.add_annotation(AnnotationItem::new(
        AnnotationKind::Text("Note".to_string()),
        Rect::new(40.0, 20.0, 60.0, 24.0),
        AnnotationProperties {
            rotation_degrees: 25.0,
            ..AnnotationProperties::default()
        },
    ));
    let w_before = state.source_image.width();
    let h_before = state.source_image.height();
    state.rotate_image_90(ImageRotationDirection::Right);
    assert_eq!(state.source_image.dimensions(), (h_before, w_before));
    state.flip_image(ImageFlipAxis::Horizontal);
    let text_after_flip = state
        .annotations
        .iter()
        .find(|a| a.id == rot_text_id)
        .unwrap();
    assert!((text_after_flip.properties.rotation_degrees - (-25.0)).abs() < 1e-6);
    let _ = AnnotateImageRotation::flipped_point(
        Point::new(10.0, 20.0),
        Size::new(100.0, 50.0),
        ImageFlipAxis::Vertical,
    );
}

#[test]
fn combine_drop_resolver_snapping_and_beside_bounds() {
    let base_id = Uuid::new_v4();
    let layers = vec![(base_id, Rect::new(0.0, 0.0, 200.0, 100.0))];

    // 22% edge band on right side (x > 156) -> Stitch Right
    assert_eq!(
        CombineDropResolver::resolve_drop(Point::new(190.0, 50.0), &layers, true),
        Some(CombineDropResult::Stitch {
            anchor_id: base_id,
            edge: CombineDropEdge::Right
        })
    );
    // 22% edge band on top side -> Stitch Top
    assert_eq!(
        CombineDropResolver::resolve_drop(Point::new(100.0, 8.0), &layers, true),
        Some(CombineDropResult::Stitch {
            anchor_id: base_id,
            edge: CombineDropEdge::Top
        })
    );
    // Center -> Overlay
    assert_eq!(
        CombineDropResolver::resolve_drop(Point::new(100.0, 50.0), &layers, true),
        Some(CombineDropResult::Overlay {
            origin: Point::new(100.0, 50.0)
        })
    );
    // Center with allows_overlay=false -> Stitch to nearest edge
    assert!(matches!(
        CombineDropResolver::resolve_drop(Point::new(100.0, 40.0), &layers, false),
        Some(CombineDropResult::Stitch { .. })
    ));

    // Beside bounds preserves scale-down only and avoids occupied neighbors
    let anchor = Rect::new(0.0, 0.0, 200.0, 100.0);
    let placed = CombineImagesLayout::beside_bounds(
        Size::new(400.0, 200.0),
        CombineDropEdge::Right,
        anchor,
        16.0,
        &[anchor],
    );
    assert!((placed.x - 216.0).abs() < 1e-6);
    assert!((placed.height - 100.0).abs() < 1e-6);

    // CombineSnapping snaps dragged frame to 16pt gap & top alignment
    let snap = CombineSnapping::resolve(Rect::new(213.0, 3.0, 120.0, 100.0), &[anchor], 16.0, 8.0);
    assert!((snap.frame.x - 216.0).abs() < 1e-6);
    assert!((snap.frame.y - 0.0).abs() < 1e-6);
    assert!(snap.guide_x.is_some());
    assert!(snap.guide_y.is_some());
}

#[test]
fn highlighter_text_snapping_sensitive_redaction_and_translation_sampler() {
    let lines = vec![
        OcrLine {
            text: "Contact bob@example.com today".to_string(),
            bounds: Rect::new(20.0, 20.0, 260.0, 20.0),
            confidence: 0.99,
            words: vec![
                OcrWord {
                    text: "Contact".to_string(),
                    bounds: Rect::new(20.0, 20.0, 60.0, 20.0),
                    confidence: 0.99,
                },
                OcrWord {
                    text: "bob@example.com".to_string(),
                    bounds: Rect::new(86.0, 20.0, 130.0, 20.0),
                    confidence: 0.99,
                },
                OcrWord {
                    text: "today".to_string(),
                    bounds: Rect::new(222.0, 20.0, 58.0, 20.0),
                    confidence: 0.99,
                },
            ],
        },
        OcrLine {
            text: "Visit https://github.com/snapshotty/snapshotty for docs".to_string(),
            bounds: Rect::new(20.0, 48.0, 250.0, 20.0),
            confidence: 0.98,
            words: vec![
                OcrWord {
                    text: "Visit".to_string(),
                    bounds: Rect::new(20.0, 48.0, 40.0, 20.0),
                    confidence: 0.98,
                },
                OcrWord {
                    text: "https://github.com/snapshotty/snapshotty".to_string(),
                    bounds: Rect::new(66.0, 48.0, 140.0, 20.0),
                    confidence: 0.98,
                },
            ],
        },
    ];
    let blocks = vec![OcrTextBlock {
        text:
            "Contact bob@example.com today\nVisit https://github.com/snapshotty/snapshotty for docs"
                .to_string(),
        bounds: Rect::new(20.0, 20.0, 260.0, 48.0),
        row_bounds: vec![lines[0].bounds, lines[1].bounds],
    }];

    // Drag across both lines -> 2 snapped segments with height = 20 * 1.15 = 23
    let segs = AnnotateTextSnapping::snap_segments(
        Point::new(88.0, 30.0),
        Point::new(205.0, 58.0),
        &[
            Point::new(88.0, 30.0),
            Point::new(200.0, 42.0),
            Point::new(205.0, 58.0),
        ],
        &lines,
        &blocks,
        12.0,
    );
    assert_eq!(segs.len(), 2);
    assert!((segs[0].height - 23.0).abs() < 1e-6);
    assert!((segs[0].start.x - 86.0).abs() < 1e-6);

    // Build light card background with dark text strokes to test TranslationStyleSampler
    let mut img = RgbaImage::from_pixel(320, 120, Rgba([248, 250, 252, 255]));
    for y in 24..36 {
        for x in 90..210 {
            if (x + y) % 3 != 0 {
                img.put_pixel(x, y, Rgba([15, 23, 42, 255]));
            }
        }
    }
    let sampled =
        AnnotateTranslationStyleSampler::sample(&img, Size::new(320.0, 120.0), lines[0].bounds);
    assert_eq!(sampled.cover_style, TranslationCoverStyle::Solid);
    assert!(sampled.background_color.r > 0.9);
    assert!(sampled.ink_color.r < 0.25);

    let (t_block, _grown, _t_props) = AnnotateAutoTranslateLayout::build_block(
        &img,
        Size::new(320.0, 120.0),
        &blocks[0],
        "Contactez bob@example.com aujourd'hui",
        "fr",
        Uuid::new_v4(),
        &AnnotationProperties::default(),
    );
    assert!(t_block.base_font_size >= 8.0);

    // Apply redaction on email + URL + state apply_highlighter_text_snap
    let mut state = AnnotateState::new(img);
    let all_words: Vec<OcrWord> = lines.iter().flat_map(|l| l.words.clone()).collect();
    let report = state.apply_sensitive_redaction(
        &all_words,
        &lines,
        &[SensitiveCategory::Emails, SensitiveCategory::Urls],
        BlurType::Pixelated,
        None,
    );
    assert!(report.region_count >= 2);
    assert_eq!(state.annotations.len(), report.created_ids.len());

    // Measure span API
    let meas_id = state
        .measure_span_at(
            Point::new(10.0, 10.0),
            MeasureAxis::Both,
            3,
            MeasureUnit::Pixels,
        )
        .expect("measure span");
    assert!(state.annotations.iter().any(|a| a.id == meas_id));

    // Also run empty visual detector branch
    let _ = AnnotateSensitiveRedactionService::detect_regions(
        &state.source_image,
        &all_words,
        &lines,
        &[SensitiveCategory::Faces],
        None,
    );
}

#[test]
fn session_store_signature_validation_unknown_kind_skip_and_round_trip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source_path = tmp.path().join("capture.png");
    let moved_path = tmp.path().join("renamed-capture.png");
    let source_img = make_patterned_rgba(120, 80);
    source_img.save(&source_path).expect("save source png");

    let sessions_root = tmp.path().join("AnnotationSessions");
    let store = AnnotationSessionStore::new(sessions_root);

    let orig_bytes = std::fs::read(&source_path).expect("read png bytes");
    let mut session = AnnotationSessionData::new(orig_bytes.clone());
    session.source_logical_size = Some(Size::new(120.0, 80.0));
    session.excludes_translations_from_export = true;
    session.image_adjustments = ImageAdjustments {
        contrast: 1.15,
        preset: ImageFilterPreset::Vivid,
        ..ImageAdjustments::default()
    };
    session.crop_rect = Some(Rect::new(10.0, 10.0, 90.0, 60.0));
    session.cutout_image_data = Some(orig_bytes.clone());
    session.is_cutout_applied = true;

    let asset_id = Uuid::new_v4();
    session
        .embedded_image_assets_data
        .insert(asset_id, orig_bytes);

    let rect_item = AnnotationItem::new(
        AnnotationKind::Rectangle,
        Rect::new(12.0, 14.0, 50.0, 30.0),
        AnnotationProperties::default(),
    );
    let mut footprints = HashMap::new();
    footprints.insert(rect_item.id, rect_item.bounds);
    session.crop_baseline_footprints = Some(footprints);
    session.annotations.push(rect_item);
    session.annotations.push(AnnotationItem::new(
        AnnotationKind::Stamp(StampAnnotation::new(
            StampContent::Sticker(StampSticker::Lgtm),
            true,
        )),
        Rect::new(60.0, 20.0, 48.0, 48.0),
        AnnotationProperties::default(),
    ));

    store
        .persist(&session, &source_path)
        .expect("persist session");

    let sig = PersistedFileSignature::from_path(&source_path).expect("signature");
    assert!(sig.file_size > 0);

    let loaded = store.load(&source_path).expect("load persisted session");
    assert_eq!(loaded.annotations.len(), 2);
    assert!(loaded.excludes_translations_from_export);
    assert!(loaded.is_cutout_applied);
    assert!(loaded.cutout_image_data.is_some());
    assert!(loaded.embedded_image_assets_data.contains_key(&asset_id));
    assert_eq!(loaded.image_adjustments.preset, ImageFilterPreset::Vivid);
    assert_eq!(
        loaded.crop_baseline_footprints.expect("footprints").len(),
        1
    );

    // Unknown kind tolerance inside manifest JSON
    let hash =
        AnnotationSessionStore::path_hash(&AnnotationSessionStore::normalized_path(&source_path));
    let manifest_path = store.session_directory(&hash).join("manifest.json");
    let raw = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let mut manifest: PersistedAnnotationSession =
        serde_json::from_str(&raw).expect("parse manifest");
    let mut unknown_json: serde_json::Value = serde_json::to_value(&manifest).unwrap();
    let props_clone = unknown_json["annotations"][0]["properties"].clone();
    unknown_json["annotations"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": Uuid::new_v4(),
            "type": { "kind": "futureExperimentalTool", "payload": {} },
            "bounds": { "x": 0.0, "y": 0.0, "width": 10.0, "height": 10.0 },
            "properties": props_clone
        }));
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&unknown_json).unwrap(),
    )
    .unwrap();
    let _ = &mut manifest;

    let loaded_with_unknown = store
        .load(&source_path)
        .expect("load skipping unknown kind");
    assert_eq!(loaded_with_unknown.annotations.len(), 2);

    // Signature mismatch rejects stale sidecar cleanly
    std::fs::write(&source_path, b"mutated-file-bytes").expect("overwrite file");
    assert!(store.load(&source_path).is_none());

    // Re-save valid image and test move_session
    source_img.save(&source_path).expect("restore source");
    store.persist(&session, &source_path).expect("re-persist");
    std::fs::rename(&source_path, &moved_path).expect("rename file");
    assert!(
        store
            .move_session(&source_path, &moved_path)
            .expect("move session")
    );
    assert!(store.load(&moved_path).is_some());
}
