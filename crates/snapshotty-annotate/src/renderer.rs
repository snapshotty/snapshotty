use anyhow::Result;
use image::{Rgba, RgbaImage};
use pango::ffi as _;
use snapshotty_core::{Color, Point, Rect, Size};
use std::collections::HashMap;
use uuid::Uuid;

use crate::background::{
    BackgroundStyle, CanvasEffects, ImageAlignment, cairo_rounded_rect_path, cairo_surface_to_rgba,
    draw_background_to_cairo, draw_soft_shadow_outside_silhouette, gaussian_blur_rgba,
    render_background_and_frame, rgba_to_cairo_surface,
};
use crate::models::{
    AnnotationItem, AnnotationKind, AnnotationProperties, ArrowEndpointStyle, ArrowGeometry,
    ArrowStyle, ArrowType, BlurType, MagnifierGeometry, MagnifierShape, MeasureGeometry,
    MeasureKind, StampAnnotation, StampContent, StampSticker, StampStickerShape, TaperedPolygon,
    TextBubbleGeometry, TextStyle, TranslatedTextBlock, TranslationCoverStyle,
    TranslationTextAlignment, WatermarkStyle,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EditorMode {
    #[default]
    Annotate,
    Mockup,
    Preview,
}

/// Immutable value-type snapshot of all inputs required for deterministic export rendering.
#[derive(Debug, Clone)]
pub struct AnnotateRenderSnapshot {
    pub source_image: RgbaImage,
    pub source_logical_size: Size,
    pub editor_mode: EditorMode,
    pub is_combine_mode: bool,
    pub effective_content_bounds: Rect,
    pub crop_rect: Option<Rect>,
    pub annotations: Vec<AnnotationItem>,
    pub embedded_images: HashMap<Uuid, RgbaImage>,
    pub effects: CanvasEffects,
    pub mockup: Option<crate::background::MockupTransform>,
}

impl AnnotateRenderSnapshot {
    pub fn new(source_image: RgbaImage) -> Self {
        let size = Size::new(
            f64::from(source_image.width()),
            f64::from(source_image.height()),
        );
        Self {
            source_image,
            source_logical_size: size,
            editor_mode: EditorMode::Annotate,
            is_combine_mode: false,
            effective_content_bounds: Rect::new(0.0, 0.0, size.width, size.height),
            crop_rect: None,
            annotations: Vec::new(),
            embedded_images: HashMap::new(),
            effects: CanvasEffects::default(),
            mockup: None,
        }
    }
}

/// Deterministic Cairo + Pango renderer for all 19 annotation tools / 17 item types.
pub struct AnnotationRenderer<'a> {
    pub source_image: Option<&'a RgbaImage>,
    pub source_logical_size: Size,
    pub embedded_images: &'a HashMap<Uuid, RgbaImage>,
    pub source_image_origin: Point,
    pub magnifier_blur_items: Vec<AnnotationItem>,
    pub editing_text_id: Option<Uuid>,
}

impl<'a> AnnotationRenderer<'a> {
    pub fn new(
        source_image: Option<&'a RgbaImage>,
        source_logical_size: Size,
        embedded_images: &'a HashMap<Uuid, RgbaImage>,
    ) -> Self {
        Self {
            source_image,
            source_logical_size,
            embedded_images,
            source_image_origin: Point::ZERO,
            magnifier_blur_items: Vec::new(),
            editing_text_id: None,
        }
    }

