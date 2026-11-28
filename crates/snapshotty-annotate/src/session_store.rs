use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use snapshotty_core::{Color, Point, Rect, Size, SnapshottyPaths};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;

use crate::adjustments::ImageAdjustments;
use crate::background::{
    AspectRatioOption, AspectRatioOrientation, BackgroundStyle, BlurredBackgroundEffect,
    CanvasEffects, GradientPreset, ImageAlignment,
};
use crate::models::{
    AnnotationItem, AnnotationKind, AnnotationProperties, ArrowEndpointStyle, ArrowGeometry,
    ArrowStyle, ArrowType, BlurType, LineDashStyle, MagnifierGeometry, MagnifierShape, MeasureAxis,
    MeasureGeometry, MeasureKind, MeasureUnit, StampAnnotation, StampContent, StampImage,
    StampSticker, TextStyle, TranslatedTextBlock, TranslationCoverStyle, TranslationTextAlignment,
    WatermarkStyle,
};

pub const ANNOTATION_SESSION_SCHEMA_VERSION: u32 = 1;

// =============================================================================
// Persisted Models (Manifest Schema v1)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedFileSignature {
    pub file_size: u64,
    pub modified_at_milliseconds: i64,
    pub path_extension: String,
}

impl PersistedFileSignature {
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        Some(Self {
            file_size: meta.len(),
            modified_at_milliseconds: modified_ms,
            path_extension: ext,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedCombineSession {
    pub mode_raw_value: String,
    pub direction_raw_value: String,
    pub gap: f64,
    pub free_bounds_by_annotation_id: HashMap<String, Rect>,
    pub stitch_rows: Option<Vec<Vec<String>>>,
    pub overlay_annotation_ids: Option<Vec<String>>,
    pub layout_revision: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedCanvasEffects {
    pub background_style: PersistedBackgroundStyle,
    pub is_blurred_background_enabled: bool,
    pub blurred_background_effect: String,
    pub padding: f64,
    pub inset: f64,
    pub auto_balance: bool,
    pub shadow_intensity: f64,
    pub corner_radius: f64,
    pub image_alignment: String,
    pub aspect_ratio: String,
    pub aspect_ratio_orientation: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedBackgroundStyle {
    pub kind: String,
    pub gradient_preset_raw_value: Option<String>,
    pub path_string: Option<String>,
    pub solid_color: Option<Color>,
}

impl From<&CanvasEffects> for PersistedCanvasEffects {
    fn from(e: &CanvasEffects) -> Self {
        let background_style = match &e.background {
            BackgroundStyle::None => PersistedBackgroundStyle {
                kind: "none".to_string(),
                gradient_preset_raw_value: None,
                path_string: None,
                solid_color: None,
            },
            BackgroundStyle::Gradient(g) => PersistedBackgroundStyle {
                kind: "gradient".to_string(),
                gradient_preset_raw_value: Some(g.raw_value().to_string()),
                path_string: None,
                solid_color: None,
            },
            BackgroundStyle::Wallpaper(p) => PersistedBackgroundStyle {
                kind: "wallpaper".to_string(),
                gradient_preset_raw_value: None,
                path_string: Some(p.to_string_lossy().into_owned()),
                solid_color: None,
            },
            BackgroundStyle::Blurred(p) => PersistedBackgroundStyle {
                kind: "blurred".to_string(),
                gradient_preset_raw_value: None,
                path_string: Some(p.to_string_lossy().into_owned()),
                solid_color: None,
            },
            BackgroundStyle::SolidColor(c) => PersistedBackgroundStyle {
                kind: "solidColor".to_string(),
                gradient_preset_raw_value: None,
                path_string: None,
                solid_color: Some(*c),
            },
        };
        Self {
            background_style,
            is_blurred_background_enabled: e.is_blurred_background_enabled,
            blurred_background_effect: e.blur_effect.raw_value().to_string(),
            padding: e.padding,
            inset: e.inset,
            auto_balance: e.auto_balance,
            shadow_intensity: e.shadow,
            corner_radius: e.corner_radius,
            image_alignment: e.alignment.raw_value().to_string(),
            aspect_ratio: e.aspect_ratio.raw_value().to_string(),
            aspect_ratio_orientation: e.orientation.raw_value().to_string(),
        }
    }
}

impl PersistedCanvasEffects {
    pub fn to_canvas_effects(&self) -> CanvasEffects {
        let background = match self.background_style.kind.as_str() {
            "gradient" => self
                .background_style
                .gradient_preset_raw_value
                .as_deref()
                .and_then(GradientPreset::from_raw)
                .map(BackgroundStyle::Gradient)
                .unwrap_or(BackgroundStyle::None),
            "wallpaper" => self
                .background_style
                .path_string
                .as_ref()
                .map(|p| BackgroundStyle::Wallpaper(PathBuf::from(p)))
                .unwrap_or(BackgroundStyle::None),
            "blurred" => self
                .background_style
                .path_string
                .as_ref()
                .map(|p| BackgroundStyle::Blurred(PathBuf::from(p)))
                .unwrap_or(BackgroundStyle::None),
            "solidColor" => self
                .background_style
                .solid_color
                .map(BackgroundStyle::SolidColor)
                .unwrap_or(BackgroundStyle::None),
            _ => BackgroundStyle::None,
        };
        CanvasEffects {
            background,
            is_blurred_background_enabled: self.is_blurred_background_enabled,
            blur_effect: BlurredBackgroundEffect::from_raw(&self.blurred_background_effect)
                .unwrap_or_default(),
            padding: self.padding,
            inset: self.inset,
            auto_balance: self.auto_balance,
            shadow: self.shadow_intensity,
            corner_radius: self.corner_radius,
            aspect_ratio: AspectRatioOption::from_raw(&self.aspect_ratio).unwrap_or_default(),
            orientation: AspectRatioOrientation::from_raw(&self.aspect_ratio_orientation)
                .unwrap_or_default(),
            alignment: ImageAlignment::from_raw(&self.image_alignment).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedAnnotationKindTag {
    Path,
    Rectangle,
    FilledRectangle,
    Oval,
    Arrow,
    Line,
    Text,
    Highlight,
    Blur,
    Counter,
    Watermark,
    EmbeddedImage,
    Spotlight,
    Measurement,
    Translation,
    Magnifier,
    Stamp,
    Unknown,
}

impl PersistedAnnotationKindTag {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Rectangle => "rectangle",
            Self::FilledRectangle => "filledRectangle",
            Self::Oval => "oval",
            Self::Arrow => "arrow",
            Self::Line => "line",
            Self::Text => "text",
            Self::Highlight => "highlight",
            Self::Blur => "blur",
            Self::Counter => "counter",
            Self::Watermark => "watermark",
            Self::EmbeddedImage => "embeddedImage",
            Self::Spotlight => "spotlight",
            Self::Measurement => "measurement",
            Self::Translation => "translation",
            Self::Magnifier => "magnifier",
            Self::Stamp => "stamp",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_raw(raw: &str) -> Self {
        match raw.trim() {
            "path" => Self::Path,
            "rectangle" => Self::Rectangle,
            "filledRectangle" => Self::FilledRectangle,
            "oval" => Self::Oval,
            "arrow" => Self::Arrow,
            "line" => Self::Line,
            "text" => Self::Text,
            "highlight" => Self::Highlight,
            "blur" => Self::Blur,
            "counter" => Self::Counter,
            "watermark" => Self::Watermark,
            "embeddedImage" => Self::EmbeddedImage,
            "spotlight" => Self::Spotlight,
            "measurement" => Self::Measurement,
            "translation" => Self::Translation,
            "magnifier" => Self::Magnifier,
            "stamp" => Self::Stamp,
            _ => Self::Unknown,
        }
    }
}

impl Serialize for PersistedAnnotationKindTag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.raw_value())
    }
}

impl<'de> Deserialize<'de> for PersistedAnnotationKindTag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from_raw(&s))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedArrowGeometry {
    pub start: Point,
    pub end: Point,
    pub style: String,
    pub control_point: Option<Point>,
    pub arrow_type: Option<String>,
    pub start_head: Option<String>,
    pub end_head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedMeasureGeometry {
    pub kind: String,
    pub axis: Option<String>,
    pub origin: Option<Point>,
    pub pixel_scale: Size,
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedMagnifierGeometry {
    pub source_center: Point,
    pub zoom: f64,
    pub shape: Option<String>,
    pub shows_connector: Option<bool>,
    pub shows_shadow: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTranslatedTextBlock {
    pub source_text: String,
    pub translated_text: String,
    pub source_language: Option<String>,
    pub target_language: String,
    pub cover: String,
    pub alignment: String,
    pub is_bold: bool,
    pub is_font_size_manual: bool,
    pub base_font_size: Option<f64>,
    pub group_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedStamp {
    pub content: String,
    pub sticker: Option<String>,
    pub emoji: Option<String>,
    pub image_id: Option<Uuid>,
    pub image_png: Option<Vec<u8>>,
    pub image_width: Option<f64>,
    pub image_height: Option<f64>,
    pub is_sticker_style: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAnnotationType {
    pub kind: PersistedAnnotationKindTag,
    pub points: Option<Vec<Point>>,
    pub arrow: Option<PersistedArrowGeometry>,
    pub line_start: Option<Point>,
    pub line_end: Option<Point>,
    pub text: Option<String>,
    pub blur_type: Option<String>,
    pub counter_value: Option<i32>,
    pub embedded_image_asset_id: Option<Uuid>,
    pub measure: Option<PersistedMeasureGeometry>,
    pub translation: Option<PersistedTranslatedTextBlock>,
    pub magnifier: Option<PersistedMagnifierGeometry>,
    pub stamp: Option<PersistedStamp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAnnotationProperties {
    pub stroke_color: Color,
    pub fill_color: Color,
    pub stroke_width: f64,
    pub line_style: Option<String>,
    pub corner_radius: f64,
    pub font_size: f64,
    pub font_name: String,
    pub opacity: f64,
    pub rotation_degrees: f64,
    pub watermark_style: String,
    pub spotlight_opacity: f64,
    pub text_style: Option<String>,
    pub callout_tail_target: Option<Point>,
    pub counter_arrow_target: Option<Point>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAnnotationItem {
    pub id: Uuid,
    #[serde(rename = "type")]
    pub kind_payload: PersistedAnnotationType,
    pub bounds: Rect,
    pub properties: PersistedAnnotationProperties,
}

impl PersistedAnnotationItem {
    pub fn from_item(item: &AnnotationItem) -> Self {
        let p = &item.properties;
        let properties = PersistedAnnotationProperties {
            stroke_color: p.stroke_color,
            fill_color: p.fill_color,
            stroke_width: p.stroke_width,
            line_style: Some(p.line_style.raw_value().to_string()),
            corner_radius: p.corner_radius,
            font_size: p.font_size,
            font_name: p.font_name.clone(),
            opacity: p.opacity,
            rotation_degrees: p.rotation_degrees,
            watermark_style: p.watermark_style.raw_value().to_string(),
            spotlight_opacity: p.spotlight_opacity,
            text_style: Some(p.text_style.raw_value().to_string()),
            callout_tail_target: p.callout_tail_target,
            counter_arrow_target: p.counter_arrow_target,
        };

        let mut payload = PersistedAnnotationType {
            kind: PersistedAnnotationKindTag::Unknown,
            points: None,
            arrow: None,
            line_start: None,
            line_end: None,
            text: None,
            blur_type: None,
            counter_value: None,
            embedded_image_asset_id: None,
            measure: None,
            translation: None,
            magnifier: None,
            stamp: None,
        };

        match &item.kind {
            AnnotationKind::Path(pts) => {
                payload.kind = PersistedAnnotationKindTag::Path;
                payload.points = Some(pts.clone());
            }
            AnnotationKind::Rectangle => payload.kind = PersistedAnnotationKindTag::Rectangle,
            AnnotationKind::FilledRectangle => {
                payload.kind = PersistedAnnotationKindTag::FilledRectangle
            }
            AnnotationKind::Oval => payload.kind = PersistedAnnotationKindTag::Oval,
            AnnotationKind::Arrow(g) => {
                payload.kind = PersistedAnnotationKindTag::Arrow;
                payload.arrow = Some(PersistedArrowGeometry {
                    start: g.start,
                    end: g.end,
                    style: g.style.raw_value().to_string(),
                    control_point: g.control_point,
                    arrow_type: Some(g.arrow_type.raw_value().to_string()),
                    start_head: Some(g.start_head.raw_value().to_string()),
                    end_head: Some(g.end_head.raw_value().to_string()),
                });
            }
            AnnotationKind::Line { start, end } => {
                payload.kind = PersistedAnnotationKindTag::Line;
                payload.line_start = Some(*start);
                payload.line_end = Some(*end);
            }
            AnnotationKind::Text(t) => {
                payload.kind = PersistedAnnotationKindTag::Text;
                payload.text = Some(t.clone());
            }
            AnnotationKind::Highlight(pts) => {
                payload.kind = PersistedAnnotationKindTag::Highlight;
                payload.points = Some(pts.clone());
            }
            AnnotationKind::Blur(bt) => {
                payload.kind = PersistedAnnotationKindTag::Blur;
                payload.blur_type = Some(bt.raw_value().to_string());
            }
            AnnotationKind::Counter(v) => {
                payload.kind = PersistedAnnotationKindTag::Counter;
                payload.counter_value = Some(*v);
            }
            AnnotationKind::Watermark(t) => {
                payload.kind = PersistedAnnotationKindTag::Watermark;
                payload.text = Some(t.clone());
            }
            AnnotationKind::EmbeddedImage(id) => {
                payload.kind = PersistedAnnotationKindTag::EmbeddedImage;
                payload.embedded_image_asset_id = Some(*id);
            }
            AnnotationKind::Spotlight => payload.kind = PersistedAnnotationKindTag::Spotlight,
            AnnotationKind::Measurement(m) => {
                payload.kind = PersistedAnnotationKindTag::Measurement;
                payload.measure = Some(PersistedMeasureGeometry {
                    kind: match m.kind {
                        MeasureKind::Span => "span".to_string(),
                        MeasureKind::Box => "box".to_string(),
                    },
                    axis: Some(match m.axis {
                        MeasureAxis::Both => "both".to_string(),
                        MeasureAxis::Horizontal => "horizontal".to_string(),
                        MeasureAxis::Vertical => "vertical".to_string(),
                    }),
                    origin: (m.kind == MeasureKind::Span).then_some(m.origin),
                    pixel_scale: m.pixel_scale,
                    unit: Some(match m.unit {
                        MeasureUnit::Points => "points".to_string(),
                        MeasureUnit::Pixels => "pixels".to_string(),
                    }),
                });
            }
            AnnotationKind::Magnifier(mg) => {
                payload.kind = PersistedAnnotationKindTag::Magnifier;
                payload.magnifier = Some(PersistedMagnifierGeometry {
                    source_center: mg.source_center,
                    zoom: mg.zoom,
                    shape: Some(match mg.shape {
                        MagnifierShape::Circle => "circle".to_string(),
                        MagnifierShape::RoundedRect => "roundedRect".to_string(),
                    }),
                    shows_connector: Some(mg.shows_connector),
                    shows_shadow: Some(mg.shows_shadow),
                });
            }
            AnnotationKind::Translation(tb) => {
                payload.kind = PersistedAnnotationKindTag::Translation;
                payload.translation = Some(PersistedTranslatedTextBlock {
                    source_text: tb.source_text.clone(),
                    translated_text: tb.translated_text.clone(),
                    source_language: tb.source_language.clone(),
                    target_language: tb.target_language.clone(),
                    cover: tb.cover.raw_value().to_string(),
                    alignment: tb.alignment.raw_value().to_string(),
                    is_bold: tb.is_bold,
                    is_font_size_manual: tb.is_font_size_manual,
                    base_font_size: Some(tb.base_font_size),
                    group_id: tb.group_id,
                });
            }
            AnnotationKind::Stamp(st) => {
                payload.kind = PersistedAnnotationKindTag::Stamp;
                payload.stamp = Some(match &st.content {
                    StampContent::Sticker(s) => PersistedStamp {
                        content: "sticker".to_string(),
                        sticker: Some(s.raw_value().to_string()),
                        emoji: None,
                        image_id: None,
                        image_png: None,
                        image_width: None,
                        image_height: None,
                        is_sticker_style: Some(st.is_sticker_style),
                    },
                    StampContent::Emoji(e) => PersistedStamp {
                        content: "emoji".to_string(),
                        sticker: None,
                        emoji: Some(e.clone()),
                        image_id: None,
                        image_png: None,
                        image_width: None,
                        image_height: None,
                        is_sticker_style: Some(st.is_sticker_style),
                    },
                    StampContent::Image(img) => PersistedStamp {
                        content: "image".to_string(),
                        sticker: None,
                        emoji: None,
                        image_id: Some(img.id),
                        image_png: Some(img.png_data.clone()),
                        image_width: Some(img.pixel_size.width),
                        image_height: Some(img.pixel_size.height),
                        is_sticker_style: Some(st.is_sticker_style),
                    },
                });
            }
        }

        Self {
            id: item.id,
            kind_payload: payload,
            bounds: item.bounds,
            properties,
        }
    }

    /// Converts to runtime `AnnotationItem`, returning `None` for unknown kinds or malformed fields.
    pub fn to_item(&self) -> Option<AnnotationItem> {
        let t = &self.kind_payload;
        let kind = match t.kind {
            PersistedAnnotationKindTag::Path => {
                AnnotationKind::Path(t.points.clone().unwrap_or_default())
            }
            PersistedAnnotationKindTag::Rectangle => AnnotationKind::Rectangle,
            PersistedAnnotationKindTag::FilledRectangle => AnnotationKind::FilledRectangle,
            PersistedAnnotationKindTag::Oval => AnnotationKind::Oval,
            PersistedAnnotationKindTag::Arrow => {
                let a = t.arrow.as_ref()?;
                AnnotationKind::Arrow(ArrowGeometry::new(
                    a.start,
                    a.end,
                    ArrowStyle::from_raw(&a.style).unwrap_or_default(),
                    a.control_point,
                    a.arrow_type
                        .as_deref()
                        .and_then(ArrowType::from_raw)
                        .unwrap_or_default(),
                    a.start_head
                        .as_deref()
                        .and_then(ArrowEndpointStyle::from_raw)
                        .unwrap_or(ArrowEndpointStyle::None),
                    a.end_head
                        .as_deref()
                        .and_then(ArrowEndpointStyle::from_raw)
                        .unwrap_or(ArrowEndpointStyle::Arrow),
                ))
            }
            PersistedAnnotationKindTag::Line => AnnotationKind::Line {
                start: t.line_start?,
                end: t.line_end?,
            },
            PersistedAnnotationKindTag::Text => {
                AnnotationKind::Text(t.text.clone().unwrap_or_default())
            }
            PersistedAnnotationKindTag::Highlight => {
                AnnotationKind::Highlight(t.points.clone().unwrap_or_default())
            }
            PersistedAnnotationKindTag::Blur => AnnotationKind::Blur(
                t.blur_type
                    .as_deref()
                    .and_then(BlurType::from_raw)
                    .unwrap_or_default(),
            ),
            PersistedAnnotationKindTag::Counter => {
                AnnotationKind::Counter(t.counter_value.unwrap_or(1))
            }
            PersistedAnnotationKindTag::Watermark => {
                AnnotationKind::Watermark(t.text.clone().unwrap_or_default())
            }
            PersistedAnnotationKindTag::EmbeddedImage => {
                AnnotationKind::EmbeddedImage(t.embedded_image_asset_id?)
            }
            PersistedAnnotationKindTag::Spotlight => AnnotationKind::Spotlight,
            PersistedAnnotationKindTag::Measurement => {
                let m = t.measure.as_ref()?;
                if !m.pixel_scale.width.is_finite()
                    || !m.pixel_scale.height.is_finite()
                    || m.pixel_scale.width <= 0.0
                    || m.pixel_scale.height <= 0.0
                {
                    return None;
                }
                let kind = match m.kind.as_str() {
                    "span" => MeasureKind::Span,
                    "box" => MeasureKind::Box,
                    _ => return None,
                };
                if kind == MeasureKind::Span && m.origin.is_none() {
                    return None;
                }
                let axis = match m.axis.as_deref() {
                    Some("horizontal") => MeasureAxis::Horizontal,
                    Some("vertical") => MeasureAxis::Vertical,
                    _ => MeasureAxis::Both,
                };
                let unit = match m.unit.as_deref() {
                    Some("pixels") => MeasureUnit::Pixels,
                    _ => MeasureUnit::Points,
                };
                AnnotationKind::Measurement(MeasureGeometry {
                    kind,
                    bounds: self.bounds,
                    origin: m.origin.unwrap_or(Point::ZERO),
                    axis,
                    pixel_scale: m.pixel_scale,
                    unit,
                })
            }
            PersistedAnnotationKindTag::Translation => {
                let tb = t.translation.as_ref()?;
                AnnotationKind::Translation(TranslatedTextBlock {
                    source_text: tb.source_text.clone(),
                    translated_text: tb.translated_text.clone(),
                    source_language: tb.source_language.clone(),
                    target_language: tb.target_language.clone(),
                    cover: TranslationCoverStyle::from_raw(&tb.cover).unwrap_or_default(),
                    alignment: TranslationTextAlignment::from_raw(&tb.alignment)
                        .unwrap_or_default(),
                    is_bold: tb.is_bold,
                    is_font_size_manual: tb.is_font_size_manual,
                    base_font_size: tb.base_font_size.unwrap_or(14.0),
                    group_id: tb.group_id,
                })
            }
            PersistedAnnotationKindTag::Magnifier => {
                let mg = t.magnifier.as_ref()?;
                if !mg.source_center.x.is_finite() || !mg.source_center.y.is_finite() {
                    return None;
                }
                let shape = match mg.shape.as_deref() {
                    Some("roundedRect") => MagnifierShape::RoundedRect,
                    _ => MagnifierShape::Circle,
                };
                AnnotationKind::Magnifier(MagnifierGeometry::new(
                    self.bounds,
                    mg.source_center,
                    mg.zoom,
                    shape,
                    mg.shows_connector.unwrap_or(true),
                    mg.shows_shadow.unwrap_or(true),
                ))
            }
            PersistedAnnotationKindTag::Stamp => {
                let st = t.stamp.as_ref()?;
                let content = match st.content.as_str() {
                    "sticker" => {
                        let s = st.sticker.as_deref().and_then(StampSticker::from_raw)?;
                        StampContent::Sticker(s)
                    }
                    "emoji" => {
                        let e = st.emoji.as_ref().filter(|s| !s.is_empty())?;
                        StampContent::Emoji(e.clone())
                    }
                    "image" => {
                        let png = st.image_png.as_ref().filter(|d| !d.is_empty())?;
                        StampContent::Image(StampImage::new(
                            st.image_id.unwrap_or_else(Uuid::new_v4),
                            png.clone(),
                            Size::new(
                                st.image_width.unwrap_or(1.0),
                                st.image_height.unwrap_or(1.0),
                            ),
                        ))
                    }
                    _ => return None,
                };
                AnnotationKind::Stamp(StampAnnotation::new(
                    content,
                    st.is_sticker_style.unwrap_or(true),
                ))
            }
            PersistedAnnotationKindTag::Unknown => return None,
        };

        let pr = &self.properties;
        let properties = AnnotationProperties {
            stroke_color: pr.stroke_color,
            fill_color: pr.fill_color,
            stroke_width: pr.stroke_width,
            line_style: pr
                .line_style
                .as_deref()
                .and_then(LineDashStyle::from_raw)
                .unwrap_or_default(),
            corner_radius: pr.corner_radius,
            font_size: pr.font_size,
            font_name: pr.font_name.clone(),
            opacity: pr.opacity,
            rotation_degrees: pr.rotation_degrees,
            watermark_style: WatermarkStyle::from_raw(&pr.watermark_style).unwrap_or_default(),
            spotlight_opacity: pr.spotlight_opacity,
            text_style: pr
                .text_style
                .as_deref()
                .and_then(TextStyle::from_raw)
                .unwrap_or_default(),
            callout_tail_target: pr.callout_tail_target,
            counter_arrow_target: pr.counter_arrow_target,
        };

        Some(AnnotationItem::with_id(
            self.id,
            kind,
            self.bounds,
            properties,
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedAnnotationSession {
    pub schema_version: u32,
    pub source_file_path: String,
    pub source_file_path_hash: String,
    pub source_signature: PersistedFileSignature,
    pub original_file_name: String,
    pub cutout_file_name: Option<String>,
    pub embedded_asset_file_names: HashMap<String, String>,
    pub annotations: Vec<PersistedAnnotationItem>,
    pub canvas_effects: PersistedCanvasEffects,
    pub selected_canvas_preset_id: Option<Uuid>,
    pub is_selected_canvas_preset_dirty: bool,
    pub crop_rect: Option<Rect>,
    pub is_cutout_applied: bool,
    pub did_cutout_auto_apply_crop: bool,
    pub cutout_auto_applied_crop_rect: Option<Rect>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub combine_session: Option<PersistedCombineSession>,
    pub source_logical_size: Option<Size>,
    pub excludes_translations_from_export: Option<bool>,
    pub crop_baseline_footprints: Option<HashMap<String, Rect>>,
    pub image_adjustments: Option<ImageAdjustments>,
}

// =============================================================================
// In-Memory Session Data & Store
// =============================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationSessionData {
    pub original_image_data: Vec<u8>,
    pub annotations: Vec<AnnotationItem>,
    pub canvas_effects: CanvasEffects,
    pub selected_canvas_preset_id: Option<Uuid>,
    pub is_selected_canvas_preset_dirty: bool,
    pub crop_rect: Option<Rect>,
    pub is_cutout_applied: bool,
    pub cutout_image_data: Option<Vec<u8>>,
    pub did_cutout_auto_apply_crop: bool,
    pub cutout_auto_applied_crop_rect: Option<Rect>,
    pub embedded_image_assets_data: HashMap<Uuid, Vec<u8>>,
    pub combine_session: Option<PersistedCombineSession>,
    pub source_logical_size: Option<Size>,
    pub excludes_translations_from_export: bool,
    pub crop_baseline_footprints: Option<HashMap<Uuid, Rect>>,
    pub image_adjustments: ImageAdjustments,
}

impl AnnotationSessionData {
    pub fn new(original_image_data: Vec<u8>) -> Self {
        Self {
            original_image_data,
            annotations: Vec::new(),
            canvas_effects: CanvasEffects::default(),
            selected_canvas_preset_id: None,
            is_selected_canvas_preset_dirty: false,
            crop_rect: None,
            is_cutout_applied: false,
            cutout_image_data: None,
            did_cutout_auto_apply_crop: false,
            cutout_auto_applied_crop_rect: None,
            embedded_image_assets_data: HashMap::new(),
            combine_session: None,
            source_logical_size: None,
            excludes_translations_from_export: false,
            crop_baseline_footprints: None,
            image_adjustments: ImageAdjustments::IDENTITY,
        }
    }
}

/// Sidecar session persistence under `AnnotationSessions/<sha256(normalized_path)>/`.
#[derive(Debug, Clone)]
pub struct AnnotationSessionStore {
    root_directory: PathBuf,
}

impl AnnotationSessionStore {
    pub fn new(root_directory: PathBuf) -> Self {
        Self { root_directory }
    }

    pub fn for_paths(paths: &SnapshottyPaths) -> Self {
        Self {
            root_directory: paths.annotation_sessions_dir(),
        }
    }

    pub fn root_directory(&self) -> &Path {
        &self.root_directory
    }

    pub fn normalized_path(path: &Path) -> String {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd.join(path)
        } else {
            path.to_path_buf()
        };
        abs.canonicalize()
            .unwrap_or(abs)
            .to_string_lossy()
            .into_owned()
    }

    pub fn path_hash(normalized_path: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(normalized_path.as_bytes());
        let digest = hasher.finalize();
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn session_directory(&self, path_hash: &str) -> PathBuf {
        self.root_directory.join(path_hash)
    }

    pub fn load(&self, source_path: &Path) -> Option<AnnotationSessionData> {
        let norm_path = Self::normalized_path(source_path);
        let hash = Self::path_hash(&norm_path);
        let dir = self.session_directory(&hash);
        let manifest_path = dir.join("manifest.json");
        let manifest = Self::read_manifest(&manifest_path)?;

        if manifest.schema_version != ANNOTATION_SESSION_SCHEMA_VERSION
            || manifest.source_file_path_hash != hash
            || manifest.source_file_path != norm_path
        {
            return None;
        }
        let current_sig = PersistedFileSignature::from_path(source_path)?;
        if current_sig != manifest.source_signature {
            return None;
        }

        let original_data = fs::read(dir.join(&manifest.original_file_name)).ok()?;
        let cutout_data = match &manifest.cutout_file_name {
            Some(name) => Some(fs::read(dir.join(name)).ok()?),
            None => None,
        };
        let assets_dir = dir.join("assets");
        let mut embedded_assets = HashMap::new();
        for (id_str, file_name) in &manifest.embedded_asset_file_names {
            let Ok(asset_id) = Uuid::parse_str(id_str) else {
                continue;
            };
            if let Ok(data) = fs::read(assets_dir.join(file_name)) {
                embedded_assets.insert(asset_id, data);
            }
        }

        // Skip unknown or invalid annotation items instead of failing the whole session
        let annotations: Vec<AnnotationItem> = manifest
            .annotations
            .iter()
            .filter_map(PersistedAnnotationItem::to_item)
            .collect();

        let crop_baseline_footprints = manifest.crop_baseline_footprints.as_ref().map(|map| {
            map.iter()
                .filter_map(|(k, v)| Uuid::parse_str(k).ok().map(|id| (id, *v)))
                .collect()
        });

        Some(AnnotationSessionData {
            original_image_data: original_data,
            annotations,
            canvas_effects: manifest.canvas_effects.to_canvas_effects(),
            selected_canvas_preset_id: manifest.selected_canvas_preset_id,
            is_selected_canvas_preset_dirty: manifest.is_selected_canvas_preset_dirty,
            crop_rect: manifest.crop_rect,
            is_cutout_applied: manifest.is_cutout_applied,
            cutout_image_data: cutout_data,
            did_cutout_auto_apply_crop: manifest.did_cutout_auto_apply_crop,
            cutout_auto_applied_crop_rect: manifest.cutout_auto_applied_crop_rect,
            embedded_image_assets_data: embedded_assets,
            combine_session: manifest.combine_session,
            source_logical_size: manifest.source_logical_size,
            excludes_translations_from_export: manifest
                .excludes_translations_from_export
                .unwrap_or(false),
            crop_baseline_footprints,
            image_adjustments: manifest
                .image_adjustments
                .unwrap_or(ImageAdjustments::IDENTITY)
                .clamped(),
        })
    }

    pub fn persist(&self, session_data: &AnnotationSessionData, source_path: &Path) -> Result<()> {
        let Some(signature) = PersistedFileSignature::from_path(source_path) else {
            anyhow::bail!(
                "source file does not exist for session persist: {}",
                source_path.display()
            );
        };
        let norm_path = Self::normalized_path(source_path);
        let hash = Self::path_hash(&norm_path);
        let dir = self.session_directory(&hash);
        let prev_created = Self::read_manifest(&dir.join("manifest.json"))
            .map(|m| m.created_at)
            .unwrap_or_else(Utc::now);

        let mut embedded_names = HashMap::new();
        for asset_id in session_data.embedded_image_assets_data.keys() {
            embedded_names.insert(asset_id.to_string(), format!("{asset_id}.bin"));
        }

        let cutout_file_name = session_data
            .cutout_image_data
            .as_ref()
            .map(|_| "cutout.png".to_string());

        let baseline_map = session_data.crop_baseline_footprints.as_ref().map(|map| {
            map.iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect::<HashMap<String, Rect>>()
        });

        let adj = if session_data.image_adjustments.is_identity() {
            None
        } else {
            Some(session_data.image_adjustments.clamped())
        };

        let manifest = PersistedAnnotationSession {
            schema_version: ANNOTATION_SESSION_SCHEMA_VERSION,
            source_file_path: norm_path,
            source_file_path_hash: hash.clone(),
            source_signature: signature,
            original_file_name: "original.bin".to_string(),
            cutout_file_name: cutout_file_name.clone(),
            embedded_asset_file_names: embedded_names.clone(),
            annotations: session_data
                .annotations
                .iter()
                .map(PersistedAnnotationItem::from_item)
                .collect(),
            canvas_effects: PersistedCanvasEffects::from(&session_data.canvas_effects),
            selected_canvas_preset_id: session_data.selected_canvas_preset_id,
            is_selected_canvas_preset_dirty: session_data.is_selected_canvas_preset_dirty,
            crop_rect: session_data.crop_rect,
            is_cutout_applied: session_data.is_cutout_applied,
            did_cutout_auto_apply_crop: session_data.did_cutout_auto_apply_crop,
            cutout_auto_applied_crop_rect: session_data.cutout_auto_applied_crop_rect,
            created_at: prev_created,
            updated_at: Utc::now(),
            combine_session: session_data.combine_session.clone(),
            source_logical_size: session_data.source_logical_size,
            excludes_translations_from_export: if session_data.excludes_translations_from_export {
                Some(true)
            } else {
                None
            },
            crop_baseline_footprints: baseline_map,
            image_adjustments: adj,
        };

        fs::create_dir_all(&self.root_directory)?;
        let temp_dir = self
            .root_directory
            .join(format!(".{hash}.{}", Uuid::new_v4()));
        let assets_dir = temp_dir.join("assets");
        fs::create_dir_all(&assets_dir)?;

        let write_res = (|| -> Result<()> {
            write_atomic_bytes(
                &temp_dir.join(&manifest.original_file_name),
                &session_data.original_image_data,
            )?;
            if let (Some(cname), Some(cdata)) = (&cutout_file_name, &session_data.cutout_image_data)
            {
                write_atomic_bytes(&temp_dir.join(cname), cdata)?;
            }
            for (id_str, fname) in &embedded_names {
                if let Ok(uuid) = Uuid::parse_str(id_str)
                    && let Some(data) = session_data.embedded_image_assets_data.get(&uuid)
                {
                    write_atomic_bytes(&assets_dir.join(fname), data)?;
                }
            }
            let json = serde_json::to_vec_pretty(&manifest)?;
            write_atomic_bytes(&temp_dir.join("manifest.json"), &json)?;
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::rename(&temp_dir, &dir)?;
            Ok(())
        })();

        if write_res.is_err() {
            let _ = fs::remove_dir_all(&temp_dir);
        }
        write_res
    }

    pub fn move_session(&self, old_path: &Path, new_path: &Path) -> Result<bool> {
        let old_norm = Self::normalized_path(old_path);
        let old_hash = Self::path_hash(&old_norm);
        let old_dir = self.session_directory(&old_hash);
        if !old_dir.exists() {
            return Ok(false);
        }

        let new_norm = Self::normalized_path(new_path);
        let new_hash = Self::path_hash(&new_norm);
        let new_dir = self.session_directory(&new_hash);
        if old_dir == new_dir {
            return Ok(true);
        }

        let Some(sig) = PersistedFileSignature::from_path(new_path) else {
            return Ok(false);
        };
        let Some(mut manifest) = Self::read_manifest(&old_dir.join("manifest.json")) else {
            return Ok(false);
        };
        manifest.source_file_path = new_norm;
        manifest.source_file_path_hash = new_hash;
        manifest.source_signature = sig;
        manifest.updated_at = Utc::now();

        fs::create_dir_all(&self.root_directory)?;
        if new_dir.exists() {
            fs::remove_dir_all(&new_dir)?;
        }
        fs::rename(&old_dir, &new_dir)?;
        let json = serde_json::to_vec_pretty(&manifest)?;
        write_atomic_bytes(&new_dir.join("manifest.json"), &json)?;
        Ok(true)
    }

    pub fn delete_session(&self, source_path: &Path) -> Result<()> {
        let norm = Self::normalized_path(source_path);
        let hash = Self::path_hash(&norm);
        let dir = self.session_directory(&hash);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    pub fn cleanup_keeping(&self, active_paths: &HashSet<PathBuf>) -> Result<()> {
        if !self.root_directory.exists() {
            return Ok(());
        }
        let active_norms: HashSet<String> = active_paths
            .iter()
            .map(|p| Self::normalized_path(p))
            .collect();
        for entry in fs::read_dir(&self.root_directory)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let manifest_path = path.join("manifest.json");
            let Some(manifest) = Self::read_manifest(&manifest_path) else {
                let _ = fs::remove_dir_all(&path);
                continue;
            };
            let src_path = Path::new(&manifest.source_file_path);
            let keep = active_norms.contains(&manifest.source_file_path)
                && src_path.is_file()
                && PersistedFileSignature::from_path(src_path).as_ref()
                    == Some(&manifest.source_signature);
            if !keep {
                let _ = fs::remove_dir_all(&path);
            }
        }
        Ok(())
    }

    fn read_manifest(path: &Path) -> Option<PersistedAnnotationSession> {
        let bytes = fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("atomic write path missing parent"))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        Uuid::new_v4()
    ));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}