    pub fn draw(&self, cr: &cairo::Context, item: &AnnotationItem) -> Result<()> {
        if matches!(item.kind, AnnotationKind::Text(_)) && self.editing_text_id == Some(item.id) {
            return Ok(());
        }

        if let Some(deg) = item.rotation_degrees_if_rotated() {
            let c = item.bounds.center();
            cr.save()?;
            cr.translate(c.x, c.y);
            cr.rotate(deg.to_radians());
            cr.translate(-c.x, -c.y);
            let local = item.unrotated_local_item();
            self.draw(cr, &local)?;
            cr.restore()?;
            return Ok(());
        }

        let stroke = item.properties.stroke_color;
        let fill = item.properties.fill_color;
        cr.set_source_rgba(stroke.r, stroke.g, stroke.b, stroke.a);
        cr.set_line_width(item.properties.stroke_width.max(0.5));
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_line_join(cairo::LineJoin::Round);

        match &item.kind {
            AnnotationKind::Rectangle => {
                cairo_rounded_rect_path(cr, item.bounds, item.properties.corner_radius);
                apply_dash(cr, item.properties.line_style, item.properties.stroke_width);
                cr.stroke()?;
                cr.set_dash(&[], 0.0);
            }
            AnnotationKind::FilledRectangle => {
                cairo_rounded_rect_path(cr, item.bounds, item.properties.corner_radius);
                let resolved_fill = if fill.a <= 0.001 { stroke } else { fill };
                cr.set_source_rgba(
                    resolved_fill.r,
                    resolved_fill.g,
                    resolved_fill.b,
                    resolved_fill.a,
                );
                cr.fill_preserve()?;
                cr.set_source_rgba(stroke.r, stroke.g, stroke.b, stroke.a);
                apply_dash(cr, item.properties.line_style, item.properties.stroke_width);
                cr.stroke()?;
                cr.set_dash(&[], 0.0);
            }
            AnnotationKind::Oval => {
                let b = item.bounds.standardized();
                if b.width > 0.0 && b.height > 0.0 {
                    cr.save()?;
                    let c = b.center();
                    cr.translate(c.x, c.y);
                    cr.scale(b.width * 0.5, b.height * 0.5);
                    cr.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
                    cr.restore()?;
                    apply_dash(cr, item.properties.line_style, item.properties.stroke_width);
                    cr.stroke()?;
                    cr.set_dash(&[], 0.0);
                }
            }
            AnnotationKind::Arrow(geom) => {
                self.draw_arrow(
                    cr,
                    geom,
                    item.properties.stroke_width,
                    stroke,
                    item.properties.line_style,
                )?;
            }
            AnnotationKind::Line { start, end } => {
                cr.move_to(start.x, start.y);
                cr.line_to(end.x, end.y);
                apply_dash(cr, item.properties.line_style, item.properties.stroke_width);
                cr.stroke()?;
                cr.set_dash(&[], 0.0);
            }
            AnnotationKind::Path(pts) => {
                draw_polyline(cr, pts, false, item.properties.stroke_width, stroke)?;
            }
            AnnotationKind::Highlight(pts) => {
                draw_polyline(cr, pts, true, item.properties.stroke_width, stroke)?;
            }
            AnnotationKind::Counter(val) => {
                if let Some(geom) = item.counter_arrow_geometry() {
                    self.draw_arrow(
                        cr,
                        &geom,
                        item.properties.stroke_width,
                        stroke,
                        crate::models::LineDashStyle::Solid,
                    )?;
                }
                self.draw_counter(cr, *val, item.bounds, &item.properties)?;
            }
            AnnotationKind::Blur(blur_type) => {
                self.draw_blur(
                    cr,
                    item.bounds,
                    *blur_type,
                    item.properties.blur_effect_value(*blur_type),
                )?;
            }
            AnnotationKind::Text(content) => {
                self.draw_text(cr, content, item.bounds, &item.properties)?;
            }
            AnnotationKind::Watermark(content) => {
                self.draw_watermark(cr, content, item.bounds, &item.properties)?;
            }
            AnnotationKind::EmbeddedImage(asset_id) => {
                if let Some(img) = self.embedded_images.get(asset_id) {
                    let b = item.bounds.standardized();
                    if b.width > 0.0 && b.height > 0.0 && img.width() > 0 && img.height() > 0 {
                        let surf = rgba_to_cairo_surface(img)?;
                        cr.save()?;
                        cr.translate(b.x, b.y);
                        cr.scale(
                            b.width / f64::from(img.width()),
                            b.height / f64::from(img.height()),
                        );
                        cr.set_source_surface(&surf, 0.0, 0.0)?;
                        cr.paint()?;
                        cr.restore()?;
                    }
                }
            }
            AnnotationKind::Spotlight => {
                // Spotlight is drawn in a unified transparency pass before markup items.
            }
            AnnotationKind::Measurement(geom) => {
                self.draw_measure(cr, item.bounds, geom, stroke)?;
            }
            AnnotationKind::Magnifier(geom) => {
                self.draw_magnifier(cr, item.bounds, geom, &item.properties)?;
            }
            AnnotationKind::Translation(block) => {
                self.draw_translation(cr, item.id, item.bounds, block, &item.properties)?;
            }
            AnnotationKind::Stamp(stamp) => {
                self.draw_stamp(cr, stamp, item.bounds, item.properties.opacity)?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Arrow
    // -------------------------------------------------------------------------

    fn draw_arrow(
        &self,
        cr: &cairo::Context,
        geom: &ArrowGeometry,
        stroke_width: f64,
        stroke: Color,
        line_style: crate::models::LineDashStyle,
    ) -> Result<()> {
        if !geom.is_renderable() {
            return Ok(());
        }
        match geom.arrow_type {
            ArrowType::Classic => {
                cr.save()?;
                cr.set_source_rgba(stroke.r, stroke.g, stroke.b, stroke.a);
                cr.set_line_width(stroke_width);
                cr.set_line_cap(cairo::LineCap::Round);
                cr.set_line_join(cairo::LineJoin::Round);
                apply_dash(cr, line_style, stroke_width);

                cr.move_to(geom.start.x, geom.start.y);
                match geom.style {
                    ArrowStyle::Straight => cr.line_to(geom.end.x, geom.end.y),
                    ArrowStyle::CurvedRight | ArrowStyle::CurvedLeft => {
                        if let Some(cp) = geom.resolved_control_point() {
                            cairo_quad_to(cr, geom.start, cp, geom.end);
                        } else {
                            cr.line_to(geom.end.x, geom.end.y);
                        }
                    }
                }
                cr.stroke()?;
                cr.set_dash(&[], 0.0);

                draw_arrow_endpoint(
                    cr,
                    geom.end_head,
                    geom.end,
                    geom.tangent_angle_at_end(),
                    stroke_width,
                )?;
                draw_arrow_endpoint(
                    cr,
                    geom.start_head,
                    geom.start,
                    geom.tangent_angle_at_start(),
                    stroke_width,
                )?;
                cr.restore()?;
            }
            ArrowType::Tapered | ArrowType::Outlined => {
                let Some(poly) = geom.tapered_polygon(stroke_width) else {
                    return Ok(());
                };
                cr.save()?;
                trace_tapered_polygon(cr, &poly);
                if geom.arrow_type == ArrowType::Outlined {
                    cr.set_source_rgba(1.0, 1.0, 1.0, stroke.a);
                    cr.set_line_width(1.8 + stroke_width * 0.3);
                    cr.set_line_join(cairo::LineJoin::Round);
                    cr.set_line_cap(cairo::LineCap::Round);
                    cr.stroke_preserve()?;
                }
                cr.set_source_rgba(stroke.r, stroke.g, stroke.b, stroke.a);
                cr.fill()?;
                cr.restore()?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Counter
    // -------------------------------------------------------------------------

    fn draw_counter(
        &self,
        cr: &cairo::Context,
        value: i32,
        bounds: Rect,
        props: &AnnotationProperties,
    ) -> Result<()> {
        let b = bounds.standardized();
        let rect = if b.size().is_empty() {
            let d = AnnotationProperties::counter_diameter(props.stroke_width);
            Rect::new(b.x - d * 0.5, b.y - d * 0.5, d, d)
        } else {
            b
        };
        let c = rect.center();
        let rx = rect.width * 0.5;
        let ry = rect.height * 0.5;

        cr.save()?;
        cr.translate(c.x, c.y);
        cr.scale(rx.max(0.5), ry.max(0.5));
        cr.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
        cr.restore()?;
        let col = props.stroke_color;
        cr.set_source_rgba(col.r, col.g, col.b, col.a);
        cr.fill()?;

        let font_size = (rect.height * 0.5).clamp(11.0, 56.0);
        let text = value.to_string();
        let layout = pangocairo::functions::create_layout(cr);
        let mut desc = pango::FontDescription::from_string(&format!("Sans Bold {:.1}", font_size));
        desc.set_absolute_size(font_size * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_text(&text);
        let (tw, th) = layout.pixel_size();
        cr.save()?;
        cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
        cr.move_to(c.x - f64::from(tw) * 0.5, c.y - f64::from(th) * 0.5);
        pangocairo::functions::show_layout(cr, &layout);
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Text (Plain / Label / Callout)
    // -------------------------------------------------------------------------

    fn draw_text(
        &self,
        cr: &cairo::Context,
        content: &str,
        bounds: Rect,
        props: &AnnotationProperties,
    ) -> Result<()> {
        let b = bounds.standardized();
        if b.width <= 0.0 || b.height <= 0.0 {
            return Ok(());
        }
        let font_size = props.font_size.clamp(8.0, 144.0);

        if props.text_style != TextStyle::Plain && props.fill_color.a > 0.001 {
            let corner_r = if props.corner_radius > 0.0 {
                props.corner_radius.min(b.width.min(b.height) * 0.46)
            } else {
                TextBubbleGeometry::corner_radius(b, font_size)
            };
            let tail_target = if props.text_style == TextStyle::Callout {
                props.callout_tail_target
            } else {
                None
            };
            cr.save()?;
            trace_bubble_path(cr, b, corner_r, tail_target, font_size);
            let fc = props.fill_color;
            cr.set_source_rgba(fc.r, fc.g, fc.b, fc.a);
            cr.fill()?;
            cr.restore()?;
        }

        let insets = TextBubbleGeometry::content_insets(props.text_style, font_size);
        let content_w = (b.width - insets.width * 2.0).max(20.0);
        let layout = pangocairo::functions::create_layout(cr);
        let font_name = if props.font_name.is_empty() {
            "Sans"
        } else {
            &props.font_name
        };
        let mut desc = pango::FontDescription::from_string(font_name);
        desc.set_absolute_size(font_size * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_width((content_w * f64::from(pango::SCALE)) as i32);
        layout.set_wrap(pango::WrapMode::WordChar);
        layout.set_text(content);

        let (_, th) = layout.pixel_size();
        let draw_h = f64::from(th).min(b.height.max(0.0));
        let v_inset = ((b.height - draw_h) * 0.5).max(0.0);

        cr.save()?;
        cr.rectangle(b.x, b.y, b.width, b.height);
        cr.clip();
        let sc = props.stroke_color;
        cr.set_source_rgba(sc.r, sc.g, sc.b, sc.a);
        cr.move_to(b.x + insets.width, b.y + v_inset);
        pangocairo::functions::show_layout(cr, &layout);
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Watermark (Single / Diagonal / Tiled)
    // -------------------------------------------------------------------------

    fn draw_watermark(
        &self,
        cr: &cairo::Context,
        content: &str,
        bounds: Rect,
        props: &AnnotationProperties,
    ) -> Result<()> {
        let text = content.trim();
        let b = bounds.standardized();
        if text.is_empty() || b.width <= 0.0 || b.height <= 0.0 {
            return Ok(());
        }
        let alpha = AnnotationProperties::clamped_opacity(props.opacity);
        let font_size = props.font_size.clamp(8.0, 144.0);
        let layout = pangocairo::functions::create_layout(cr);
        let mut desc = pango::FontDescription::from_string(&format!(
            "{} Bold",
            if props.font_name.is_empty() {
                "Sans"
            } else {
                &props.font_name
            }
        ));
        desc.set_absolute_size(font_size * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_text(text);
        let (tw, th) = layout.pixel_size();
        let text_w = f64::from(tw).max(1.0);
        let text_h = f64::from(th).max(1.0);
        let c = b.center();
        let angle = props.rotation_degrees.to_radians();
        let sc = props.stroke_color;

        cr.save()?;
        cr.rectangle(b.x, b.y, b.width, b.height);
        cr.clip();
        cr.set_source_rgba(sc.r, sc.g, sc.b, alpha * sc.a);

        match props.watermark_style {
            WatermarkStyle::Single | WatermarkStyle::Diagonal => {
                cr.translate(c.x, c.y);
                cr.rotate(angle);
                cr.move_to(-text_w * 0.5, -text_h * 0.5);
                pangocairo::functions::show_layout(cr, &layout);
            }
            WatermarkStyle::Tiled => {
                let span = (b.width * b.width + b.height * b.height).sqrt();
                let x_step = (text_w + text_h * 2.4).max(120.0);
                let y_step = (text_h * 3.4).max(72.0);
                cr.translate(c.x, c.y);
                cr.rotate(angle);
                let mut y = -span;
                while y <= span {
                    let mut x = -span;
                    while x <= span {
                        cr.move_to(x - text_w * 0.5, y - text_h * 0.5);
                        pangocairo::functions::show_layout(cr, &layout);
                        x += x_step;
                    }
                    y += y_step;
                }
            }
        }
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Blur / Redact (all 8 filters)
    // -------------------------------------------------------------------------

    fn draw_blur(
        &self,
        cr: &cairo::Context,
        bounds: Rect,
        blur_type: BlurType,
        effect_value: f64,
    ) -> Result<()> {
        let b = bounds.standardized();
        if b.width <= 0.0 || b.height <= 0.0 {
            return Ok(());
        }
        match blur_type {
            BlurType::Crystallized => return draw_crystallized_tape(cr, b, effect_value),
            BlurType::Pointillism => return draw_pointillism_tape(cr, b, effect_value),
            BlurType::Halftone => return draw_halftone_tape(cr, b, effect_value),
            BlurType::Tape => return draw_correction_tape(cr, b, effect_value),
            BlurType::Washi => return draw_washi_tape(cr, b, effect_value),
            _ => {}
        }

        let Some(src) = self.source_image else {
            cr.save()?;
            cr.set_source_rgba(0.5, 0.5, 0.5, 0.5);
            cr.rectangle(b.x, b.y, b.width, b.height);
            cr.fill()?;
            cr.restore()?;
            return Ok(());
        };

        let log_w = self.source_logical_size.width.max(1.0);
        let log_h = self.source_logical_size.height.max(1.0);
        let scale_x = f64::from(src.width()) / log_w;
        let scale_y = f64::from(src.height()) / log_h;

        let local_rect = Rect::new(
            b.x - self.source_image_origin.x,
            b.y - self.source_image_origin.y,
            b.width,
            b.height,
        );
        let img_bounds = Rect::new(0.0, 0.0, log_w, log_h);
        let Some(clamped_local) = local_rect.intersection(img_bounds) else {
            return Ok(());
        };

        let px0 = (clamped_local.min_x() * scale_x).floor().max(0.0) as u32;
        let py0 = (clamped_local.min_y() * scale_y).floor().max(0.0) as u32;
        let px1 = (clamped_local.max_x() * scale_x)
            .ceil()
            .min(f64::from(src.width())) as u32;
        let py1 = (clamped_local.max_y() * scale_y)
            .ceil()
            .min(f64::from(src.height())) as u32;
        if px1 <= px0 || py1 <= py0 {
            return Ok(());
        }
        let pw = px1 - px0;
        let ph = py1 - py0;
        let dest_rect = Rect::new(
            self.source_image_origin.x + clamped_local.x,
            self.source_image_origin.y + clamped_local.y,
            clamped_local.width,
            clamped_local.height,
        );

        let filtered: RgbaImage = match blur_type {
            BlurType::Pixelated => {
                let cropped = image::imageops::crop_imm(src, px0, py0, pw, ph).to_image();
                let block_px = (effect_value * scale_x.max(scale_y)).max(2.0);
                pixelate_rgba(&cropped, block_px)
            }
            BlurType::Gaussian => {
                let rad_px = (effect_value * scale_x.max(scale_y))
                    .max((pw.min(ph) as f64) * 0.35)
                    .min(120.0);
                let pad = (rad_px * 2.0).ceil() as u32;
                let sx0 = px0.saturating_sub(pad);
                let sy0 = py0.saturating_sub(pad);
                let sx1 = (px1 + pad).min(src.width());
                let sy1 = (py1 + pad).min(src.height());
                let sample =
                    image::imageops::crop_imm(src, sx0, sy0, sx1 - sx0, sy1 - sy0).to_image();
                let blurred = gaussian_blur_rgba(&sample, rad_px);
                image::imageops::crop_imm(&blurred, px0 - sx0, py0 - sy0, pw, ph).to_image()
            }
            BlurType::Hexagonal => {
                let cropped = image::imageops::crop_imm(src, px0, py0, pw, ph).to_image();
                let cell_px = (effect_value * scale_x.max(scale_y)).max(3.0);
                hexagonal_pixelate_rgba(&cropped, cell_px)
            }
            _ => unreachable!(),
        };

        let surf = rgba_to_cairo_surface(&filtered)?;
        cr.save()?;
        cr.rectangle(dest_rect.x, dest_rect.y, dest_rect.width, dest_rect.height);
        cr.clip();
        cr.translate(dest_rect.x, dest_rect.y);
        cr.scale(
            dest_rect.width / f64::from(pw),
            dest_rect.height / f64::from(ph),
        );
        cr.set_source_surface(&surf, 0.0, 0.0)?;
        if blur_type == BlurType::Pixelated {
            cr.source().set_filter(cairo::Filter::Nearest);
        }
        cr.paint()?;
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Spotlight (Unified Transparency Layer)
    // -------------------------------------------------------------------------

    pub fn draw_spotlight_overlay(
        &self,
        cr: &cairo::Context,
        spotlights: &[AnnotationItem],
        canvas_rect: Rect,
    ) -> Result<()> {
        if spotlights.is_empty() {
            return Ok(());
        }
        let opacity = AnnotationProperties::clamped_spotlight_opacity(
            spotlights[0].properties.spotlight_opacity,
        );

        cr.save()?;
        if opacity > 0.0 {
            cr.push_group();
            cr.set_source_rgba(0.0, 0.0, 0.0, opacity);
            cr.rectangle(
                canvas_rect.x,
                canvas_rect.y,
                canvas_rect.width,
                canvas_rect.height,
            );
            cr.fill()?;

            cr.set_operator(cairo::Operator::Clear);
            for item in spotlights {
                let b = item.bounds.standardized();
                let r = AnnotationItem::clamped_corner_radius(item.properties.corner_radius, b);
                cairo_rounded_rect_path(cr, b, r);
                cr.fill()?;
            }
            cr.pop_group_to_source()?;
            cr.paint()?;
        }

        for item in spotlights {
            let sc = item.properties.stroke_color;
            if sc.a > 0.001 && item.properties.stroke_width > 0.0 {
                let b = item.bounds.standardized();
                if !b.size().is_empty() {
                    cr.save()?;
                    cr.set_source_rgba(sc.r, sc.g, sc.b, sc.a);
                    cr.set_line_width(item.properties.stroke_width);
                    cr.set_line_cap(cairo::LineCap::Round);
                    cr.set_line_join(cairo::LineJoin::Round);
                    apply_dash(cr, item.properties.line_style, item.properties.stroke_width);
                    let r = AnnotationItem::clamped_corner_radius(item.properties.corner_radius, b);
                    cairo_rounded_rect_path(cr, b, r);
                    cr.stroke()?;
                    cr.set_dash(&[], 0.0);
                    cr.restore()?;
                }
            }
        }
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Measure
    // -------------------------------------------------------------------------

    fn draw_measure(
        &self,
        cr: &cairo::Context,
        bounds: Rect,
        geom: &MeasureGeometry,
        color: Color,
    ) -> Result<()> {
        const LINE_W: f64 = 1.5;
        const TICK_LEN: f64 = 8.0;
        const LABEL_FONT: f64 = 12.0;
        const PAD_X: f64 = 7.0;
        const PAD_Y: f64 = 3.0;

        cr.save()?;
        cr.set_source_rgba(color.r, color.g, color.b, color.a);
        cr.set_line_width(LINE_W);
        cr.set_line_cap(cairo::LineCap::Butt);

        match geom.kind {
            MeasureKind::Box => {
                cr.set_source_rgba(color.r, color.g, color.b, color.a * 0.08);
                cr.rectangle(bounds.x, bounds.y, bounds.width, bounds.height);
                cr.fill()?;
                cr.set_source_rgba(color.r, color.g, color.b, color.a);
                cr.rectangle(bounds.x, bounds.y, bounds.width, bounds.height);
                cr.stroke()?;
            }
            MeasureKind::Span => {
                for seg in geom.segments(bounds) {
                    cr.move_to(seg.start.x, seg.start.y);
                    cr.line_to(seg.end.x, seg.end.y);
                    cr.stroke()?;
                    let horiz = (seg.start.y - seg.end.y).abs() < 1e-6;
                    let half = TICK_LEN * 0.5;
                    for end_pt in [seg.start, seg.end] {
                        if horiz {
                            cr.move_to(end_pt.x, end_pt.y - half);
                            cr.line_to(end_pt.x, end_pt.y + half);
                        } else {
                            cr.move_to(end_pt.x - half, end_pt.y);
                            cr.line_to(end_pt.x + half, end_pt.y);
                        }
                        cr.stroke()?;
                    }
                }
            }
        }
        cr.restore()?;

        // Label capsule
        let label_text = geom.label(bounds);
        let layout = pangocairo::functions::create_layout(cr);
        let mut desc = pango::FontDescription::from_string("Monospace Semi-Bold");
        desc.set_absolute_size(LABEL_FONT * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_text(&label_text);
        let (tw, th) = layout.pixel_size();
        let cap_w = f64::from(tw) + PAD_X * 2.0;
        let cap_h = f64::from(th) + PAD_Y * 2.0;
        let base_rect = geom.label_rect(bounds);
        let cap_rect = Rect::new(base_rect.x, base_rect.y, cap_w, cap_h);

        cr.save()?;
        cairo_rounded_rect_path(cr, cap_rect, cap_h * 0.5);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.78);
        cr.fill()?;
        cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
        cr.move_to(cap_rect.x + PAD_X, cap_rect.y + PAD_Y);
        pangocairo::functions::show_layout(cr, &layout);
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Magnifier (Loupe)
    // -------------------------------------------------------------------------

    fn draw_magnifier(
        &self,
        cr: &cairo::Context,
        bounds: Rect,
        geom: &MagnifierGeometry,
        props: &AnnotationProperties,
    ) -> Result<()> {
        let lens = bounds.standardized();
        if lens.width <= 0.0 || lens.height <= 0.0 {
            return Ok(());
        }
        let border_color = props.stroke_color;
        let border_w = props.stroke_width.max(0.0);
        let source_rect = geom.source_rect_for_lens(lens);

        // Connector cone & source outline
        if geom.shows_connector && !lens.contains_point(source_rect.center()) {
            let lw = (border_w * 0.6).max(1.0);
            cr.save()?;
            cr.set_line_width(lw);
            cr.set_line_cap(cairo::LineCap::Round);
            cr.set_line_join(cairo::LineJoin::Round);

            if let Some(cone) = MagnifierGeometry::callout_cone(geom.shape, source_rect, lens) {
                // Fill cone outside source area at 14% alpha
                cr.save()?;
                let outside = source_rect.union(lens).inset(-lens.width, -lens.height);
                cr.set_fill_rule(cairo::FillRule::EvenOdd);
                cr.rectangle(outside.x, outside.y, outside.width, outside.height);
                trace_magnifier_shape(cr, geom.shape, source_rect);
                cr.clip();
                cr.set_fill_rule(cairo::FillRule::Winding);
                cr.move_to(cone[0].x, cone[0].y);
                cr.line_to(cone[1].x, cone[1].y);
                cr.line_to(cone[2].x, cone[2].y);
                cr.line_to(cone[3].x, cone[3].y);
                cr.close_path();
                cr.set_source_rgba(
                    border_color.r,
                    border_color.g,
                    border_color.b,
                    border_color.a * 0.14,
                );
                cr.fill()?;
                cr.restore()?;

                cr.set_source_rgba(
                    border_color.r,
                    border_color.g,
                    border_color.b,
                    border_color.a,
                );
                cr.move_to(cone[0].x, cone[0].y);
                cr.line_to(cone[1].x, cone[1].y);
                cr.move_to(cone[2].x, cone[2].y);
                cr.line_to(cone[3].x, cone[3].y);
                cr.stroke()?;
            } else if lens.intersection(source_rect).is_none() {
                let from =
                    MagnifierGeometry::boundary_point(geom.shape, source_rect, lens.center());
                let to = MagnifierGeometry::boundary_point(geom.shape, lens, source_rect.center());
                cr.set_source_rgba(
                    border_color.r,
                    border_color.g,
                    border_color.b,
                    border_color.a,
                );
                cr.move_to(from.x, from.y);
                cr.line_to(to.x, to.y);
                cr.stroke()?;
            }

            cr.set_source_rgba(
                border_color.r,
                border_color.g,
                border_color.b,
                border_color.a,
            );
            trace_magnifier_shape(cr, geom.shape, source_rect);
            cr.stroke()?;
            cr.restore()?;
        }

        // Shadow under lens
        if geom.shows_shadow {
            let blur_r = (lens.width.min(lens.height) * 0.08).max(6.0);
            let off_y = (lens.height * 0.02).max(2.0);
            let corner = if geom.shape == MagnifierShape::Circle {
                lens.width.min(lens.height) * 0.5
            } else {
                MagnifierGeometry::corner_radius_for_lens(lens)
            };
            let ext = lens.inset(-blur_r * 2.0, -blur_r * 2.0);
            draw_soft_shadow_outside_silhouette(cr, lens, ext, corner, 0.35, blur_r, 0.0, off_y)?;
        }

        // Magnified pixels sampled from source image (with covering blur items baked in)
        if let Some(src) = self.source_image
            && src.width() > 0
            && src.height() > 0
        {
            let log_w = self.source_logical_size.width.max(1.0);
            let log_h = self.source_logical_size.height.max(1.0);
            let scale_x = f64::from(src.width()) / log_w;
            let scale_y = f64::from(src.height()) / log_h;
            let pad = 1.0 / scale_x.min(scale_y);
            let img_bounds = Rect::new(0.0, 0.0, log_w, log_h);
            let local_src = Rect::new(
                source_rect.x - self.source_image_origin.x,
                source_rect.y - self.source_image_origin.y,
                source_rect.width,
                source_rect.height,
            )
            .inset(-pad, -pad);
            if let Some(clamped) = local_src.intersection(img_bounds) {
                let px0 = (clamped.min_x() * scale_x).floor().max(0.0) as u32;
                let py0 = (clamped.min_y() * scale_y).floor().max(0.0) as u32;
                let px1 = (clamped.max_x() * scale_x)
                    .ceil()
                    .min(f64::from(src.width())) as u32;
                let py1 = (clamped.max_y() * scale_y)
                    .ceil()
                    .min(f64::from(src.height())) as u32;
                if px1 > px0 && py1 > py0 {
                    let pw = px1 - px0;
                    let ph = py1 - py0;
                    let mut cropped = image::imageops::crop_imm(src, px0, py0, pw, ph).to_image();

                    let cropped_img_pts = Rect::new(
                        f64::from(px0) / scale_x,
                        f64::from(py0) / scale_y,
                        f64::from(pw) / scale_x,
                        f64::from(ph) / scale_y,
                    );
                    let covering_blurs: Vec<&AnnotationItem> = self
                        .magnifier_blur_items
                        .iter()
                        .filter(|b| {
                            b.bounds
                                .standardized()
                                .intersection(cropped_img_pts)
                                .is_some()
                        })
                        .collect();
                    if !covering_blurs.is_empty()
                        && let Ok(mut off_surf) = rgba_to_cairo_surface(&cropped)
                    {
                        if let Ok(off_cr) = cairo::Context::new(&off_surf) {
                            off_cr.scale(scale_x, scale_y);
                            off_cr.translate(-cropped_img_pts.x, -cropped_img_pts.y);
                            let blur_renderer = AnnotationRenderer::new(
                                Some(src),
                                self.source_logical_size,
                                self.embedded_images,
                            );
                            for blur in covering_blurs {
                                let _ = blur_renderer.draw(&off_cr, blur);
                            }
                        }
                        if let Ok(composited) = cairo_surface_to_rgba(&mut off_surf) {
                            cropped = composited;
                        }
                    }

                    let cropped_ctx_pts = Rect::new(
                        cropped_img_pts.x + self.source_image_origin.x,
                        cropped_img_pts.y + self.source_image_origin.y,
                        cropped_img_pts.width,
                        cropped_img_pts.height,
                    );
                    let lc = lens.center();
                    let dest = Rect::new(
                        lc.x + (cropped_ctx_pts.min_x() - geom.source_center.x) * geom.zoom,
                        lc.y + (cropped_ctx_pts.min_y() - geom.source_center.y) * geom.zoom,
                        cropped_ctx_pts.width * geom.zoom,
                        cropped_ctx_pts.height * geom.zoom,
                    );

                    let surf = rgba_to_cairo_surface(&cropped)?;
                    cr.save()?;
                    trace_magnifier_shape(cr, geom.shape, lens);
                    cr.clip();
                    cr.translate(dest.x, dest.y);
                    cr.scale(dest.width / f64::from(pw), dest.height / f64::from(ph));
                    cr.set_source_surface(&surf, 0.0, 0.0)?;
                    if geom.zoom >= 3.0 {
                        cr.source().set_filter(cairo::Filter::Nearest);
                    } else {
                        cr.source().set_filter(cairo::Filter::Bilinear);
                    }
                    cr.paint()?;
                    cr.restore()?;
                }
            }
        }

        // Border stroke
        if border_w > 0.0 {
            cr.save()?;
            trace_magnifier_shape(cr, geom.shape, lens);
            cr.set_source_rgba(
                border_color.r,
                border_color.g,
                border_color.b,
                border_color.a,
            );
            cr.set_line_width(border_w);
            cr.stroke()?;
            cr.restore()?;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Translation Block
    // -------------------------------------------------------------------------

    fn draw_translation(
        &self,
        cr: &cairo::Context,
        id: Uuid,
        bounds: Rect,
        block: &TranslatedTextBlock,
        props: &AnnotationProperties,
    ) -> Result<()> {
        let b = bounds.standardized();
        if b.width <= 0.0 || b.height <= 0.0 {
            return Ok(());
        }
        let radius = TranslatedTextBlock::cover_corner_radius(b);
        match block.cover {
            TranslationCoverStyle::Solid => {
                cr.save()?;
                cairo_rounded_rect_path(cr, b, radius);
                let fc = props.fill_color;
                cr.set_source_rgba(fc.r, fc.g, fc.b, fc.a);
                cr.fill()?;
                cr.restore()?;
            }
            TranslationCoverStyle::Frosted => {
                cr.save()?;
                cairo_rounded_rect_path(cr, b, radius);
                cr.clip();
                self.draw_blur(cr, b, BlurType::Gaussian, 24.0)?;
                let fc = props.fill_color;
                cr.set_source_rgba(fc.r, fc.g, fc.b, fc.a * 0.72);
                cr.rectangle(b.x, b.y, b.width, b.height);
                cr.fill()?;
                cr.restore()?;
            }
            TranslationCoverStyle::None => {}
        }

        if self.editing_text_id == Some(id) || block.translated_text.is_empty() {
            return Ok(());
        }
        let pad = TranslatedTextBlock::padding(b);
        let width = (b.width - pad * 2.0).max(1.0);
        let font_size = props.font_size.clamp(
            TranslatedTextBlock::MIN_FONT_SIZE,
            TranslatedTextBlock::MAX_FONT_SIZE,
        );
        let layout = pangocairo::functions::create_layout(cr);
        let base_font = if props.font_name.is_empty() {
            "Sans"
        } else {
            &props.font_name
        };
        let font_str = if block.is_bold {
            format!("{base_font} Bold")
        } else {
            base_font.to_string()
        };
        let mut desc = pango::FontDescription::from_string(&font_str);
        desc.set_absolute_size(font_size * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_width((width * f64::from(pango::SCALE)) as i32);
        layout.set_wrap(pango::WrapMode::WordChar);
        layout.set_alignment(match block.alignment {
            TranslationTextAlignment::Leading => pango::Alignment::Left,
            TranslationTextAlignment::Center => pango::Alignment::Center,
            TranslationTextAlignment::Trailing => pango::Alignment::Right,
        });
        layout.set_text(&block.translated_text);

        let (_, th) = layout.pixel_size();
        let draw_h = f64::from(th).min(b.height);
        let y_off = ((b.height - draw_h) * 0.5).max(0.0);

        cr.save()?;
        cr.rectangle(b.x, b.y, b.width, b.height);
        cr.clip();
        let sc = props.stroke_color;
        cr.set_source_rgba(sc.r, sc.g, sc.b, sc.a);
        cr.move_to(b.x + pad, b.y + y_off);
        pangocairo::functions::show_layout(cr, &layout);
        cr.restore()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Stamp (14 badges + 13 round icons + emoji + PNG image + die-cut shadow)
    // -------------------------------------------------------------------------

    fn draw_stamp(
        &self,
        cr: &cairo::Context,
        stamp: &StampAnnotation,
        bounds: Rect,
        opacity: f64,
    ) -> Result<()> {
        let fitted = StampAnnotation::fitted_rect(&stamp.content, bounds);
        if fitted.width < 1.0 || fitted.height < 1.0 {
            return Ok(());
        }
        let side = fitted.width.min(fitted.height);
        let outline = if stamp.is_sticker_style {
            side * 0.075
        } else {
            0.0
        };
        let inset_rect = fitted.inset(outline, outline);
        let content_rect = crate::models::aspect_fit_rect(stamp.content.aspect_ratio(), inset_rect);
        let alpha = opacity.clamp(0.0, 1.0);

        // Hard drop shadow in user space scales proportionally with the CTM
        let shadow_dy = side * 0.06;

        // Render stamp content into a group so die-cut + shadow + opacity composite cleanly
        cr.save()?;
        cr.push_group();
        match &stamp.content {
            StampContent::Sticker(sticker) => {
                draw_vector_sticker(cr, *sticker, content_rect, outline)?;
            }
            StampContent::Emoji(emoji) => {
                draw_emoji_stamp(cr, emoji, content_rect, outline)?;
            }
            StampContent::Image(stamp_img) => {
                draw_image_stamp(cr, &stamp_img.png_data, content_rect, outline)?;
            }
        }
        let pat = cr.pop_group()?;

        if stamp.is_sticker_style {
            cr.save()?;
            cr.push_group();
            cr.set_source(&pat)?;
            cr.paint()?;
            cr.set_operator(cairo::Operator::In);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.18 * alpha);
            cr.paint()?;
            let shadow_pat = cr.pop_group()?;
            cr.translate(0.0, shadow_dy);
            cr.set_source(&shadow_pat)?;
            cr.paint()?;
            cr.restore()?;
        }

        cr.set_source(&pat)?;
        cr.paint_with_alpha(alpha)?;
        cr.restore()?;
        Ok(())
    }
}

// =============================================================================
// Exporter
// =============================================================================

pub struct AnnotateExporter;

impl AnnotateExporter {
    /// Renders only canvas effects (background, padding, alignment, shadow, corner radius)
    /// around `source` without constructing `AnnotateState`.
    pub fn render_canvas_effects_only(
        source: &RgbaImage,
        effects: &CanvasEffects,
    ) -> Result<RgbaImage> {
        render_background_and_frame(source, effects, None)
    }

    /// Deterministic export pipeline for flat annotations or 3D mockup mode.
    pub fn render_final_image(snapshot: &AnnotateRenderSnapshot) -> Result<RgbaImage> {
        let src = &snapshot.source_image;
        if src.width() == 0 || src.height() == 0 {
            anyhow::bail!("source image cannot be empty");
        }
        let src_w = f64::from(src.width());
        let src_h = f64::from(src.height());
        let log_w = snapshot.source_logical_size.width.max(1.0);
        let log_h = snapshot.source_logical_size.height.max(1.0);
        let scale_x = src_w / log_w;
        let scale_y = src_h / log_h;

        let effective_bounds = if snapshot.is_combine_mode {
            snapshot.effective_content_bounds
        } else if let Some(crop) = snapshot.crop_rect {
            crop.standardized()
        } else {
            Rect::new(0.0, 0.0, log_w, log_h)
        };

        if snapshot.editor_mode == EditorMode::Mockup
            && let Some(mockup) = snapshot.mockup
        {
            let flat = Self::render_flat_layer(snapshot, effective_bounds, scale_x, scale_y)?;
            return render_background_and_frame(&flat, &snapshot.effects, Some(&mockup));
        }

        let has_bg = !matches!(snapshot.effects.background, BackgroundStyle::None);
        let padding = if snapshot.is_combine_mode || has_bg {
            snapshot.effects.padding.max(0.0)
        } else {
            0.0
        };
        let alignment_space =
            if !snapshot.is_combine_mode && snapshot.effects.alignment != ImageAlignment::Center {
                40.0
            } else {
                0.0
            };
        let total_size = if snapshot.is_combine_mode {
            Size::new(
                effective_bounds.width + padding * 2.0,
                effective_bounds.height + padding * 2.0,
            )
        } else {
            snapshot.effects.aspect_ratio.canvas_size(
                effective_bounds.size(),
                padding,
                alignment_space,
                snapshot.effects.orientation,
            )
        };

        let pixel_w = (total_size.width * scale_x).ceil().max(1.0) as i32;
        let pixel_h = (total_size.height * scale_y).ceil().max(1.0) as i32;

        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, pixel_w, pixel_h)
            .map_err(|e| anyhow::anyhow!("export surface failed: {e}"))?;
        {
            let cr = cairo::Context::new(&surface)
                .map_err(|e| anyhow::anyhow!("export context failed: {e}"))?;
            cr.scale(scale_x, scale_y);

            draw_background_to_cairo(&cr, &snapshot.effects, total_size.width, total_size.height)?;

            let alignment = if snapshot.is_combine_mode {
                ImageAlignment::Center
            } else {
                snapshot.effects.alignment
            };
            let origin = alignment.destination_origin(effective_bounds.size(), total_size);
            let image_rect = Rect::new(
                origin.x,
                origin.y,
                effective_bounds.width,
                effective_bounds.height,
            );

            let shadow_opacity = if has_bg {
                snapshot.effects.shadow.clamp(0.0, 1.0)
            } else {
                0.0
            };
            if shadow_opacity > 0.0 {
                draw_soft_shadow_outside_silhouette(
                    &cr,
                    image_rect,
                    Rect::new(0.0, 0.0, total_size.width, total_size.height),
                    snapshot.effects.corner_radius,
                    shadow_opacity,
                    crate::background::CANVAS_DEFAULT_SHADOW_RADIUS,
                    crate::background::CANVAS_DEFAULT_SHADOW_OFFSET_X,
                    crate::background::CANVAS_DEFAULT_SHADOW_OFFSET_Y,
                )?;
            }

            cr.save()?;
            if snapshot.effects.corner_radius > 0.0 {
                cairo_rounded_rect_path(&cr, image_rect, snapshot.effects.corner_radius);
                cr.clip();
            }

            Self::draw_source_image_slice(
                &cr,
                src,
                Size::new(log_w, log_h),
                effective_bounds,
                origin,
            )?;

            if !snapshot.is_combine_mode {
                cr.restore()?;
                cr.save()?;
            }

            Self::draw_annotations_pass(
                &cr,
                snapshot,
                effective_bounds,
                origin,
                Size::new(log_w, log_h),
            )?;

            cr.restore()?;
        }

        cairo_surface_to_rgba(&mut surface)
    }

    fn render_flat_layer(
        snapshot: &AnnotateRenderSnapshot,
        effective_bounds: Rect,
        scale_x: f64,
        scale_y: f64,
    ) -> Result<RgbaImage> {
        let log_w = snapshot.source_logical_size.width.max(1.0);
        let log_h = snapshot.source_logical_size.height.max(1.0);
        let pixel_w = (effective_bounds.width * scale_x).ceil().max(1.0) as i32;
        let pixel_h = (effective_bounds.height * scale_y).ceil().max(1.0) as i32;

        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, pixel_w, pixel_h)
            .map_err(|e| anyhow::anyhow!("mockup flat surface failed: {e}"))?;
        {
            let cr = cairo::Context::new(&surface)
                .map_err(|e| anyhow::anyhow!("mockup flat context failed: {e}"))?;
            cr.scale(scale_x, scale_y);
            Self::draw_source_image_slice(
                &cr,
                &snapshot.source_image,
                Size::new(log_w, log_h),
                effective_bounds,
                Point::ZERO,
            )?;
            Self::draw_annotations_pass(
                &cr,
                snapshot,
                effective_bounds,
                Point::ZERO,
                Size::new(log_w, log_h),
            )?;
        }
        cairo_surface_to_rgba(&mut surface)
    }

    fn draw_source_image_slice(
        cr: &cairo::Context,
        src: &RgbaImage,
        log_size: Size,
        effective_bounds: Rect,
        dest_origin: Point,
    ) -> Result<()> {
        let src_bounds = Rect::new(0.0, 0.0, log_size.width, log_size.height);
        let Some(visible) = effective_bounds.intersection(src_bounds) else {
            return Ok(());
        };
        let scale_x = f64::from(src.width()) / log_size.width;
        let scale_y = f64::from(src.height()) / log_size.height;

        let px0 = (visible.min_x() * scale_x).floor().max(0.0) as u32;
        let py0 = (visible.min_y() * scale_y).floor().max(0.0) as u32;
        let px1 = (visible.max_x() * scale_x)
            .ceil()
            .min(f64::from(src.width())) as u32;
        let py1 = (visible.max_y() * scale_y)
            .ceil()
            .min(f64::from(src.height())) as u32;
        if px1 <= px0 || py1 <= py0 {
            return Ok(());
        }
        let cropped = image::imageops::crop_imm(src, px0, py0, px1 - px0, py1 - py0).to_image();
        let surf = rgba_to_cairo_surface(&cropped)?;
        let dx = dest_origin.x + visible.min_x() - effective_bounds.min_x();
        let dy = dest_origin.y + visible.min_y() - effective_bounds.min_y();

        cr.save()?;
        cr.translate(dx, dy);
        cr.scale(
            visible.width / f64::from(px1 - px0),
            visible.height / f64::from(py1 - py0),
        );
        cr.set_source_surface(&surf, 0.0, 0.0)?;
        cr.paint()?;
        cr.restore()?;
        Ok(())
    }

    fn draw_annotations_pass(
        cr: &cairo::Context,
        snapshot: &AnnotateRenderSnapshot,
        effective_bounds: Rect,
        dest_origin: Point,
        log_size: Size,
    ) -> Result<()> {
        let dx = -effective_bounds.min_x() + dest_origin.x;
        let dy = -effective_bounds.min_y() + dest_origin.y;
        let blur_items: Vec<AnnotationItem> = snapshot
            .annotations
            .iter()
            .filter(|a| matches!(a.kind, AnnotationKind::Blur(_)))
            .cloned()
            .collect();

        let mut renderer = AnnotationRenderer::new(
            Some(&snapshot.source_image),
            log_size,
            &snapshot.embedded_images,
        );
        renderer.source_image_origin = Point::new(dx, dy);
        renderer.magnifier_blur_items = blur_items;

        let spotlights: Vec<AnnotationItem> = snapshot
            .annotations
            .iter()
            .filter(|a| matches!(a.kind, AnnotationKind::Spotlight))
            .map(|a| a.translated_by(dx, dy))
            .collect();
        if !spotlights.is_empty() {
            renderer.draw_spotlight_overlay(
                cr,
                &spotlights,
                Rect::new(
                    dest_origin.x,
                    dest_origin.y,
                    effective_bounds.width,
                    effective_bounds.height,
                ),
            )?;
        }

        for item in AnnotationItem::render_ordered(&snapshot.annotations) {
            if matches!(item.kind, AnnotationKind::Spotlight) {
                continue;
            }
            if let Some(crop) = snapshot.crop_rect
                && item.render_bounds().intersection(crop).is_none()
            {
                continue;
            }
            let shifted = item.translated_by(dx, dy);
            renderer.draw(cr, &shifted)?;
        }
        Ok(())
    }
}

// =============================================================================
// Internal Cairo & Pixel Helpers
// =============================================================================

fn apply_dash(cr: &cairo::Context, style: crate::models::LineDashStyle, stroke_width: f64) {
    let dashes = style.dash_lengths(stroke_width);
    cr.set_dash(&dashes, 0.0);
}

fn cairo_quad_to(cr: &cairo::Context, p0: Point, p1: Point, p2: Point) {
    let c1x = p0.x + (2.0 / 3.0) * (p1.x - p0.x);
    let c1y = p0.y + (2.0 / 3.0) * (p1.y - p0.y);
    let c2x = p2.x + (2.0 / 3.0) * (p1.x - p2.x);
    let c2y = p2.y + (2.0 / 3.0) * (p1.y - p2.y);
    cr.curve_to(c1x, c1y, c2x, c2y, p2.x, p2.y);
}

fn draw_polyline(
    cr: &cairo::Context,
    pts: &[Point],
    is_highlight: bool,
    stroke_width: f64,
    color: Color,
) -> Result<()> {
    if pts.len() < 2 {
        return Ok(());
    }
    cr.save()?;
    if is_highlight {
        cr.set_source_rgba(color.r, color.g, color.b, color.a * 0.4);
        cr.set_line_width(stroke_width * 3.0);
    } else {
        cr.set_source_rgba(color.r, color.g, color.b, color.a);
        cr.set_line_width(stroke_width);
    }
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    cr.move_to(pts[0].x, pts[0].y);
    for p in &pts[1..] {
        cr.line_to(p.x, p.y);
    }
    cr.stroke()?;
    cr.restore()?;
    Ok(())
}

fn draw_arrow_endpoint(
    cr: &cairo::Context,
    style: ArrowEndpointStyle,
    tip: Point,
    outward_angle: f64,
    stroke_width: f64,
) -> Result<()> {
    match style {
        ArrowEndpointStyle::None => {}
        ArrowEndpointStyle::Arrow => {
            let len = (stroke_width * 3.5).clamp(12.0, 24.0);
            let a = std::f64::consts::FRAC_PI_6;
            let p1 = Point::new(
                tip.x - len * (outward_angle - a).cos(),
                tip.y - len * (outward_angle - a).sin(),
            );
            let p2 = Point::new(
                tip.x - len * (outward_angle + a).cos(),
                tip.y - len * (outward_angle + a).sin(),
            );
            cr.move_to(tip.x, tip.y);
            cr.line_to(p1.x, p1.y);
            cr.move_to(tip.x, tip.y);
            cr.line_to(p2.x, p2.y);
            cr.stroke()?;
        }
        ArrowEndpointStyle::FilledArrow => {
            let len = (stroke_width * 3.5).clamp(12.0, 24.0);
            let a = std::f64::consts::FRAC_PI_6;
            let p1 = Point::new(
                tip.x - len * (outward_angle - a).cos(),
                tip.y - len * (outward_angle - a).sin(),
            );
            let p2 = Point::new(
                tip.x - len * (outward_angle + a).cos(),
                tip.y - len * (outward_angle + a).sin(),
            );
            cr.move_to(tip.x, tip.y);
            cr.line_to(p1.x, p1.y);
            cr.line_to(p2.x, p2.y);
            cr.close_path();
            cr.fill()?;
        }
        ArrowEndpointStyle::Dot => {
            let r = (stroke_width * 1.9).clamp(5.0, 14.0);
            cr.new_sub_path();
            cr.arc(tip.x, tip.y, r, 0.0, std::f64::consts::TAU);
            cr.fill()?;
        }
        ArrowEndpointStyle::Bar => {
            let half = (stroke_width * 2.2).clamp(6.0, 18.0);
            let nx = -outward_angle.sin();
            let ny = outward_angle.cos();
            cr.move_to(tip.x - nx * half, tip.y - ny * half);
            cr.line_to(tip.x + nx * half, tip.y + ny * half);
            cr.stroke()?;
        }
    }
    Ok(())
}

fn trace_tapered_polygon(cr: &cairo::Context, poly: &TaperedPolygon) {
    cr.new_path();
    cr.move_to(poly.tip.x, poly.tip.y);
    cr.line_to(poly.head_left.x, poly.head_left.y);
    for p in poly.left_shaft.iter().rev() {
        cr.line_to(p.x, p.y);
    }
    cr.arc(
        poly.start.x,
        poly.start.y,
        poly.tail_radius,
        poly.tail_start_angle,
        poly.tail_start_angle + std::f64::consts::PI,
    );
    for p in &poly.right_shaft {
        cr.line_to(p.x, p.y);
    }
    cr.line_to(poly.head_right.x, poly.head_right.y);
    cr.close_path();
}

fn trace_bubble_path(
    cr: &cairo::Context,
    rect: Rect,
    corner_radius: f64,
    tail_target: Option<Point>,
    font_size: f64,
) {
    let rect = rect.standardized();
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let Some(target) = tail_target else {
        cairo_rounded_rect_path(cr, rect, corner_radius);
        return;
    };
    let Some(tail) = TextBubbleGeometry::tail_geometry(rect, target, font_size) else {
        cairo_rounded_rect_path(cr, rect, corner_radius);
        return;
    };

    let r = corner_radius.clamp(0.0, rect.width.min(rect.height) * 0.5);
    let pi = std::f64::consts::PI;

    let append_tail = |cr: &cairo::Context| {
        let len1 = tail.entry.distance_to(tail.target).max(1e-4);
        let into = Point::new(
            (tail.target.x - tail.entry.x) / len1,
            (tail.target.y - tail.entry.y) / len1,
        );
        let len2 = tail.target.distance_to(tail.exit).max(1e-4);
        let out_of = Point::new(
            (tail.exit.x - tail.target.x) / len2,
            (tail.exit.y - tail.target.y) / len2,
        );
        let tip_inset = (tail.root_half_width * 0.7).max(2.0).min(len1 * 0.24);
        let root_ctrl = (tail.root_half_width * 0.9).min(len1 * 0.3);

        cr.curve_to(
            tail.entry.x + tail.tangent.x * root_ctrl,
            tail.entry.y + tail.tangent.y * root_ctrl,
            tail.target.x - into.x * tip_inset,
            tail.target.y - into.y * tip_inset,
            tail.target.x,
            tail.target.y,
        );
        cr.curve_to(
            tail.target.x + out_of.x * tip_inset,
            tail.target.y + out_of.y * tip_inset,
            tail.exit.x - tail.tangent.x * root_ctrl,
            tail.exit.y - tail.tangent.y * root_ctrl,
            tail.exit.x,
            tail.exit.y,
        );
    };

    let append_edge = |cr: &cairo::Context, end: Point, side: crate::models::TailSide| {
        if tail.side == side {
            cr.line_to(tail.entry.x, tail.entry.y);
            append_tail(cr);
        }
        cr.line_to(end.x, end.y);
    };

    cr.new_path();
    cr.move_to(rect.min_x() + r, rect.min_y());
    append_edge(
        cr,
        Point::new(rect.max_x() - r, rect.min_y()),
        crate::models::TailSide::MinY,
    );
    cr.arc(rect.max_x() - r, rect.min_y() + r, r, -pi * 0.5, 0.0);
    append_edge(
        cr,
        Point::new(rect.max_x(), rect.max_y() - r),
        crate::models::TailSide::MaxX,
    );
    cr.arc(rect.max_x() - r, rect.max_y() - r, r, 0.0, pi * 0.5);
    append_edge(
        cr,
        Point::new(rect.min_x() + r, rect.max_y()),
        crate::models::TailSide::MaxY,
    );
    cr.arc(rect.min_x() + r, rect.max_y() - r, r, pi * 0.5, pi);
    append_edge(
        cr,
        Point::new(rect.min_x(), rect.min_y() + r),
        crate::models::TailSide::MinX,
    );
    cr.arc(rect.min_x() + r, rect.min_y() + r, r, pi, pi * 1.5);
    cr.close_path();
}

fn trace_magnifier_shape(cr: &cairo::Context, shape: MagnifierShape, rect: Rect) {
    let rect = rect.standardized();
    match shape {
        MagnifierShape::Circle => {
            let c = rect.center();
            cr.save().ok();
            cr.new_sub_path();
            cr.translate(c.x, c.y);
            cr.scale((rect.width * 0.5).max(0.5), (rect.height * 0.5).max(0.5));
            cr.arc(0.0, 0.0, 1.0, 0.0, std::f64::consts::TAU);
            cr.restore().ok();
        }
        MagnifierShape::RoundedRect => {
            let r = MagnifierGeometry::corner_radius_for_lens(rect);
            cairo_rounded_rect_path(cr, rect, r);
        }
    }
}

// =============================================================================
// Pixel / Decorative Blur Filters
// =============================================================================

fn pixelate_rgba(src: &RgbaImage, block_size: f64) -> RgbaImage {
    let (w, h) = src.dimensions();
    let step = block_size.round().max(2.0) as u32;
    let mut out = RgbaImage::new(w, h);
    let mut by = 0u32;
    while by < h {
        let bh = step.min(h - by);
        let mut bx = 0u32;
        while bx < w {
            let bw = step.min(w - bx);
            let (mut sr, mut sg, mut sb, mut sa) = (0u64, 0u64, 0u64, 0u64);
            let count = u64::from(bw) * u64::from(bh);
            for y in by..(by + bh) {
                for x in bx..(bx + bw) {
                    let p = src.get_pixel(x, y);
                    sr += u64::from(p[0]);
                    sg += u64::from(p[1]);
                    sb += u64::from(p[2]);
                    sa += u64::from(p[3]);
                }
            }
            let avg = Rgba([
                (sr / count) as u8,
                (sg / count) as u8,
                (sb / count) as u8,
                (sa / count) as u8,
            ]);
            for y in by..(by + bh) {
                for x in bx..(bx + bw) {
                    out.put_pixel(x, y, avg);
                }
            }
            bx += step;
        }
        by += step;
    }
    out
}

fn hexagonal_pixelate_rgba(src: &RgbaImage, cell_size: f64) -> RgbaImage {
    let (w, h) = src.dimensions();
    let s = cell_size.max(3.0);
    let row_h = s * 0.8660254;
    let mut accum: HashMap<(i32, i32), [u64; 5]> = HashMap::new();
    let mut cell_ids = vec![(0i32, 0i32); (w as usize) * (h as usize)];

    for y in 0..h {
        let r_approx = (f64::from(y) / row_h).round() as i32;
        let x_off = if r_approx.rem_euclid(2) == 1 {
            s * 0.5
        } else {
            0.0
        };
        for x in 0..w {
            let q_approx = ((f64::from(x) - x_off) / s).round() as i32;
            let key = (q_approx, r_approx);
            cell_ids[(y as usize) * (w as usize) + (x as usize)] = key;
            let p = src.get_pixel(x, y);
            let entry = accum.entry(key).or_insert([0; 5]);
            entry[0] += u64::from(p[0]);
            entry[1] += u64::from(p[1]);
            entry[2] += u64::from(p[2]);
            entry[3] += u64::from(p[3]);
            entry[4] += 1;
        }
    }

    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let key = cell_ids[(y as usize) * (w as usize) + (x as usize)];
            let e = accum[&key];
            let c = e[4].max(1);
            out.put_pixel(
                x,
                y,
                Rgba([
                    (e[0] / c) as u8,
                    (e[1] / c) as u8,
                    (e[2] / c) as u8,
                    (e[3] / c) as u8,
                ]),
            );
        }
    }
    out
}

fn trace_torn_tape_path(cr: &cairo::Context, rect: Rect, seed: i32) {
    let min_x = rect.min_x();
    let max_x = rect.max_x();
    let min_y = rect.min_y();
    let max_y = rect.max_y();
    cr.new_path();
    cr.move_to(min_x, min_y);
    cr.line_to(max_x, min_y);
    let steps = (rect.height / 8.0).floor().max(3.0) as i32;
    for i in 1..=steps {
        let prog = f64::from(i) / f64::from(steps);
        let y = min_y + prog * rect.height;
        let trig = (y * 0.4 + f64::from(seed)).sin() * 2.5 + (y * 1.2).cos();
        cr.line_to(max_x + trig - 1.5, y);
    }
    cr.line_to(min_x, max_y);
    for i in (0..steps).rev() {
        let prog = f64::from(i) / f64::from(steps);
        let y = min_y + prog * rect.height;
        let trig = (y * 0.4 + f64::from(seed + 42)).sin() * 2.5 + (y * 1.2).cos();
        cr.line_to(min_x + trig + 1.5, y);
    }
    cr.close_path();
}

fn draw_crystallized_tape(cr: &cairo::Context, rect: Rect, spacing: f64) -> Result<()> {
    let seed = (rect.min_x() + rect.min_y()) as i32;
    cr.save()?;
    trace_torn_tape_path(cr, rect, seed);
    cr.set_source_rgba(0.92, 0.91, 0.98, 1.0);
    cr.fill_preserve()?;
    cr.clip();

    let step = spacing.max(6.0);
    let mut x = rect.min_x() + step * 0.5;
    while x < rect.max_x() {
        let mut y = rect.min_y() + step * 0.5;
        while y < rect.max_y() {
            let sv = (x * 0.05 + y * 0.1).sin();
            let ox = sv * (step * 0.25);
            let oy = (x * 0.05 + y * 0.1).cos() * (step * 0.25);
            let cx = x + ox;
            let cy = y + oy;
            let sz_seed = (x * 0.2 - y * 0.2).cos().abs();
            let r = (step * (0.12 + sz_seed * 0.12)).max(2.0);
            if sz_seed > 0.5 {
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.8);
            } else {
                cr.set_source_rgba(1.0, 0.95, 0.77, 0.7);
            }
            cr.new_path();
            cr.move_to(cx, cy - r);
            cairo_quad_to(
                cr,
                Point::new(cx, cy - r),
                Point::new(cx + r * 0.15, cy - r * 0.15),
                Point::new(cx + r, cy),
            );
            cairo_quad_to(
                cr,
                Point::new(cx + r, cy),
                Point::new(cx + r * 0.15, cy + r * 0.15),
                Point::new(cx, cy + r),
            );
            cairo_quad_to(
                cr,
                Point::new(cx, cy + r),
                Point::new(cx - r * 0.15, cy + r * 0.15),
                Point::new(cx - r, cy),
            );
            cairo_quad_to(
                cr,
                Point::new(cx - r, cy),
                Point::new(cx - r * 0.15, cy - r * 0.15),
                Point::new(cx, cy - r),
            );
            cr.close_path();
            cr.fill()?;
            y += step;
        }
        x += step;
    }
    cr.restore()?;
    Ok(())
}

fn draw_pointillism_tape(cr: &cairo::Context, rect: Rect, spacing: f64) -> Result<()> {
    let seed = (rect.min_x() + rect.min_y()) as i32;
    cr.save()?;
    trace_torn_tape_path(cr, rect, seed);
    cr.set_source_rgba(0.99, 0.94, 0.93, 1.0);
    cr.fill_preserve()?;
    cr.clip();

    let step = spacing.max(6.0);
    cr.set_source_rgba(0.94, 0.82, 0.80, 0.6);
    cr.set_line_width(1.0);
    let mut lx = rect.min_x() + step;
    while lx < rect.max_x() {
        cr.move_to(lx, rect.min_y());
        cr.line_to(lx, rect.max_y());
        lx += step;
    }
    let mut ly = rect.min_y() + step;
    while ly < rect.max_y() {
        cr.move_to(rect.min_x(), ly);
        cr.line_to(rect.max_x(), ly);
        ly += step;
    }
    cr.stroke()?;

    cr.set_source_rgba(1.0, 1.0, 1.0, 0.8);
    cr.set_line_width(1.2);
    let plus = (step * 0.12).max(1.5);
    let mut px = rect.min_x() + step * 0.5;
    while px < rect.max_x() {
        let mut py = rect.min_y() + step * 0.5;
        while py < rect.max_y() {
            if (px * 0.05 + py * 0.1).sin() > 0.0 {
                cr.move_to(px - plus, py);
                cr.line_to(px + plus, py);
                cr.move_to(px, py - plus);
                cr.line_to(px, py + plus);
                cr.stroke()?;
            }
            py += step;
        }
        px += step;
    }
    cr.restore()?;
    Ok(())
}

fn draw_halftone_tape(cr: &cairo::Context, rect: Rect, spacing: f64) -> Result<()> {
    let seed = (rect.min_x() + rect.min_y()) as i32;
    cr.save()?;
    trace_torn_tape_path(cr, rect, seed);
    cr.set_source_rgba(1.0, 0.97, 0.90, 1.0);
    cr.fill_preserve()?;
    cr.clip();

    let step = spacing.max(6.0);
    cr.set_source_rgba(0.98, 0.88, 0.65, 0.4);
    let bw = step * 0.5;
    let mut bx = rect.min_x() + step * 0.5;
    while bx < rect.max_x() {
        cr.rectangle(bx - bw * 0.5, rect.min_y(), bw, rect.height);
        bx += step;
    }
    let mut by = rect.min_y() + step * 0.5;
    while by < rect.max_y() {
        cr.rectangle(rect.min_x(), by - bw * 0.5, rect.width, bw);
        by += step;
    }
    cr.fill()?;
    cr.restore()?;
    Ok(())
}

fn draw_correction_tape(cr: &cairo::Context, rect: Rect, spacing: f64) -> Result<()> {
    let seed = (rect.min_x() + rect.min_y()) as i32;
    cr.save()?;
    trace_torn_tape_path(cr, rect, seed);
    cr.set_source_rgba(0.98, 0.98, 0.96, 1.0);
    cr.fill_preserve()?;
    cr.clip();

    let step = spacing.max(6.0);
    cr.set_source_rgba(0.90, 0.90, 0.86, 1.0);
    cr.set_line_width(step * 0.4);
    let start_x = rect.min_x() - rect.height;
    let end_x = rect.max_x() + rect.height;
    let mut x = start_x;
    while x < end_x {
        cr.move_to(x, rect.min_y());
        cr.line_to(x + rect.height, rect.max_y());
        x += step;
    }
    cr.stroke()?;
    cr.restore()?;
    Ok(())
}

fn draw_washi_tape(cr: &cairo::Context, rect: Rect, spacing: f64) -> Result<()> {
    let seed = (rect.min_x() + rect.min_y()) as i32;
    cr.save()?;
    trace_torn_tape_path(cr, rect, seed);
    cr.set_source_rgba(0.88, 0.95, 0.94, 1.0);
    cr.fill_preserve()?;
    cr.clip();

    let step = spacing.max(6.0);
    let dot_r = (step * 0.15).max(1.5);
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.65);
    let mut x = rect.min_x() + step * 0.5;
    while x < rect.max_x() {
        let mut y = rect.min_y() + step * 0.5;
        while y < rect.max_y() {
            cr.new_sub_path();
            cr.arc(x, y, dot_r, 0.0, std::f64::consts::TAU);
            y += step;
        }
        x += step;
    }
    cr.fill()?;
    cr.restore()?;
    Ok(())
}

// =============================================================================
// Stamp / Sticker Vector Drawing
// =============================================================================

fn draw_vector_sticker(
    cr: &cairo::Context,
    sticker: StampSticker,
    rect: Rect,
    outline: f64,
) -> Result<()> {
    let fill = sticker.fill_color();
    let fg = sticker.foreground_color();

    match sticker.shape() {
        StampStickerShape::Badge => {
            if outline > 0.0 {
                let outer = rect.inset(-outline, -outline);
                cairo_rounded_rect_path(cr, outer, outer.height * 0.5);
                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.fill()?;
            }
            cairo_rounded_rect_path(cr, rect, rect.height * 0.5);
            cr.set_source_rgba(fill.r, fill.g, fill.b, 1.0);
            cr.fill()?;

            let h = rect.height;
            let icon_side = h * 0.46;
            let icon_rect = Rect::new(
                rect.min_x() + h * 0.36,
                rect.center().y - icon_side * 0.5,
                icon_side,
                icon_side,
            );
            draw_sticker_glyph(cr, sticker, icon_rect, fg)?;

            if let Some(label) = sticker.label() {
                let layout = pangocairo::functions::create_layout(cr);
                let font_px = (h * 0.42).max(6.0);
                let mut desc = pango::FontDescription::from_string("Sans Heavy");
                desc.set_absolute_size(font_px * f64::from(pango::SCALE));
                layout.set_font_description(Some(&desc));
                layout.set_text(label);
                let (_, th) = layout.pixel_size();
                cr.save()?;
                cr.set_source_rgba(fg.r, fg.g, fg.b, 1.0);
                cr.move_to(
                    icon_rect.max_x() + h * 0.16,
                    rect.center().y - f64::from(th) * 0.5,
                );
                pangocairo::functions::show_layout(cr, &layout);
                cr.restore()?;
            }
        }
        StampStickerShape::Round => {
            let c = rect.center();
            let r = rect.width.min(rect.height) * 0.5;
            if outline > 0.0 {
                cr.new_sub_path();
                cr.arc(c.x, c.y, r + outline, 0.0, std::f64::consts::TAU);
                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.fill()?;
            }
            cr.new_sub_path();
            cr.arc(c.x, c.y, r, 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(fill.r, fill.g, fill.b, 1.0);
            cr.fill()?;

            let icon_side = rect.height * 0.54;
            let icon_rect = Rect::new(
                c.x - icon_side * 0.5,
                c.y - icon_side * 0.5,
                icon_side,
                icon_side,
            );
            draw_sticker_glyph(cr, sticker, icon_rect, fg)?;
        }
    }
    Ok(())
}

fn draw_sticker_glyph(
    cr: &cairo::Context,
    sticker: StampSticker,
    rect: Rect,
    fg: Color,
) -> Result<()> {
    let c = rect.center();
    let r = rect.width.min(rect.height) * 0.45;
    cr.save()?;
    cr.set_source_rgba(fg.r, fg.g, fg.b, 1.0);
    cr.set_line_width((r * 0.28).max(1.5));
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);

    match sticker {
        StampSticker::Approved | StampSticker::Done | StampSticker::Check => {
            cr.move_to(c.x - r * 0.6, c.y + r * 0.05);
            cr.line_to(c.x - r * 0.12, c.y + r * 0.52);
            cr.line_to(c.x + r * 0.65, c.y - r * 0.45);
            cr.stroke()?;
        }
        StampSticker::Rejected | StampSticker::Cross => {
            cr.move_to(c.x - r * 0.5, c.y - r * 0.5);
            cr.line_to(c.x + r * 0.5, c.y + r * 0.5);
            cr.move_to(c.x + r * 0.5, c.y - r * 0.5);
            cr.line_to(c.x - r * 0.5, c.y + r * 0.5);
            cr.stroke()?;
        }
        StampSticker::Blocked => {
            cr.arc(c.x, c.y, r * 0.78, 0.0, std::f64::consts::TAU);
            cr.move_to(c.x - r * 0.55, c.y - r * 0.55);
            cr.line_to(c.x + r * 0.55, c.y + r * 0.55);
            cr.stroke()?;
        }
        StampSticker::Warning => {
            cr.move_to(c.x, c.y - r * 0.72);
            cr.line_to(c.x, c.y + r * 0.2);
            cr.stroke()?;
            cr.new_sub_path();
            cr.arc(c.x, c.y + r * 0.58, r * 0.16, 0.0, std::f64::consts::TAU);
            cr.fill()?;
        }
        StampSticker::Question => {
            cr.arc(
                c.x,
                c.y - r * 0.28,
                r * 0.36,
                -std::f64::consts::PI,
                std::f64::consts::FRAC_PI_4,
            );
            cr.line_to(c.x, c.y + r * 0.25);
            cr.stroke()?;
            cr.new_sub_path();
            cr.arc(c.x, c.y + r * 0.62, r * 0.15, 0.0, std::f64::consts::TAU);
            cr.fill()?;
        }
        StampSticker::Heart => {
            cr.move_to(c.x, c.y + r * 0.75);
            cr.curve_to(
                c.x - r * 1.1,
                c.y + r * 0.1,
                c.x - r * 0.85,
                c.y - r * 0.85,
                c.x,
                c.y - r * 0.3,
            );
            cr.curve_to(
                c.x + r * 0.85,
                c.y - r * 0.85,
                c.x + r * 1.1,
                c.y + r * 0.1,
                c.x,
                c.y + r * 0.75,
            );
            cr.fill()?;
        }
        StampSticker::Star | StampSticker::New => {
            for i in 0..10 {
                let rad = if i % 2 == 0 { r * 0.85 } else { r * 0.38 };
                let a = (i as f64) * std::f64::consts::PI / 5.0 - std::f64::consts::FRAC_PI_2;
                let px = c.x + rad * a.cos();
                let py = c.y + rad * a.sin();
                if i == 0 {
                    cr.move_to(px, py);
                } else {
                    cr.line_to(px, py);
                }
            }
            cr.close_path();
            cr.fill()?;
        }
        StampSticker::Hot | StampSticker::Fire => {
            cr.move_to(c.x, c.y - r * 0.85);
            cr.curve_to(
                c.x + r * 0.85,
                c.y - r * 0.1,
                c.x + r * 0.7,
                c.y + r * 0.8,
                c.x,
                c.y + r * 0.8,
            );
            cr.curve_to(
                c.x - r * 0.7,
                c.y + r * 0.8,
                c.x - r * 0.85,
                c.y - r * 0.1,
                c.x,
                c.y - r * 0.85,
            );
            cr.fill()?;
        }
        StampSticker::Smile => {
            cr.arc(
                c.x - r * 0.32,
                c.y - r * 0.25,
                r * 0.13,
                0.0,
                std::f64::consts::TAU,
            );
            cr.fill()?;
            cr.new_sub_path();
            cr.arc(
                c.x + r * 0.32,
                c.y - r * 0.25,
                r * 0.13,
                0.0,
                std::f64::consts::TAU,
            );
            cr.fill()?;
            cr.new_sub_path();
            cr.arc(
                c.x,
                c.y + r * 0.05,
                r * 0.48,
                0.2,
                std::f64::consts::PI - 0.2,
            );
            cr.stroke()?;
        }
        StampSticker::Eyes => {
            for dx in [-r * 0.38, r * 0.38] {
                cr.new_sub_path();
                cr.arc(c.x + dx, c.y, r * 0.26, 0.0, std::f64::consts::TAU);
                cr.stroke()?;
                cr.new_sub_path();
                cr.arc(
                    c.x + dx + r * 0.07,
                    c.y,
                    r * 0.11,
                    0.0,
                    std::f64::consts::TAU,
                );
                cr.fill()?;
            }
        }
        _ => {
            // Crisp geometric emblem for remaining badges/icons (LGTM, TODO, WIP, BUG, FIXED, BETA, NOTE, FYI, ThumbsUp, Idea, Pin, Party)
            cr.arc(c.x, c.y, r * 0.65, 0.0, std::f64::consts::TAU);
            cr.stroke()?;
            cr.new_sub_path();
            cr.arc(c.x, c.y, r * 0.25, 0.0, std::f64::consts::TAU);
            cr.fill()?;
        }
    }
    cr.restore()?;
    Ok(())
}

fn draw_emoji_stamp(cr: &cairo::Context, emoji: &str, rect: Rect, outline: f64) -> Result<()> {
    let side = rect.width.min(rect.height).round().max(16.0) as i32;
    let mut glyph_surf = cairo::ImageSurface::create(cairo::Format::ARgb32, side, side)
        .map_err(|e| anyhow::anyhow!("emoji surface failed: {e}"))?;
    {
        let gcr = cairo::Context::new(&glyph_surf)
            .map_err(|e| anyhow::anyhow!("emoji context failed: {e}"))?;
        let layout = pangocairo::functions::create_layout(&gcr);
        let mut desc = pango::FontDescription::from_string("Noto Color Emoji, Sans");
        desc.set_absolute_size(f64::from(side) * 0.72 * f64::from(pango::SCALE));
        layout.set_font_description(Some(&desc));
        layout.set_text(emoji);
        let (tw, th) = layout.pixel_size();
        gcr.set_source_rgba(0.15, 0.15, 0.18, 1.0);
        gcr.move_to(
            (f64::from(side) - f64::from(tw)) * 0.5,
            (f64::from(side) - f64::from(th)) * 0.5,
        );
        pangocairo::functions::show_layout(&gcr, &layout);
    }

    if outline > 0.0 {
        draw_surface_die_cut(cr, &mut glyph_surf, rect, outline)?;
    }

    cr.save()?;
    cr.translate(rect.x, rect.y);
    cr.scale(rect.width / f64::from(side), rect.height / f64::from(side));
    cr.set_source_surface(&glyph_surf, 0.0, 0.0)?;
    cr.paint()?;
    cr.restore()?;
    Ok(())
}

fn draw_image_stamp(cr: &cairo::Context, png_data: &[u8], rect: Rect, outline: f64) -> Result<()> {
    let img = image::load_from_memory(png_data)?.to_rgba8();
    let mut surf = rgba_to_cairo_surface(&img)?;
    if outline > 0.0 {
        draw_surface_die_cut(cr, &mut surf, rect, outline)?;
    }
    cr.save()?;
    cr.translate(rect.x, rect.y);
    cr.scale(
        rect.width / f64::from(img.width().max(1)),
        rect.height / f64::from(img.height().max(1)),
    );
    cr.set_source_surface(&surf, 0.0, 0.0)?;
    cr.paint()?;
    cr.restore()?;
    Ok(())
}

fn draw_surface_die_cut(
    cr: &cairo::Context,
    surf: &mut cairo::ImageSurface,
    rect: Rect,
    outline: f64,
) -> Result<()> {
    let rgba = cairo_surface_to_rgba(surf)?;
    let mut sil = RgbaImage::new(rgba.width(), rgba.height());
    for (dst, src) in sil.pixels_mut().zip(rgba.pixels()) {
        *dst = Rgba([255, 255, 255, src[3]]);
    }
    let sil_surf = rgba_to_cairo_surface(&sil)?;
    let sx = rect.width / f64::from(sil.width().max(1));
    let sy = rect.height / f64::from(sil.height().max(1));

    let steps = 24;
    for i in 0..steps {
        let angle = (f64::from(i) / f64::from(steps)) * std::f64::consts::TAU;
        let ox = angle.cos() * outline;
        let oy = angle.sin() * outline;
        cr.save()?;
        cr.translate(rect.x + ox, rect.y + oy);
        cr.scale(sx, sy);
        cr.set_source_surface(&sil_surf, 0.0, 0.0)?;
        cr.paint()?;
        cr.restore()?;
    }
    cr.save()?;
    cr.translate(rect.x, rect.y);
    cr.scale(sx, sy);
    cr.set_source_surface(&sil_surf, 0.0, 0.0)?;
    cr.paint()?;
    cr.restore()?;
    Ok(())
}
