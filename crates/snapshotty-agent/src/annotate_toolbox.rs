use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use image::{DynamicImage, RgbaImage};
use serde::{Deserialize, Serialize};
use snapshotty_annotate::background::discover_bundled_wallpapers;
use snapshotty_annotate::models::TextBubbleGeometry;
use snapshotty_annotate::{
    AnnotateState, AnnotationArrangeAction, AnnotationItem, AnnotationKind, AnnotationProperties,
    ArrowEndpointStyle, ArrowGeometry, ArrowStyle, ArrowType, AspectRatioOption,
    AspectRatioOrientation, BackgroundStyle, BlurType, BlurredBackgroundEffect, CanvasEffects,
    CropContentAnalyzer, GradientPreset, ImageAlignment, LineDashStyle, TextStyle, WatermarkStyle,
};
use snapshotty_core::{Color, Point, Rect, Size};
use snapshotty_media::{OcrContentType, OcrProviderConfig, OcrService, OcrTextBlock};
use uuid::Uuid;

use crate::core::{AgentSurface, AgentToolResult, AgentToolSpec, AgentToolbox, SNAPSHOT_TOOL_NAME};

// =============================================================================
// 1. Named & Hex Color Parser / Describer
// =============================================================================

pub struct AnnotateAgentColor;

impl AnnotateAgentColor {
    pub const NAMED_COLORS: &'static [(&'static str, u32)] = &[
        ("red", 0xEF4444),
        ("orange", 0xF97316),
        ("amber", 0xF59E0B),
        ("yellow", 0xFACC15),
        ("lime", 0x84CC16),
        ("green", 0x22C55E),
        ("teal", 0x14B8A6),
        ("cyan", 0x06B6D4),
        ("blue", 0x3B82F6),
        ("indigo", 0x6366F1),
        ("purple", 0xA855F7),
        ("pink", 0xEC4899),
        ("white", 0xFFFFFF),
        ("gray", 0x64748B),
        ("black", 0x111827),
    ];

    pub fn parse(raw: &str) -> Option<Color> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "none" | "transparent" | "clear") {
            return Some(Color::TRANSPARENT);
        }
        if lower == "grey" {
            return Some(Color::from_hex_u32(0x64748B));
        }
        for &(name, hex) in Self::NAMED_COLORS {
            if lower == name {
                return Some(Color::from_hex_u32(hex));
            }
        }
        Color::from_hex_str(trimmed)
    }

    pub fn describe(color: Color) -> String {
        if color.a <= 0.01 {
            return "none".to_string();
        }
        for &(name, hex) in Self::NAMED_COLORS {
            let nc = Color::from_hex_u32(hex);
            let dist = (color.r - nc.r).abs() + (color.g - nc.g).abs() + (color.b - nc.b).abs();
            if dist < 0.06 && (color.a - 1.0).abs() < 0.05 {
                return name.to_string();
            }
        }
        color.to_hex()
    }
}

// =============================================================================
// 2. Normalized Text Matcher & Image Analysis (OCR + UI Elements)
// =============================================================================

pub struct AnnotateAgentTextMatcher;

impl AnnotateAgentTextMatcher {
    pub fn normalize(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut prev_space = true;
        for ch in input.chars() {
            let folded = fold_ascii_diacritic(ch);
            if folded.is_whitespace() {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                for lc in folded.to_lowercase() {
                    out.push(lc);
                }
                prev_space = false;
            }
        }
        if out.ends_with(' ') {
            out.pop();
        }
        out
    }

    /// Scores `candidate` against `query`: `0` = no match, higher = stronger match.
    /// Exact match (`1000`) > word-prefix / substring (`700..900`) > candidate contained in query (`400..600`).
    pub fn score(query: &str, candidate: &str) -> u32 {
        let q = Self::normalize(query);
        let c = Self::normalize(candidate);
        if q.is_empty() || c.is_empty() {
            return 0;
        }
        if q == c {
            return 1000;
        }
        if let Some(pos) = c.find(&q) {
            let length_ratio = ((q.len() * 150) / c.len().max(1)).min(150) as u32;
            let prefix_bonus = if pos == 0 { 50 } else { 0 };
            return 700 + prefix_bonus + length_ratio;
        }
        if c.len() >= 3 && q.contains(&c) {
            let ratio = ((c.len() * 150) / q.len().max(1)).min(150) as u32;
            return 450 + ratio;
        }
        let q_tokens: Vec<&str> = q.split(' ').filter(|t| !t.is_empty()).collect();
        if q_tokens.len() > 1 && q_tokens.iter().all(|tok| c.contains(tok)) {
            return 620;
        }
        0
    }
}

fn fold_ascii_diacritic(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
        'ç' | 'Ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        _ => ch,
    }
}

/// Detected rectangular UI element (`e1`, `e2`, ...) in top-left image coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedUiElement {
    pub id: String,
    pub rect: Rect,
}

/// Cached OCR text blocks (`t#`) and rectangular UI element regions (`e#`) for an image.
#[derive(Debug, Clone, Default)]
pub struct AnnotateAgentImageAnalysis {
    pub text_blocks: Vec<OcrTextBlock>,
    pub ui_elements: Vec<DetectedUiElement>,
}

impl AnnotateAgentImageAnalysis {
    pub const MAX_UI_ELEMENTS: usize = 24;

    pub fn from_parts(text_blocks: Vec<OcrTextBlock>, ui_elements: Vec<Rect>) -> Self {
        let deduped = Self::deduplicate_elements(ui_elements, &text_blocks);
        Self {
            text_blocks,
            ui_elements: deduped,
        }
    }

    pub fn analyze_state(state: &AnnotateState, ocr_config: Option<&OcrProviderConfig>) -> Self {
        let img = state.displayed_source_image();
        let logical_size = state.source_logical_size;
        Self::analyze_image(&img, logical_size, ocr_config)
    }

    pub fn analyze_image(
        image: &RgbaImage,
        logical_size: Size,
        ocr_config: Option<&OcrProviderConfig>,
    ) -> Self {
        let dyn_img = DynamicImage::ImageRgba8(image.clone());
        let default_cfg = OcrProviderConfig::default();
        let cfg = ocr_config.unwrap_or(&default_cfg);

        let mut text_blocks = match OcrService::recognize_with_content_type(
            &dyn_img,
            None,
            OcrContentType::InterfaceText,
            cfg,
            false,
        ) {
            Ok(res) => res.blocks,
            Err(_) => Vec::new(),
        };

        // Scale OCR pixel coordinates into `logical_size` if logical_size differs from pixel dimensions.
        if image.width() > 0
            && image.height() > 0
            && logical_size.width > 0.0
            && logical_size.height > 0.0
        {
            let sx = logical_size.width / f64::from(image.width());
            let sy = logical_size.height / f64::from(image.height());
            if (sx - 1.0).abs() > 1e-3 || (sy - 1.0).abs() > 1e-3 {
                for b in &mut text_blocks {
                    b.bounds = Rect::new(
                        b.bounds.x * sx,
                        b.bounds.y * sy,
                        b.bounds.width * sx,
                        b.bounds.height * sy,
                    );
                    for r in &mut b.row_bounds {
                        *r = Rect::new(r.x * sx, r.y * sy, r.width * sx, r.height * sy);
                    }
                }
            }
        }

        let raw_rects = Self::detect_gradient_boxes(image, logical_size);
        Self::from_parts(text_blocks, raw_rects)
    }

    fn detect_gradient_boxes(image: &RgbaImage, logical_size: Size) -> Vec<Rect> {
        let Some(profile) = CropContentAnalyzer::edge_profile(image, logical_size, 512) else {
            return Vec::new();
        };
        let img_area = (logical_size.width * logical_size.height).max(1.0);
        let mut xs: Vec<f64> = profile
            .vertical
            .iter()
            .filter(|c| c.strength > 0.0)
            .map(|c| c.position)
            .collect();
        let mut ys: Vec<f64> = profile
            .horizontal
            .iter()
            .filter(|c| c.strength > 0.0)
            .map(|c| c.position)
            .collect();
        xs.sort_by(|a, b| a.total_cmp(b));
        ys.sort_by(|a, b| a.total_cmp(b));

        let mut candidates = Vec::new();
        for xi in 0..xs.len().saturating_sub(1) {
            let x0 = xs[xi];
            let x1 = xs[xi + 1];
            let w = x1 - x0;
            if w < 24.0 || w > logical_size.width * 0.92 {
                continue;
            }
            for yi in 0..ys.len().saturating_sub(1) {
                let y0 = ys[yi];
                let y1 = ys[yi + 1];
                let h = y1 - y0;
                if h < 18.0 || h > logical_size.height * 0.92 {
                    continue;
                }
                let area = w * h;
                if area >= 600.0 && area <= img_area * 0.75 {
                    candidates.push(Rect::new(x0, y0, w, h));
                }
            }
        }
        candidates
    }

    fn deduplicate_elements(
        rects: Vec<Rect>,
        text_blocks: &[OcrTextBlock],
    ) -> Vec<DetectedUiElement> {
        let mut kept: Vec<Rect> = Vec::new();
        for rect in rects {
            let r = rect.standardized();
            if r.width < 12.0 || r.height < 12.0 {
                continue;
            }
            if text_blocks.iter().any(|tb| rect_iou(r, tb.bounds) > 0.75) {
                continue;
            }
            if kept.iter().any(|&existing| rect_iou(r, existing) > 0.70) {
                continue;
            }
            kept.push(r);
            if kept.len() >= Self::MAX_UI_ELEMENTS {
                break;
            }
        }
        kept.sort_by(|a, b| {
            a.min_y()
                .total_cmp(&b.min_y())
                .then_with(|| a.min_x().total_cmp(&b.min_x()))
        });
        kept.into_iter()
            .enumerate()
            .map(|(i, rect)| DetectedUiElement {
                id: format!("e{}", i + 1),
                rect,
            })
            .collect()
    }
}

fn rect_iou(a: Rect, b: Rect) -> f64 {
    let Some(inter) = a.intersection(b) else {
        return 0.0;
    };
    let inter_area = (inter.width * inter.height).max(0.0);
    let union_area = (a.width * a.height + b.width * b.height - inter_area).max(1e-6);
    inter_area / union_area
}

// =============================================================================
// 3. AnnotateAgentTarget (Flexible Target Deserializer & Resolver)
// =============================================================================

/// Flexible target specification accepted by Annotate agent tools:
/// `"t1"`, `"e2"`, `"a3"`, `{"text":"Save"}`, `{"rect":[x,y,w,h]}`, `{"point":[x,y]}`,
/// `[x,y,w,h]`, `[x,y]`, or `{"x":...,"y":...}`.
#[derive(Debug, Clone, PartialEq)]
pub enum AnnotateAgentTarget {
    TextBlockIndex(usize),
    ElementIndex(usize),
    AnnotationRef(String),
    TextQuery(String),
    Rect(Rect),
    Point(Point),
}

impl AnnotateAgentTarget {
    pub fn parse_id_or_text(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Target string cannot be empty.".to_string());
        }
        if let Some(num_str) = trimmed
            .strip_prefix('t')
            .or_else(|| trimmed.strip_prefix('T'))
            && !num_str.is_empty()
            && num_str.chars().all(|c| c.is_ascii_digit())
            && let Ok(idx1) = num_str.parse::<usize>()
        {
            if idx1 == 0 {
                return Err("Text block ids are 1-based (t1, t2, ...).".to_string());
            }
            return Ok(Self::TextBlockIndex(idx1 - 1));
        }
        if let Some(num_str) = trimmed
            .strip_prefix('e')
            .or_else(|| trimmed.strip_prefix('E'))
            && !num_str.is_empty()
            && num_str.chars().all(|c| c.is_ascii_digit())
            && let Ok(idx1) = num_str.parse::<usize>()
        {
            if idx1 == 0 {
                return Err("Element ids are 1-based (e1, e2, ...).".to_string());
            }
            return Ok(Self::ElementIndex(idx1 - 1));
        }
        if let Some(num_str) = trimmed
            .strip_prefix('a')
            .or_else(|| trimmed.strip_prefix('A'))
            && !num_str.is_empty()
            && num_str.chars().all(|c| c.is_ascii_digit())
        {
            return Ok(Self::AnnotationRef(trimmed.to_ascii_lowercase()));
        }
        if Uuid::parse_str(trimmed).is_ok() {
            return Ok(Self::AnnotationRef(trimmed.to_string()));
        }
        Ok(Self::TextQuery(trimmed.to_string()))
    }

    pub fn from_json_value(value: &serde_json::Value) -> Result<Self, String> {
        match value {
            serde_json::Value::String(s) => Self::parse_id_or_text(s),
            serde_json::Value::Array(arr) => parse_coord_array(arr),
            serde_json::Value::Object(map) => {
                for id_key in ["id", "block", "element", "annotation", "target"] {
                    if let Some(v) = map.get(id_key).and_then(|v| v.as_str()) {
                        return Self::parse_id_or_text(v);
                    }
                }
                if let Some(text) = map.get("text").and_then(|v| v.as_str()) {
                    let t = text.trim();
                    if t.is_empty() {
                        return Err("Target 'text' cannot be empty.".to_string());
                    }
                    return Ok(Self::TextQuery(t.to_string()));
                }
                if let Some(rect_arr) = map.get("rect").and_then(|v| v.as_array()) {
                    if rect_arr.len() != 4 {
                        return Err("Target 'rect' must be [x, y, width, height].".to_string());
                    }
                    return parse_coord_array(rect_arr);
                }
                if let Some(pt_arr) = map.get("point").and_then(|v| v.as_array()) {
                    if pt_arr.len() != 2 {
                        return Err("Target 'point' must be [x, y].".to_string());
                    }
                    return parse_coord_array(pt_arr);
                }
                if let (Some(x), Some(y)) = (
                    map.get("x").and_then(|v| v.as_f64()),
                    map.get("y").and_then(|v| v.as_f64()),
                ) {
                    if !x.is_finite() || !y.is_finite() {
                        return Err("Target coordinates must be finite numbers.".to_string());
                    }
                    let w = map
                        .get("width")
                        .or_else(|| map.get("w"))
                        .and_then(|v| v.as_f64());
                    let h = map
                        .get("height")
                        .or_else(|| map.get("h"))
                        .and_then(|v| v.as_f64());
                    return match (w, h) {
                        (Some(w), Some(h)) if w.is_finite() && h.is_finite() => {
                            Ok(Self::Rect(Rect::new(x, y, w, h).standardized()))
                        }
                        _ => Ok(Self::Point(Point::new(x, y))),
                    };
                }
                Err(
                    "Invalid target object; expected id ('t1'/'e1'/'a1'), {\"text\":\"...\"}, {\"rect\":[x,y,w,h]}, or {\"point\":[x,y]}."
                        .to_string(),
                )
            }
            _ => Err(
                "Invalid target; expected string id, coordinate array, or target object."
                    .to_string(),
            ),
        }
    }
}

impl<'de> Deserialize<'de> for AnnotateAgentTarget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = serde_json::Value::deserialize(deserializer)?;
        Self::from_json_value(&v).map_err(serde::de::Error::custom)
    }
}

fn parse_coord_array(arr: &[serde_json::Value]) -> Result<AnnotateAgentTarget, String> {
    let nums: Option<Vec<f64>> = arr
        .iter()
        .map(|v| v.as_f64().filter(|n| n.is_finite()))
        .collect();
    let Some(nums) = nums else {
        return Err("Coordinate array elements must be finite numbers.".to_string());
    };
    match nums.as_slice() {
        [x, y] => Ok(AnnotateAgentTarget::Point(Point::new(*x, *y))),
        [x, y, w, h] => Ok(AnnotateAgentTarget::Rect(
            Rect::new(*x, *y, *w, *h).standardized(),
        )),
        _ => Err(
            "Coordinate array must have 2 ([x, y]) or 4 ([x, y, width, height]) numbers."
                .to_string(),
        ),
    }
}

// =============================================================================
// 4. Scene Serialization (`AnnotateAgentScene`)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateSceneTextEntry {
    pub id: String,
    pub text: String,
    pub rect: [f64; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateSceneElementEntry {
    pub id: String,
    pub rect: [f64; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateSceneAnnotationEntry {
    pub id: String,
    pub kind: String,
    pub rect: [f64; 4],
    pub color: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateSceneCanvas {
    pub background: String,
    pub blurred: bool,
    pub padding: f64,
    pub shadow: f64,
    pub corner_radius: f64,
    pub aspect_ratio: String,
    pub alignment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotateAgentScene {
    pub coordinates: String,
    pub image: serde_json::Value,
    pub texts: Vec<AnnotateSceneTextEntry>,
    pub elements: Vec<AnnotateSceneElementEntry>,
    pub annotations: Vec<AnnotateSceneAnnotationEntry>,
    pub selection: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canvas: Option<AnnotateSceneCanvas>,
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn rect_array(r: Rect) -> [f64; 4] {
    let s = r.standardized();
    [round1(s.x), round1(s.y), round1(s.width), round1(s.height)]
}

fn point_array(p: Point) -> [f64; 2] {
    [round1(p.x), round1(p.y)]
}

// =============================================================================
// 5. Complete 17-Tool Catalog (`AnnotateAgentToolCatalog`)
// =============================================================================

/// Exact 17 Annotate agent tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnnotateAgentToolName {
    GetScene,
    FindText,
    AddBox,
    AddOval,
    AddArrow,
    AddLine,
    AddText,
    AddHighlight,
    AddBlur,
    AddSpotlight,
    AddCounter,
    AddWatermark,
    UpdateAnnotation,
    DeleteAnnotations,
    Arrange,
    Select,
    SetCanvas,
}

impl AnnotateAgentToolName {
    pub const ALL: [Self; 17] = [
        Self::GetScene,
        Self::FindText,
        Self::AddBox,
        Self::AddOval,
        Self::AddArrow,
        Self::AddLine,
        Self::AddText,
        Self::AddHighlight,
        Self::AddBlur,
        Self::AddSpotlight,
        Self::AddCounter,
        Self::AddWatermark,
        Self::UpdateAnnotation,
        Self::DeleteAnnotations,
        Self::Arrange,
        Self::Select,
        Self::SetCanvas,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GetScene => "get_scene",
            Self::FindText => "find_text",
            Self::AddBox => "add_box",
            Self::AddOval => "add_oval",
            Self::AddArrow => "add_arrow",
            Self::AddLine => "add_line",
            Self::AddText => "add_text",
            Self::AddHighlight => "add_highlight",
            Self::AddBlur => "add_blur",
            Self::AddSpotlight => "add_spotlight",
            Self::AddCounter => "add_counter",
            Self::AddWatermark => "add_watermark",
            Self::UpdateAnnotation => "update_annotation",
            Self::DeleteAnnotations => "delete_annotations",
            Self::Arrange => "arrange",
            Self::Select => "select",
            Self::SetCanvas => "set_canvas",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == raw.trim())
    }

    pub fn is_read_only(self) -> bool {
        matches!(self, Self::GetScene | Self::FindText)
    }
}

pub struct AnnotateAgentToolCatalog;

impl AnnotateAgentToolCatalog {
    pub fn snapshot_tool_spec(surface: AgentSurface) -> AgentToolSpec {
        AgentToolSpec::from_schema(
            SNAPSHOT_TOOL_NAME,
            surface.snapshot_tool_description(),
            &serde_json::json!({
                "type": "object",
                "properties": {}
            }),
        )
    }

    /// Returns the complete 17-tool specification catalog for Annotate.
    pub fn specs(_surface: AgentSurface) -> Vec<AgentToolSpec> {
        let target_desc = "Target: id ('t1' text block, 'e1' UI element, 'a1' annotation), {\"text\":\"...\"}, {\"rect\":[x,y,w,h]}, or {\"point\":[x,y]}.";
        let color_desc = "Color name (red, orange, amber, yellow, lime, green, teal, cyan, blue, indigo, purple, pink, white, gray, black) or #RRGGBB.";

        vec![
            AgentToolSpec::from_schema(
                "get_scene",
                "Inspect image dimensions, OCR text blocks (t#), detected UI regions (e#), existing annotations (a#), selection, and canvas settings.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {}
                }),
            ),
            AgentToolSpec::from_schema(
                "find_text",
                "Search OCR text blocks on the screenshot by case/diacritic-insensitive query.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Text to search for." },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                    },
                    "required": ["query"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_box",
                "Draw a rectangle or filled box around a target.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "padding": { "type": "number", "description": "Outward padding in points (default 6)." },
                        "color": { "type": "string", "description": color_desc },
                        "fill": { "type": "string", "description": "Optional fill color or 'none'." },
                        "fillOpacity": { "type": "number", "minimum": 0.05, "maximum": 1.0 },
                        "strokeWidth": { "type": "number", "minimum": 1.0, "maximum": 20.0 },
                        "cornerRadius": { "type": "number", "minimum": 0.0, "maximum": 80.0 },
                        "lineStyle": { "type": "string", "enum": ["solid", "dashed", "dotted"] },
                        "rotation": { "type": "number" }
                    },
                    "required": ["target"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_oval",
                "Draw an oval / ellipse around a target.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "padding": { "type": "number", "description": "Outward padding in points (default 8)." },
                        "color": { "type": "string", "description": color_desc },
                        "strokeWidth": { "type": "number", "minimum": 1.0, "maximum": 20.0 },
                        "lineStyle": { "type": "string", "enum": ["solid", "dashed", "dotted"] },
                        "rotation": { "type": "number" }
                    },
                    "required": ["target"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_arrow",
                "Draw an arrow pointing at a target (`to`). Automatically picks a clean origin outside the target when `from` is omitted.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "to": { "description": target_desc },
                        "from": { "description": target_desc },
                        "length": { "type": "number", "minimum": 24.0, "maximum": 600.0 },
                        "gap": { "type": "number", "minimum": 0.0, "maximum": 64.0 },
                        "color": { "type": "string", "description": color_desc },
                        "strokeWidth": { "type": "number", "minimum": 1.0, "maximum": 20.0 },
                        "style": { "type": "string", "enum": ["straight", "curvedRight", "curvedLeft"] },
                        "arrowType": { "type": "string", "enum": ["classic", "tapered", "outlined"] },
                        "startHead": { "type": "string", "enum": ["none", "arrow", "filledArrow", "dot", "bar"] },
                        "endHead": { "type": "string", "enum": ["none", "arrow", "filledArrow", "dot", "bar"] }
                    },
                    "required": ["to"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_line",
                "Draw a straight line segment between `from` and `to`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "from": { "description": target_desc },
                        "to": { "description": target_desc },
                        "color": { "type": "string", "description": color_desc },
                        "strokeWidth": { "type": "number", "minimum": 1.0, "maximum": 20.0 },
                        "lineStyle": { "type": "string", "enum": ["solid", "dashed", "dotted"] }
                    },
                    "required": ["from", "to"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_text",
                "Add plain text, a pill label, or a speech-bubble callout with tail pointing to `target`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "style": { "type": "string", "enum": ["plain", "label", "callout"] },
                        "target": { "description": target_desc },
                        "at": { "description": "Optional explicit anchor point or rect for the text box." },
                        "position": { "type": "string", "enum": ["auto", "above", "below", "left", "right"] },
                        "color": { "type": "string", "description": color_desc },
                        "fill": { "type": "string", "description": "Bubble background color or 'none'." },
                        "fontSize": { "type": "number", "minimum": 8.0, "maximum": 144.0 },
                        "rotation": { "type": "number" }
                    },
                    "required": ["text"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_highlight",
                "Highlight text rows or a rectangular region with translucent marker ink.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "color": { "type": "string", "description": color_desc },
                        "opacity": { "type": "number", "minimum": 0.05, "maximum": 0.65 }
                    },
                    "required": ["target"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_blur",
                "Redact or blur one (`target`) or multiple (`targets`) regions using pixelation, gaussian blur, or tape.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "targets": { "type": "array", "items": { "description": target_desc } },
                        "padding": { "type": "number", "description": "Outward padding in points (default 4)." },
                        "blurType": {
                            "type": "string",
                            "enum": ["pixelated", "gaussian", "hexagonal", "crystallized", "pointillism", "halftone", "tape", "washi"]
                        },
                        "intensity": { "type": "number", "minimum": 1.0, "maximum": 20.0 }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "add_spotlight",
                "Dim the surrounding canvas to spotlight a target region.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "padding": { "type": "number" },
                        "dimOpacity": { "type": "number", "minimum": 0.1, "maximum": 0.9 }
                    },
                    "required": ["target"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_counter",
                "Place a numbered step badge near or on a target, optionally with an attached pointer arrow.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "target": { "description": target_desc },
                        "position": {
                            "type": "string",
                            "enum": ["auto", "topLeft", "topRight", "bottomLeft", "bottomRight", "above", "below", "left", "right", "center"]
                        },
                        "value": { "type": "integer", "minimum": 1 },
                        "pointToTarget": { "type": "boolean" },
                        "color": { "type": "string", "description": color_desc },
                        "size": { "type": "number", "minimum": 1.0, "maximum": 120.0 }
                    },
                    "required": ["target"]
                }),
            ),
            AgentToolSpec::from_schema(
                "add_watermark",
                "Add a single, diagonal, or tiled watermark across the image.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "style": { "type": "string", "enum": ["single", "diagonal", "tiled"] },
                        "color": { "type": "string", "description": color_desc },
                        "fontSize": { "type": "number", "minimum": 10.0, "maximum": 144.0 },
                        "opacity": { "type": "number", "minimum": 0.05, "maximum": 0.65 },
                        "rotation": { "type": "number" }
                    },
                    "required": ["text"]
                }),
            ),
            AgentToolSpec::from_schema(
                "update_annotation",
                "Modify geometry, text, or visual styling of an existing annotation (`a1`, `a2`, ...).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "rect": { "type": "array", "items": { "type": "number" }, "minItems": 4, "maxItems": 4 },
                        "moveBy": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 },
                        "from": { "description": target_desc },
                        "to": { "description": target_desc },
                        "text": { "type": "string" },
                        "value": { "type": "integer" },
                        "color": { "type": "string", "description": color_desc },
                        "fill": { "type": "string" },
                        "strokeWidth": { "type": "number" },
                        "fontSize": { "type": "number" },
                        "opacity": { "type": "number" },
                        "cornerRadius": { "type": "number" },
                        "rotation": { "type": "number" },
                        "lineStyle": { "type": "string", "enum": ["solid", "dashed", "dotted"] },
                        "style": { "type": "string" },
                        "blurType": { "type": "string" }
                    },
                    "required": ["id"]
                }),
            ),
            AgentToolSpec::from_schema(
                "delete_annotations",
                "Delete annotations by id list, current selection, or `all: true`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "selected": { "type": "boolean" },
                        "all": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "arrange",
                "Change z-order of annotations (`front`, `forward`, `backward`, `back`).",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "action": {
                            "type": "string",
                            "enum": ["front", "bringToFront", "forward", "bringForward", "backward", "sendBackward", "back", "sendToBack"]
                        }
                    },
                    "required": ["action"]
                }),
            ),
            AgentToolSpec::from_schema(
                "select",
                "Select annotations by `ids`, `all: true`, or deselect with `none: true`.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "all": { "type": "boolean" },
                        "none": { "type": "boolean" }
                    }
                }),
            ),
            AgentToolSpec::from_schema(
                "set_canvas",
                "Configure canvas framing, background gradient/color/wallpaper, blur, padding, shadow, corner radius, aspect ratio, and alignment.",
                &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "background": { "type": "string", "description": "'none', gradient preset ('bluePurple', 'pinkOrange', ...), 'wallpaper', 'blurred', or color." },
                        "blurred": { "type": "boolean" },
                        "blurEffect": { "type": "string", "enum": ["soft", "frosted", "vivid", "dim"] },
                        "padding": { "type": "number", "minimum": 0.0, "maximum": 200.0 },
                        "shadow": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "cornerRadius": { "type": "number", "minimum": 0.0, "maximum": 80.0 },
                        "aspectRatio": { "type": "string", "enum": ["Auto", "Free", "1:1", "4:3", "3:2", "16:9"] },
                        "orientation": { "type": "string", "enum": ["horizontal", "vertical"] },
                        "alignment": { "type": "string", "enum": ["topLeft", "top", "topRight", "left", "center", "right", "bottomLeft", "bottom", "bottomRight"] }
                    }
                }),
            ),
        ]
    }
}

// =============================================================================
// 6. AnnotateState Storage Handle & AnnotateAgentToolbox
// =============================================================================

enum AnnotateStateRef<'a> {
    Borrowed(&'a mut AnnotateState),
    Shared(Arc<Mutex<AnnotateState>>),
    Owned(Box<AnnotateState>),
}

impl AnnotateStateRef<'_> {
    fn with<R>(&self, f: impl FnOnce(&AnnotateState) -> R) -> R {
        match self {
            Self::Borrowed(s) => f(s),
            Self::Shared(arc) => {
                let guard = arc.lock().expect("AnnotateState mutex poisoned");
                f(&guard)
            }
            Self::Owned(s) => f(s),
        }
    }

    fn with_mut<R>(&mut self, f: impl FnOnce(&mut AnnotateState) -> R) -> R {
        match self {
            Self::Borrowed(s) => f(s),
            Self::Shared(arc) => {
                let mut guard = arc.lock().expect("AnnotateState mutex poisoned");
                f(&mut guard)
            }
            Self::Owned(s) => f(s),
        }
    }
}

#[derive(Debug, Clone)]
enum ResolvedTarget {
    TextBlock(OcrTextBlock),
    Rect(Rect),
    Point(Point),
}

impl ResolvedTarget {
    fn center(&self) -> Point {
        match self {
            Self::TextBlock(block) => block.bounds.center(),
            Self::Rect(r) => r.center(),
            Self::Point(p) => *p,
        }
    }

    fn rect_with_fallback_size(&self, default_w: f64, default_h: f64) -> Rect {
        match self {
            Self::TextBlock(block) => block.bounds.standardized(),
            Self::Rect(r) => r.standardized(),
            Self::Point(p) => Rect::new(
                p.x - default_w * 0.5,
                p.y - default_h * 0.5,
                default_w,
                default_h,
            ),
        }
    }
}

/// Executes the 17 Annotate agent tools directly against `AnnotateState` as one atomic undo checkpoint per prompt.
pub struct AnnotateAgentToolbox<'a> {
    state: AnnotateStateRef<'a>,
    surface: AgentSurface,
    analysis: AnnotateAgentImageAnalysis,
    ref_by_uuid: HashMap<Uuid, String>,
    uuid_by_ref: HashMap<String, Uuid>,
    next_ref_num: usize,
    did_record_undo: bool,
    canvas_before_run: Option<CanvasEffects>,
    created_ids: Vec<Uuid>,
    run_changes: usize,
    total_changes: usize,
}

impl<'a> AnnotateAgentToolbox<'a> {
    pub const MAX_CHANGES_PER_RUN: usize = 60;

    pub fn new(state: &'a mut AnnotateState, surface: AgentSurface) -> Self {
        let analysis = AnnotateAgentImageAnalysis::analyze_state(state, None);
        Self::with_analysis(state, surface, analysis)
    }

    pub fn with_analysis(
        state: &'a mut AnnotateState,
        surface: AgentSurface,
        analysis: AnnotateAgentImageAnalysis,
    ) -> Self {
        let mut tb = Self {
            state: AnnotateStateRef::Borrowed(state),
            surface,
            analysis,
            ref_by_uuid: HashMap::new(),
            uuid_by_ref: HashMap::new(),
            next_ref_num: 1,
            did_record_undo: false,
            canvas_before_run: None,
            created_ids: Vec::new(),
            run_changes: 0,
            total_changes: 0,
        };
        tb.sync_annotation_refs();
        tb
    }
}

impl AnnotateAgentToolbox<'static> {
    pub fn from_shared(
        state: Arc<Mutex<AnnotateState>>,
        surface: AgentSurface,
        analysis: Option<AnnotateAgentImageAnalysis>,
    ) -> Self {
        let resolved_analysis = analysis.unwrap_or_else(|| {
            let guard = state.lock().expect("AnnotateState mutex poisoned");
            AnnotateAgentImageAnalysis::analyze_state(&guard, None)
        });
        let mut tb = Self {
            state: AnnotateStateRef::Shared(state),
            surface,
            analysis: resolved_analysis,
            ref_by_uuid: HashMap::new(),
            uuid_by_ref: HashMap::new(),
            next_ref_num: 1,
            did_record_undo: false,
            canvas_before_run: None,
            created_ids: Vec::new(),
            run_changes: 0,
            total_changes: 0,
        };
        tb.sync_annotation_refs();
        tb
    }

    pub fn owned(
        state: AnnotateState,
        surface: AgentSurface,
        analysis: Option<AnnotateAgentImageAnalysis>,
    ) -> Self {
        let resolved_analysis =
            analysis.unwrap_or_else(|| AnnotateAgentImageAnalysis::analyze_state(&state, None));
        let mut tb = Self {
            state: AnnotateStateRef::Owned(Box::new(state)),
            surface,
            analysis: resolved_analysis,
            ref_by_uuid: HashMap::new(),
            uuid_by_ref: HashMap::new(),
            next_ref_num: 1,
            did_record_undo: false,
            canvas_before_run: None,
            created_ids: Vec::new(),
            run_changes: 0,
            total_changes: 0,
        };
        tb.sync_annotation_refs();
        tb
    }

    pub fn into_owned_state(self) -> Option<AnnotateState> {
        match self.state {
            AnnotateStateRef::Owned(s) => Some(*s),
            _ => None,
        }
    }
}

impl AnnotateAgentToolbox<'_> {
    pub fn analysis(&self) -> &AnnotateAgentImageAnalysis {
        &self.analysis
    }

    pub fn set_analysis(&mut self, analysis: AnnotateAgentImageAnalysis) {
        self.analysis = analysis;
    }

    /// Starts a new prompt turn so all mutations in this turn share one atomic undo entry.
    pub fn begin_run(&mut self) {
        self.did_record_undo = false;
        self.canvas_before_run = None;
        self.created_ids.clear();
        self.run_changes = 0;
        self.sync_annotation_refs();
    }

    /// Finishes the current prompt turn and selects all newly created annotations.
    pub fn finish_run(&mut self) {
        if !self.created_ids.is_empty() {
            let ids = self.created_ids.clone();
            self.state.with_mut(|state| {
                let valid: HashSet<Uuid> = state.annotations.iter().map(|a| a.id).collect();
                let filtered: Vec<Uuid> = ids.into_iter().filter(|id| valid.contains(id)).collect();
                state.selected_annotation_ids = filtered.iter().copied().collect();
                state.selected_annotation_id = filtered.last().copied();
            });
        }
    }

    /// Reverts any `set_canvas` changes performed during the current run.
    pub fn revert_canvas_changes(&mut self) -> bool {
        if let Some(prev) = self.canvas_before_run.take() {
            self.state.with_mut(|state| {
                state.effects = prev;
            });
            true
        } else {
            false
        }
    }

    /// Rolls back all annotation and canvas mutations made during the current run in one step.
    pub fn undo_last_run(&mut self) -> bool {
        let mut reverted = false;
        if self.did_record_undo {
            reverted |= self.state.with_mut(AnnotateState::undo);
            self.did_record_undo = false;
        }
        reverted |= self.revert_canvas_changes();
        self.sync_annotation_refs();
        reverted
    }

    fn ensure_undo_checkpoint(&mut self) {
        if !self.did_record_undo {
            self.state.with_mut(AnnotateState::push_annotations_undo);
            self.did_record_undo = true;
        }
    }

    fn check_change_budget(&self) -> Result<(), AgentToolResult> {
        if self.run_changes >= Self::MAX_CHANGES_PER_RUN {
            return Err(AgentToolResult::failure(format!(
                "Change limit reached ({} changes per prompt).",
                Self::MAX_CHANGES_PER_RUN
            )));
        }
        Ok(())
    }

    fn record_mutation(&mut self) {
        self.run_changes += 1;
        self.total_changes += 1;
    }

    fn assign_ref(&mut self, id: Uuid) -> String {
        if let Some(existing) = self.ref_by_uuid.get(&id) {
            return existing.clone();
        }
        let short = format!("a{}", self.next_ref_num);
        self.next_ref_num += 1;
        self.ref_by_uuid.insert(id, short.clone());
        self.uuid_by_ref.insert(short.clone(), id);
        short
    }

    fn sync_annotation_refs(&mut self) {
        let ids: Vec<Uuid> = self
            .state
            .with(|state| state.annotations.iter().map(|a| a.id).collect());
        for id in ids {
            let _ = self.assign_ref(id);
        }
    }

    fn resolve_annotation_uuid(&self, raw_id: &str) -> Option<Uuid> {
        let trimmed = raw_id.trim();
        if let Some(&id) = self.uuid_by_ref.get(&trimmed.to_ascii_lowercase()) {
            let exists = self
                .state
                .with(|s| s.annotations.iter().any(|a| a.id == id));
            if exists {
                return Some(id);
            }
        }
        if let Ok(uuid) = Uuid::parse_str(trimmed) {
            let exists = self
                .state
                .with(|s| s.annotations.iter().any(|a| a.id == uuid));
            if exists {
                return Some(uuid);
            }
        }
        None
    }

    fn resolve_target(&self, target: &AnnotateAgentTarget) -> Result<ResolvedTarget, String> {
        match target {
            AnnotateAgentTarget::TextBlockIndex(idx) => {
                let block = self.analysis.text_blocks.get(*idx).ok_or_else(|| {
                    format!(
                        "Unknown text block 't{}' (available: {} text blocks).",
                        idx + 1,
                        self.analysis.text_blocks.len()
                    )
                })?;
                Ok(ResolvedTarget::TextBlock(block.clone()))
            }
            AnnotateAgentTarget::ElementIndex(idx) => {
                let el = self.analysis.ui_elements.get(*idx).ok_or_else(|| {
                    format!(
                        "Unknown UI element 'e{}' (available: {} elements).",
                        idx + 1,
                        self.analysis.ui_elements.len()
                    )
                })?;
                Ok(ResolvedTarget::Rect(el.rect))
            }
            AnnotateAgentTarget::AnnotationRef(ref_id) => {
                let uuid = self
                    .resolve_annotation_uuid(ref_id)
                    .ok_or_else(|| format!("Unknown annotation '{ref_id}'."))?;
                let bounds = self.state.with(|state| {
                    state
                        .annotations
                        .iter()
                        .find(|a| a.id == uuid)
                        .map(AnnotationItem::resize_bounds)
                });
                bounds
                    .map(ResolvedTarget::Rect)
                    .ok_or_else(|| format!("Annotation '{ref_id}' no longer exists."))
            }
            AnnotateAgentTarget::TextQuery(query) => {
                let mut best: Option<(usize, u32)> = None;
                for (idx, block) in self.analysis.text_blocks.iter().enumerate() {
                    let score = AnnotateAgentTextMatcher::score(query, &block.text);
                    if score > 0 && best.is_none_or(|(_, b_score)| score > b_score) {
                        best = Some((idx, score));
                    }
                }
                let Some((idx, _)) = best else {
                    return Err(format!("No OCR text block matched '{query}'."));
                };
                Ok(ResolvedTarget::TextBlock(
                    self.analysis.text_blocks[idx].clone(),
                ))
            }
            AnnotateAgentTarget::Rect(r) => Ok(ResolvedTarget::Rect(*r)),
            AnnotateAgentTarget::Point(p) => Ok(ResolvedTarget::Point(*p)),
        }
    }

    pub fn build_scene(&mut self, compact: bool) -> AnnotateAgentScene {
        self.sync_annotation_refs();
        let text_limit = if compact { 80 } else { 200 };
        let texts: Vec<AnnotateSceneTextEntry> = self
            .analysis
            .text_blocks
            .iter()
            .take(text_limit)
            .enumerate()
            .map(|(i, b)| AnnotateSceneTextEntry {
                id: format!("t{}", i + 1),
                text: b.text.clone(),
                rect: rect_array(b.bounds),
            })
            .collect();

        let elements: Vec<AnnotateSceneElementEntry> = self
            .analysis
            .ui_elements
            .iter()
            .map(|el| AnnotateSceneElementEntry {
                id: el.id.clone(),
                rect: rect_array(el.rect),
            })
            .collect();

        let ref_map = self.ref_by_uuid.clone();
        let allow_canvas = self.surface.allows_agent_canvas_changes();

        self.state.with(|state| {
            let img_rect = state.base_canvas_rect();
            let annotations: Vec<AnnotateSceneAnnotationEntry> = state
                .annotations
                .iter()
                .map(|item| {
                    let short_id = ref_map
                        .get(&item.id)
                        .cloned()
                        .unwrap_or_else(|| item.id.to_string());
                    describe_annotation_entry(short_id, item)
                })
                .collect();

            let mut selection: Vec<String> = state
                .annotations
                .iter()
                .filter(|a| state.selected_annotation_ids.contains(&a.id))
                .filter_map(|a| ref_map.get(&a.id).cloned())
                .collect();
            if selection.is_empty()
                && let Some(sel_id) = state.selected_annotation_id
                && let Some(short) = ref_map.get(&sel_id)
            {
                selection.push(short.clone());
            }

            let canvas = allow_canvas.then(|| describe_canvas(&state.effects));

            AnnotateAgentScene {
                coordinates: "top-left".to_string(),
                image: serde_json::json!({
                    "width": round1(img_rect.width),
                    "height": round1(img_rect.height)
                }),
                texts,
                elements,
                annotations,
                selection,
                canvas,
            }
        })
    }

    fn base_properties(&self) -> AnnotationProperties {
        self.state.with(|s| s.creation_context.properties.clone())
    }

    fn canvas_bounds(&self) -> Rect {
        self.state.with(AnnotateState::effective_content_bounds)
    }

    fn existing_annotation_rects(&self) -> Vec<Rect> {
        self.state.with(|s| {
            s.annotations
                .iter()
                .map(AnnotationItem::resize_bounds)
                .collect()
        })
    }

    // -------------------------------------------------------------------------
    // Individual Tool Implementations
    // -------------------------------------------------------------------------

    fn tool_get_scene(&mut self) -> AgentToolResult {
        let scene = self.build_scene(false);
        AgentToolResult::encoded(&scene)
    }

    fn tool_find_text(&self, args: &serde_json::Value) -> AgentToolResult {
        let Some(query) = args.get("query").and_then(|v| v.as_str()).map(str::trim) else {
            return AgentToolResult::failure("find_text requires a non-empty 'query' string.");
        };
        if query.is_empty() {
            return AgentToolResult::failure("find_text 'query' cannot be empty.");
        }
        let limit = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map_or(10usize, |n| (n as usize).clamp(1, 50));

        let mut scored: Vec<(usize, u32)> = self
            .analysis
            .text_blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                let s = AnnotateAgentTextMatcher::score(query, &b.text);
                (s > 0).then_some((i, s))
            })
            .collect();
        scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(limit);

        let matches: Vec<AnnotateSceneTextEntry> = scored
            .into_iter()
            .map(|(i, _)| {
                let b = &self.analysis.text_blocks[i];
                AnnotateSceneTextEntry {
                    id: format!("t{}", i + 1),
                    text: b.text.clone(),
                    rect: rect_array(b.bounds),
                }
            })
            .collect();

        AgentToolResult::encoded(&serde_json::json!({
            "count": matches.len(),
            "matches": matches
        }))
    }

    fn tool_add_box(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(target_val) = args.get("target") else {
            return AgentToolResult::failure("add_box requires 'target'.");
        };
        let target = match AnnotateAgentTarget::from_json_value(target_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };

        let pad = args
            .get("padding")
            .and_then(|v| v.as_f64())
            .unwrap_or(6.0)
            .clamp(-50.0, 200.0);
        let raw_rect = target.rect_with_fallback_size(80.0, 48.0).inset(-pad, -pad);
        let bounds = clamp_rect_min_size(raw_rect, 4.0);

        let mut props = self.base_properties();
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }
        if let Some(sw) = args
            .get("strokeWidth")
            .or_else(|| args.get("stroke_width"))
            .and_then(|v| v.as_f64())
        {
            props.stroke_width = AnnotationProperties::clamped_control_value(sw);
        }
        props.corner_radius = args
            .get("cornerRadius")
            .or_else(|| args.get("corner_radius"))
            .and_then(|v| v.as_f64())
            .unwrap_or(6.0)
            .clamp(0.0, 80.0);
        if let Some(ls_str) = args
            .get("lineStyle")
            .or_else(|| args.get("line_style"))
            .and_then(|v| v.as_str())
            && let Some(ls) = LineDashStyle::from_raw(ls_str)
        {
            props.line_style = ls;
        }
        if let Some(rot) = args.get("rotation").and_then(|v| v.as_f64()) {
            props.rotation_degrees = AnnotationProperties::normalized_rotation_degrees(rot);
        }

        let mut kind = AnnotationKind::Rectangle;
        if let Some(fill_str) = args.get("fill").and_then(|v| v.as_str()) {
            let Some(mut fill_col) = AnnotateAgentColor::parse(fill_str) else {
                return AgentToolResult::failure(format!("Unknown fill color '{fill_str}'."));
            };
            if fill_col.a > 0.01 {
                let fill_alpha = args
                    .get("fillOpacity")
                    .or_else(|| args.get("fill_opacity"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.18)
                    .clamp(0.05, 1.0);
                fill_col = fill_col.with_alpha(fill_alpha);
                props.fill_color = fill_col;
                kind = AnnotationKind::FilledRectangle;
            } else {
                props.fill_color = Color::TRANSPARENT;
            }
        } else {
            props.fill_color = Color::TRANSPARENT;
        }

        let item = AnnotationItem::new(kind, bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short_id = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short_id,
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_oval(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(target_val) = args.get("target") else {
            return AgentToolResult::failure("add_oval requires 'target'.");
        };
        let target = match AnnotateAgentTarget::from_json_value(target_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };

        let pad = args
            .get("padding")
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0)
            .clamp(-50.0, 200.0);
        let bounds = clamp_rect_min_size(
            target.rect_with_fallback_size(72.0, 56.0).inset(-pad, -pad),
            4.0,
        );

        let mut props = self.base_properties();
        props.fill_color = Color::TRANSPARENT;
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }
        if let Some(sw) = args
            .get("strokeWidth")
            .or_else(|| args.get("stroke_width"))
            .and_then(|v| v.as_f64())
        {
            props.stroke_width = AnnotationProperties::clamped_control_value(sw);
        }
        if let Some(ls_str) = args
            .get("lineStyle")
            .or_else(|| args.get("line_style"))
            .and_then(|v| v.as_str())
            && let Some(ls) = LineDashStyle::from_raw(ls_str)
        {
            props.line_style = ls;
        }
        if let Some(rot) = args.get("rotation").and_then(|v| v.as_f64()) {
            props.rotation_degrees = AnnotationProperties::normalized_rotation_degrees(rot);
        }

        let item = AnnotationItem::new(AnnotationKind::Oval, bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short_id = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short_id,
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_arrow(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(to_val) = args.get("to").or_else(|| args.get("target")) else {
            return AgentToolResult::failure("add_arrow requires 'to'.");
        };
        let to_resolved = match AnnotateAgentTarget::from_json_value(to_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };

        let gap = args
            .get("gap")
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0)
            .clamp(0.0, 64.0);
        let length = args
            .get("length")
            .and_then(|v| v.as_f64())
            .unwrap_or(96.0)
            .clamp(24.0, 600.0);

        let canvas = self.canvas_bounds();
        let obstacles = self.existing_annotation_rects();

        let (start_pt, end_pt) = if let Some(from_val) = args.get("from") {
            let from_resolved = match AnnotateAgentTarget::from_json_value(from_val)
                .and_then(|t| self.resolve_target(&t))
            {
                Ok(r) => r,
                Err(msg) => return AgentToolResult::failure(msg),
            };
            let to_center = to_resolved.center();
            let s_pt = match &from_resolved {
                ResolvedTarget::Point(p) => *p,
                other => point_on_rect_edge_toward(
                    other.rect_with_fallback_size(4.0, 4.0),
                    to_center,
                    gap,
                ),
            };
            let e_pt = match &to_resolved {
                ResolvedTarget::Point(p) => *p,
                other => {
                    point_on_rect_edge_toward(other.rect_with_fallback_size(4.0, 4.0), s_pt, gap)
                }
            };
            (s_pt, e_pt)
        } else {
            auto_arrow_endpoints(&to_resolved, length, gap, canvas, &obstacles)
        };

        if start_pt.distance_to(end_pt) < 4.0 {
            return AgentToolResult::failure("Arrow start and end points are too close together.");
        }

        let mut props = self.base_properties();
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }
        if let Some(sw) = args
            .get("strokeWidth")
            .or_else(|| args.get("stroke_width"))
            .and_then(|v| v.as_f64())
        {
            props.stroke_width = AnnotationProperties::clamped_control_value(sw);
        }

        let style = args
            .get("style")
            .and_then(|v| v.as_str())
            .and_then(ArrowStyle::from_raw)
            .unwrap_or(ArrowStyle::Straight);
        let arrow_type = args
            .get("arrowType")
            .or_else(|| args.get("arrow_type"))
            .and_then(|v| v.as_str())
            .and_then(ArrowType::from_raw)
            .unwrap_or(ArrowType::Tapered);
        let start_head = args
            .get("startHead")
            .or_else(|| args.get("start_head"))
            .and_then(|v| v.as_str())
            .and_then(ArrowEndpointStyle::from_raw)
            .unwrap_or(ArrowEndpointStyle::None);
        let end_head = args
            .get("endHead")
            .or_else(|| args.get("end_head"))
            .and_then(|v| v.as_str())
            .and_then(ArrowEndpointStyle::from_raw)
            .unwrap_or(ArrowEndpointStyle::FilledArrow);

        let geom = ArrowGeometry::new(
            start_pt, end_pt, style, None, arrow_type, start_head, end_head,
        );
        let bounds = geom.bounds();
        let item = AnnotationItem::new(AnnotationKind::Arrow(geom), bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short_id = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short_id,
            "from": point_array(start_pt),
            "to": point_array(end_pt),
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_line(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(from_val) = args.get("from") else {
            return AgentToolResult::failure("add_line requires 'from'.");
        };
        let Some(to_val) = args.get("to") else {
            return AgentToolResult::failure("add_line requires 'to'.");
        };
        let start_pt = match AnnotateAgentTarget::from_json_value(from_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r.center(),
            Err(msg) => return AgentToolResult::failure(msg),
        };
        let end_pt = match AnnotateAgentTarget::from_json_value(to_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r.center(),
            Err(msg) => return AgentToolResult::failure(msg),
        };

        if start_pt.distance_to(end_pt) < 2.0 {
            return AgentToolResult::failure("Line start and end points must be distinct.");
        }

        let mut props = self.base_properties();
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }
        if let Some(sw) = args
            .get("strokeWidth")
            .or_else(|| args.get("stroke_width"))
            .and_then(|v| v.as_f64())
        {
            props.stroke_width = AnnotationProperties::clamped_control_value(sw);
        }
        if let Some(ls_str) = args
            .get("lineStyle")
            .or_else(|| args.get("line_style"))
            .and_then(|v| v.as_str())
            && let Some(ls) = LineDashStyle::from_raw(ls_str)
        {
            props.line_style = ls;
        }

        let bounds = clamp_rect_min_size(Rect::from_points(start_pt, end_pt), 1.0);
        let item = AnnotationItem::new(
            AnnotationKind::Line {
                start: start_pt,
                end: end_pt,
            },
            bounds,
            props,
        );
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short_id = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short_id,
            "from": point_array(start_pt),
            "to": point_array(end_pt)
        }))
    }

    fn tool_add_text(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(raw_text) = args.get("text").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("add_text requires 'text'.");
        };
        let text = raw_text.trim();
        if text.is_empty() {
            return AgentToolResult::failure("add_text 'text' cannot be empty.");
        }

        let resolved_target = if let Some(tv) = args.get("target") {
            match AnnotateAgentTarget::from_json_value(tv).and_then(|t| self.resolve_target(&t)) {
                Ok(r) => Some(r),
                Err(msg) => return AgentToolResult::failure(msg),
            }
        } else {
            None
        };

        let resolved_at = if let Some(av) = args.get("at") {
            match AnnotateAgentTarget::from_json_value(av).and_then(|t| self.resolve_target(&t)) {
                Ok(r) => Some(r),
                Err(msg) => return AgentToolResult::failure(msg),
            }
        } else {
            None
        };

        let mut props = self.base_properties();
        let text_style = args
            .get("style")
            .and_then(|v| v.as_str())
            .and_then(TextStyle::from_raw)
            .unwrap_or_else(|| {
                if resolved_target.is_some() {
                    TextStyle::Callout
                } else {
                    TextStyle::Plain
                }
            });
        props.text_style = text_style;

        let font_size = args
            .get("fontSize")
            .or_else(|| args.get("font_size"))
            .and_then(|v| v.as_f64())
            .unwrap_or(props.font_size)
            .clamp(8.0, 144.0);
        props.font_size = font_size;

        let explicit_color = args.get("color").and_then(|v| v.as_str());
        if let Some(col_str) = explicit_color {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }

        if let Some(fill_str) = args.get("fill").and_then(|v| v.as_str()) {
            let Some(fill_col) = AnnotateAgentColor::parse(fill_str) else {
                return AgentToolResult::failure(format!("Unknown fill color '{fill_str}'."));
            };
            props.fill_color = fill_col;
        } else if matches!(text_style, TextStyle::Label | TextStyle::Callout)
            && props.fill_color.a <= 0.01
        {
            props.fill_color = Color::rgba(0.10, 0.11, 0.14, 0.94);
            if explicit_color.is_none() {
                props.stroke_color = Color::WHITE;
            }
        }

        if let Some(rot) = args.get("rotation").and_then(|v| v.as_f64()) {
            props.rotation_degrees = AnnotationProperties::normalized_rotation_degrees(rot);
        }

        let canvas = self.canvas_bounds();
        let box_size = estimate_text_box_size(text, font_size, text_style, canvas.width);
        let position_pref = args
            .get("position")
            .and_then(|v| v.as_str())
            .unwrap_or("auto");
        let obstacles = self.existing_annotation_rects();

        let bounds = if let Some(ref explicit) = resolved_at {
            match explicit {
                ResolvedTarget::Rect(r) if r.width >= 20.0 && r.height >= 14.0 => *r,
                other => {
                    let c = other.center();
                    clamp_rect_inside(
                        Rect::new(
                            c.x - box_size.width * 0.5,
                            c.y - box_size.height * 0.5,
                            box_size.width,
                            box_size.height,
                        ),
                        canvas,
                    )
                }
            }
        } else if let Some(ref tgt) = resolved_target {
            let gap = if text_style == TextStyle::Callout {
                26.0
            } else {
                12.0
            };
            place_box_near_target(
                box_size,
                tgt.rect_with_fallback_size(8.0, 8.0),
                position_pref,
                gap,
                canvas,
                &obstacles,
            )
        } else {
            let c = canvas.center();
            Rect::new(
                c.x - box_size.width * 0.5,
                c.y - box_size.height * 0.5,
                box_size.width,
                box_size.height,
            )
        };

        if text_style == TextStyle::Callout {
            let tail_pt = if let Some(ref tgt) = resolved_target {
                match tgt {
                    ResolvedTarget::Point(p) => *p,
                    other => point_on_rect_edge_toward(
                        other.rect_with_fallback_size(4.0, 4.0),
                        bounds.center(),
                        4.0,
                    ),
                }
            } else {
                TextBubbleGeometry::default_tail_target(bounds, font_size)
            };
            props.callout_tail_target = Some(tail_pt);
        } else {
            props.callout_tail_target = None;
        }

        let item = AnnotationItem::new(AnnotationKind::Text(text.to_string()), bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short_id = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short_id,
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_highlight(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(target_val) = args.get("target") else {
            return AgentToolResult::failure("add_highlight requires 'target'.");
        };
        let resolved = match AnnotateAgentTarget::from_json_value(target_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };

        let rows: Vec<Rect> = match resolved {
            ResolvedTarget::Point(_) => {
                return AgentToolResult::failure(
                    "add_highlight requires a text block ('t#', {\"text\":\"...\"}) or rectangular region, not a single point.",
                );
            }
            ResolvedTarget::Rect(r) => vec![r.standardized()],
            ResolvedTarget::TextBlock(block) => {
                if block.row_bounds.is_empty() {
                    vec![block.bounds.standardized()]
                } else {
                    block
                        .row_bounds
                        .iter()
                        .copied()
                        .map(Rect::standardized)
                        .collect()
                }
            }
        };

        let mut base_props = self.base_properties();
        base_props.stroke_color = args
            .get("color")
            .and_then(|v| v.as_str())
            .and_then(AnnotateAgentColor::parse)
            .unwrap_or_else(|| Color::from_hex_u32(0xFACC15));
        let opacity = args
            .get("opacity")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.38)
            .clamp(0.05, 0.65);
        base_props.opacity = opacity.min(0.65);

        self.ensure_undo_checkpoint();
        let mut added_refs = Vec::with_capacity(rows.len());
        for row in rows {
            if row.width < 2.0 || row.height < 2.0 {
                continue;
            }
            let mut props = base_props.clone();
            props.stroke_width = ((row.height * 1.15) / 3.0).clamp(1.0, 28.0);
            let mid_y = row.center().y;
            let pts = vec![
                Point::new(row.min_x(), mid_y),
                Point::new(row.max_x(), mid_y),
            ];
            let item = AnnotationItem::new(AnnotationKind::Highlight(pts), row, props);
            let uuid = item.id;
            self.state.with_mut(|s| s.annotations.push(item));
            let short = self.assign_ref(uuid);
            self.created_ids.push(uuid);
            added_refs.push(short);
        }

        if added_refs.is_empty() {
            return AgentToolResult::failure("Target region was too small to highlight.");
        }
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": added_refs[0],
            "ids": added_refs
        }))
    }

    fn tool_add_blur(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }

        let mut target_values: Vec<&serde_json::Value> = Vec::new();
        if let Some(arr) = args.get("targets").and_then(|v| v.as_array()) {
            target_values.extend(arr.iter());
        }
        if let Some(single) = args.get("target") {
            target_values.push(single);
        }
        if target_values.is_empty() {
            return AgentToolResult::failure("add_blur requires 'target' or non-empty 'targets'.");
        }

        let pad = args
            .get("padding")
            .and_then(|v| v.as_f64())
            .unwrap_or(4.0)
            .clamp(0.0, 100.0);
        let blur_type = args
            .get("blurType")
            .or_else(|| args.get("blur_type"))
            .and_then(|v| v.as_str())
            .and_then(BlurType::from_raw)
            .unwrap_or(BlurType::Pixelated);

        let mut base_props = self.base_properties();
        if let Some(intensity) = args.get("intensity").and_then(|v| v.as_f64()) {
            base_props.stroke_width = AnnotationProperties::clamped_control_value(intensity);
        }

        let mut resolved_rects = Vec::with_capacity(target_values.len());
        for tv in target_values {
            let resolved = match AnnotateAgentTarget::from_json_value(tv)
                .and_then(|t| self.resolve_target(&t))
            {
                Ok(r) => r,
                Err(msg) => return AgentToolResult::failure(msg),
            };
            let rect = clamp_rect_min_size(
                resolved
                    .rect_with_fallback_size(72.0, 28.0)
                    .inset(-pad, -pad),
                4.0,
            );
            resolved_rects.push(rect);
        }

        self.ensure_undo_checkpoint();
        let mut created = Vec::with_capacity(resolved_rects.len());
        for rect in resolved_rects {
            let item =
                AnnotationItem::new(AnnotationKind::Blur(blur_type), rect, base_props.clone());
            let uuid = item.id;
            self.state.with_mut(|s| s.annotations.push(item));
            let short = self.assign_ref(uuid);
            self.created_ids.push(uuid);
            created.push(short);
        }
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": created[0],
            "ids": created,
            "blurType": blur_type.raw_value()
        }))
    }

    fn tool_add_spotlight(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(target_val) = args.get("target") else {
            return AgentToolResult::failure("add_spotlight requires 'target'.");
        };
        let resolved = match AnnotateAgentTarget::from_json_value(target_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };
        let pad = args
            .get("padding")
            .and_then(|v| v.as_f64())
            .unwrap_or(8.0)
            .clamp(-20.0, 200.0);
        let bounds = clamp_rect_min_size(
            resolved
                .rect_with_fallback_size(120.0, 80.0)
                .inset(-pad, -pad),
            8.0,
        );

        let mut props = self.base_properties();
        if let Some(dim) = args
            .get("dimOpacity")
            .or_else(|| args.get("dim_opacity"))
            .or_else(|| args.get("opacity"))
            .and_then(|v| v.as_f64())
        {
            props.spotlight_opacity = AnnotationProperties::clamped_spotlight_opacity(dim);
        }

        let item = AnnotationItem::new(AnnotationKind::Spotlight, bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_counter(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(target_val) = args.get("target") else {
            return AgentToolResult::failure("add_counter requires 'target'.");
        };
        let resolved = match AnnotateAgentTarget::from_json_value(target_val)
            .and_then(|t| self.resolve_target(&t))
        {
            Ok(r) => r,
            Err(msg) => return AgentToolResult::failure(msg),
        };

        let mut props = self.base_properties();
        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            props.stroke_color = col;
        }
        if let Some(sz) = args.get("size").and_then(|v| v.as_f64()) {
            props.stroke_width = if sz > 20.0 {
                AnnotationProperties::control_value_for_counter_diameter(sz)
            } else {
                AnnotationProperties::clamped_control_value(sz)
            };
        }

        let diameter = AnnotationProperties::counter_diameter(props.stroke_width);
        let r = diameter * 0.5;
        let gap = 6.0;
        let pos = args
            .get("position")
            .and_then(|v| v.as_str())
            .unwrap_or("auto");

        let center = match &resolved {
            ResolvedTarget::Point(p) => *p,
            other => {
                let rect = other.rect_with_fallback_size(24.0, 24.0);
                match pos {
                    "center" => rect.center(),
                    "topRight" => Point::new(rect.max_x() + gap, rect.min_y() - gap * 0.5),
                    "bottomLeft" => Point::new(rect.min_x() - gap, rect.max_y() + gap * 0.5),
                    "bottomRight" => Point::new(rect.max_x() + gap, rect.max_y() + gap * 0.5),
                    "above" => Point::new(rect.center().x, rect.min_y() - r - gap),
                    "below" => Point::new(rect.center().x, rect.max_y() + r + gap),
                    "right" => Point::new(rect.max_x() + r + gap, rect.center().y),
                    "left" => Point::new(rect.min_x() - r - gap, rect.center().y),
                    _ => Point::new(rect.min_x() - r * 0.6, rect.min_y() - r * 0.4),
                }
            }
        };

        let bounds = clamp_rect_inside(
            Rect::new(center.x - r, center.y - r, diameter, diameter),
            self.canvas_bounds(),
        );

        let point_to_target = args
            .get("pointToTarget")
            .or_else(|| args.get("point_to_target"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if point_to_target {
            let arrow_pt = match &resolved {
                ResolvedTarget::Point(p) => *p,
                other => point_on_rect_edge_toward(
                    other.rect_with_fallback_size(4.0, 4.0),
                    bounds.center(),
                    2.0,
                ),
            };
            if arrow_pt.distance_to(bounds.center()) > diameter * 0.6 {
                props.counter_arrow_target = Some(arrow_pt);
            }
        }

        let explicit_val = args
            .get("value")
            .and_then(|v| v.as_i64())
            .map(|n| (n as i32).max(1));

        self.ensure_undo_checkpoint();
        let (uuid, assigned_val) = self.state.with_mut(|state| {
            let val = explicit_val.unwrap_or(state.next_counter_value.max(1));
            if val >= state.next_counter_value {
                state.next_counter_value = val + 1;
            }
            let item = AnnotationItem::new(AnnotationKind::Counter(val), bounds, props);
            let id = item.id;
            state.annotations.push(item);
            (id, val)
        });
        let short = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "value": assigned_val,
            "rect": rect_array(bounds)
        }))
    }

    fn tool_add_watermark(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(raw_text) = args.get("text").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("add_watermark requires 'text'.");
        };
        let text = raw_text.trim();
        if text.is_empty() {
            return AgentToolResult::failure("add_watermark 'text' cannot be empty.");
        }

        let style = args
            .get("style")
            .and_then(|v| v.as_str())
            .and_then(WatermarkStyle::from_raw)
            .unwrap_or(WatermarkStyle::Diagonal);

        let mut props = self.base_properties();
        props.watermark_style = style;
        props.stroke_color = args
            .get("color")
            .and_then(|v| v.as_str())
            .and_then(AnnotateAgentColor::parse)
            .unwrap_or(Color::WHITE);
        props.font_size = args
            .get("fontSize")
            .or_else(|| args.get("font_size"))
            .and_then(|v| v.as_f64())
            .unwrap_or(28.0)
            .clamp(10.0, 144.0);
        props.opacity = AnnotationProperties::clamped_opacity(
            args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.22),
        );
        props.rotation_degrees = args.get("rotation").and_then(|v| v.as_f64()).map_or_else(
            || style.default_rotation_degrees(),
            AnnotationProperties::clamped_rotation_degrees,
        );

        let canvas = self.canvas_bounds();
        let bounds = match style {
            WatermarkStyle::Single => {
                let w = (text.chars().count() as f64 * props.font_size * 0.62 + 24.0)
                    .clamp(80.0, canvas.width.max(80.0));
                let h = (props.font_size * 1.5).max(24.0);
                Rect::new(
                    (canvas.max_x() - w - 20.0).max(canvas.min_x()),
                    (canvas.max_y() - h - 20.0).max(canvas.min_y()),
                    w,
                    h,
                )
            }
            WatermarkStyle::Diagonal | WatermarkStyle::Tiled => canvas,
        };

        let item = AnnotationItem::new(AnnotationKind::Watermark(text.to_string()), bounds, props);
        let uuid = item.id;
        self.ensure_undo_checkpoint();
        self.state.with_mut(|s| s.annotations.push(item));
        let short = self.assign_ref(uuid);
        self.created_ids.push(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "style": style.raw_value(),
            "rect": rect_array(bounds)
        }))
    }

    fn tool_update_annotation(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(raw_id) = args.get("id").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("update_annotation requires 'id'.");
        };
        let Some(uuid) = self.resolve_annotation_uuid(raw_id) else {
            return AgentToolResult::failure(format!("Unknown annotation '{raw_id}'."));
        };

        let resolved_from = if let Some(fv) = args.get("from") {
            match AnnotateAgentTarget::from_json_value(fv).and_then(|t| self.resolve_target(&t)) {
                Ok(r) => Some(r.center()),
                Err(msg) => return AgentToolResult::failure(msg),
            }
        } else {
            None
        };

        let resolved_to = if let Some(tv) = args.get("to") {
            match AnnotateAgentTarget::from_json_value(tv).and_then(|t| self.resolve_target(&t)) {
                Ok(r) => Some(r.center()),
                Err(msg) => return AgentToolResult::failure(msg),
            }
        } else {
            None
        };

        let current_item = self
            .state
            .with(|s| s.annotations.iter().find(|a| a.id == uuid).cloned());
        let Some(old_item) = current_item else {
            return AgentToolResult::failure(format!("Annotation '{raw_id}' not found."));
        };

        let mut updated = old_item.clone();

        if let Some(rect_arr) = args.get("rect").and_then(|v| v.as_array()) {
            if rect_arr.len() != 4 {
                return AgentToolResult::failure("'rect' must be [x, y, width, height].");
            }
            let nums: Option<Vec<f64>> = rect_arr.iter().map(|v| v.as_f64()).collect();
            let Some(nums) = nums else {
                return AgentToolResult::failure("'rect' values must be finite numbers.");
            };
            let next_rect = clamp_rect_min_size(Rect::new(nums[0], nums[1], nums[2], nums[3]), 2.0);
            updated = updated.applying_resize_bounds(next_rect);
        }

        if let Some(mv_arr) = args
            .get("moveBy")
            .or_else(|| args.get("move_by"))
            .and_then(|v| v.as_array())
        {
            if mv_arr.len() != 2 {
                return AgentToolResult::failure("'moveBy' must be [dx, dy].");
            }
            let (Some(dx), Some(dy)) = (mv_arr[0].as_f64(), mv_arr[1].as_f64()) else {
                return AgentToolResult::failure("'moveBy' values must be numbers.");
            };
            updated = updated.translated_by(dx, dy);
        }

        if let Some(col_str) = args.get("color").and_then(|v| v.as_str()) {
            let Some(col) = AnnotateAgentColor::parse(col_str) else {
                return AgentToolResult::failure(format!("Unknown color '{col_str}'."));
            };
            updated.properties.stroke_color = col;
        }

        if let Some(fill_str) = args.get("fill").and_then(|v| v.as_str()) {
            let Some(fill_col) = AnnotateAgentColor::parse(fill_str) else {
                return AgentToolResult::failure(format!("Unknown fill color '{fill_str}'."));
            };
            updated.properties.fill_color = fill_col;
            if matches!(
                updated.kind,
                AnnotationKind::Rectangle | AnnotationKind::FilledRectangle
            ) {
                updated.kind = if fill_col.a > 0.01 {
                    AnnotationKind::FilledRectangle
                } else {
                    AnnotationKind::Rectangle
                };
            }
        }

        if let Some(sw) = args
            .get("strokeWidth")
            .or_else(|| args.get("stroke_width"))
            .and_then(|v| v.as_f64())
        {
            updated.properties.stroke_width = AnnotationProperties::clamped_control_value(sw);
        }
        if let Some(fs) = args
            .get("fontSize")
            .or_else(|| args.get("font_size"))
            .and_then(|v| v.as_f64())
        {
            updated.properties.font_size = fs.clamp(8.0, 144.0);
        }
        if let Some(op) = args.get("opacity").and_then(|v| v.as_f64()) {
            if matches!(updated.kind, AnnotationKind::Spotlight) {
                updated.properties.spotlight_opacity =
                    AnnotationProperties::clamped_spotlight_opacity(op);
            } else {
                updated.properties.opacity = op.clamp(0.05, 1.0);
            }
        }
        if let Some(cr) = args
            .get("cornerRadius")
            .or_else(|| args.get("corner_radius"))
            .and_then(|v| v.as_f64())
        {
            updated.properties.corner_radius = cr.clamp(0.0, 80.0);
        }
        if let Some(rot) = args.get("rotation").and_then(|v| v.as_f64()) {
            updated.properties.rotation_degrees = updated.kind.clamped_rotation_degrees(rot);
        }
        if let Some(ls_str) = args
            .get("lineStyle")
            .or_else(|| args.get("line_style"))
            .and_then(|v| v.as_str())
            && let Some(ls) = LineDashStyle::from_raw(ls_str)
        {
            updated.properties.line_style = ls;
        }

        let style_str = args.get("style").and_then(|v| v.as_str());
        let blur_str = args
            .get("blurType")
            .or_else(|| args.get("blur_type"))
            .and_then(|v| v.as_str());
        let new_text = args.get("text").and_then(|v| v.as_str());
        let new_value = args.get("value").and_then(|v| v.as_i64()).map(|n| n as i32);

        match &mut updated.kind {
            AnnotationKind::Arrow(geom) => {
                let s = resolved_from.unwrap_or(geom.start);
                let e = resolved_to.unwrap_or(geom.end);
                let st = style_str
                    .and_then(ArrowStyle::from_raw)
                    .unwrap_or(geom.style);
                let next_geom = ArrowGeometry::new(
                    s,
                    e,
                    st,
                    None,
                    geom.arrow_type,
                    geom.start_head,
                    geom.end_head,
                );
                updated.bounds = next_geom.bounds();
                *geom = next_geom;
            }
            AnnotationKind::Line { start, end } => {
                if let Some(s) = resolved_from {
                    *start = s;
                }
                if let Some(e) = resolved_to {
                    *end = e;
                }
                updated.bounds = clamp_rect_min_size(Rect::from_points(*start, *end), 1.0);
            }
            AnnotationKind::Text(t) => {
                if let Some(nt) = new_text {
                    *t = nt.trim().to_string();
                }
                if let Some(st) = style_str.and_then(TextStyle::from_raw) {
                    updated.properties.text_style = st;
                }
                if let Some(tp) = resolved_to {
                    updated.properties.callout_tail_target = Some(tp);
                }
            }
            AnnotationKind::Watermark(w) => {
                if let Some(nt) = new_text {
                    *w = nt.trim().to_string();
                }
                if let Some(st) = style_str.and_then(WatermarkStyle::from_raw) {
                    updated.properties.watermark_style = st;
                }
            }
            AnnotationKind::Counter(val) => {
                if let Some(nv) = new_value {
                    *val = nv.max(1);
                }
                if let Some(tp) = resolved_to {
                    updated.properties.counter_arrow_target = Some(tp);
                }
            }
            AnnotationKind::Blur(bt) => {
                if let Some(nb) = blur_str.or(style_str).and_then(BlurType::from_raw) {
                    *bt = nb;
                }
            }
            _ => {}
        }

        if annotations_identical(&old_item, &updated) {
            let short = self.assign_ref(uuid);
            return AgentToolResult::encoded(&serde_json::json!({
                "id": short,
                "changed": false
            }));
        }

        self.ensure_undo_checkpoint();
        self.state.with_mut(|state| {
            if let Some(slot) = state.annotations.iter_mut().find(|a| a.id == uuid) {
                *slot = updated.clone();
            }
        });
        let short = self.assign_ref(uuid);
        self.record_mutation();

        AgentToolResult::encoded(&serde_json::json!({
            "id": short,
            "changed": true,
            "rect": rect_array(updated.resize_bounds())
        }))
    }

    fn tool_delete_annotations(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let delete_all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
        let delete_selected = args
            .get("selected")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut target_uuids: HashSet<Uuid> = HashSet::new();
        if delete_all {
            self.state.with(|s| {
                target_uuids.extend(s.annotations.iter().map(|a| a.id));
            });
        } else if delete_selected {
            self.state.with(|s| {
                target_uuids.extend(s.selected_annotation_ids.iter().copied());
                if let Some(id) = s.selected_annotation_id {
                    target_uuids.insert(id);
                }
            });
        } else if let Some(ids_arr) = args.get("ids").and_then(|v| v.as_array()) {
            for v in ids_arr {
                let Some(id_str) = v.as_str() else {
                    continue;
                };
                let Some(uuid) = self.resolve_annotation_uuid(id_str) else {
                    return AgentToolResult::failure(format!("Unknown annotation '{id_str}'."));
                };
                target_uuids.insert(uuid);
            }
        } else {
            return AgentToolResult::failure(
                "delete_annotations requires 'ids', 'selected: true', or 'all: true'.",
            );
        }

        if target_uuids.is_empty() {
            return AgentToolResult::encoded(&serde_json::json!({ "deleted": 0 }));
        }

        self.ensure_undo_checkpoint();
        let removed_count = self.state.with_mut(|state| {
            let before = state.annotations.len();
            state.annotations.retain(|a| !target_uuids.contains(&a.id));
            state
                .selected_annotation_ids
                .retain(|id| !target_uuids.contains(id));
            if state
                .selected_annotation_id
                .is_some_and(|id| target_uuids.contains(&id))
            {
                state.selected_annotation_id = state.selected_annotation_ids.iter().next().copied();
            }
            before.saturating_sub(state.annotations.len())
        });
        self.created_ids.retain(|id| !target_uuids.contains(id));
        if removed_count > 0 {
            self.record_mutation();
        }

        AgentToolResult::encoded(&serde_json::json!({ "deleted": removed_count }))
    }

    fn tool_arrange(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if let Err(err) = self.check_change_budget() {
            return err;
        }
        let Some(action_str) = args.get("action").and_then(|v| v.as_str()) else {
            return AgentToolResult::failure("arrange requires 'action'.");
        };
        let action = match action_str.trim() {
            "front" | "bringToFront" => AnnotationArrangeAction::BringToFront,
            "forward" | "bringForward" => AnnotationArrangeAction::BringForward,
            "backward" | "sendBackward" => AnnotationArrangeAction::SendBackward,
            "back" | "sendToBack" => AnnotationArrangeAction::SendToBack,
            other => {
                return AgentToolResult::failure(format!("Unknown arrange action '{other}'."));
            }
        };

        let mut target_uuids: HashSet<Uuid> = HashSet::new();
        if let Some(arr) = args.get("ids").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    let Some(uuid) = self.resolve_annotation_uuid(s) else {
                        return AgentToolResult::failure(format!("Unknown annotation '{s}'."));
                    };
                    target_uuids.insert(uuid);
                }
            }
        }
        if let Some(single) = args.get("id").and_then(|v| v.as_str()) {
            let Some(uuid) = self.resolve_annotation_uuid(single) else {
                return AgentToolResult::failure(format!("Unknown annotation '{single}'."));
            };
            target_uuids.insert(uuid);
        }
        if target_uuids.is_empty() {
            self.state.with(|s| {
                target_uuids.extend(s.selected_annotation_ids.iter().copied());
                if let Some(id) = s.selected_annotation_id {
                    target_uuids.insert(id);
                }
            });
        }
        if target_uuids.is_empty() {
            return AgentToolResult::failure("No annotations specified or selected to arrange.");
        }

        let before_order: Vec<Uuid> = self
            .state
            .with(|s| s.annotations.iter().map(|a| a.id).collect());
        let mut reordered = self.state.with(|s| s.annotations.clone());
        reorder_annotations_in_place(&mut reordered, &target_uuids, action);
        let after_order: Vec<Uuid> = reordered.iter().map(|a| a.id).collect();

        if before_order != after_order {
            self.ensure_undo_checkpoint();
            self.state.with_mut(|s| s.annotations = reordered);
            self.record_mutation();
        }

        AgentToolResult::encoded(&serde_json::json!({
            "changed": before_order != after_order,
            "action": action_str
        }))
    }

    fn tool_select(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if args.get("none").and_then(|v| v.as_bool()).unwrap_or(false)
            || args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false)
        {
            self.created_ids.clear();
            self.state.with_mut(AnnotateState::deselect_all);
            return AgentToolResult::encoded(&serde_json::json!({ "selection": [] }));
        }
        if args.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
            self.created_ids.clear();
            self.state.with_mut(AnnotateState::select_all);
            let scene = self.build_scene(true);
            return AgentToolResult::encoded(&serde_json::json!({ "selection": scene.selection }));
        }

        let Some(ids_arr) = args.get("ids").and_then(|v| v.as_array()) else {
            return AgentToolResult::failure(
                "select requires 'ids', 'all: true', or 'none: true'.",
            );
        };

        let mut uuids = Vec::new();
        let mut refs = Vec::new();
        for v in ids_arr {
            let Some(s) = v.as_str() else {
                continue;
            };
            let Some(uuid) = self.resolve_annotation_uuid(s) else {
                return AgentToolResult::failure(format!("Unknown annotation '{s}'."));
            };
            uuids.push(uuid);
            refs.push(self.assign_ref(uuid));
        }
        self.created_ids.clear();
        self.state.with_mut(|state| {
            state.selected_annotation_ids = uuids.iter().copied().collect();
            state.selected_annotation_id = uuids.last().copied();
        });

        AgentToolResult::encoded(&serde_json::json!({ "selection": refs }))
    }

    fn tool_set_canvas(&mut self, args: &serde_json::Value) -> AgentToolResult {
        if !self.surface.allows_agent_canvas_changes() {
            return AgentToolResult::failure(
                "Canvas settings are not available while marking up a capture. Change annotations only.",
            );
        }
        if let Err(err) = self.check_change_budget() {
            return err;
        }

        let current_effects = self.state.with(|s| s.effects.clone());
        let mut next = current_effects.clone();

        if let Some(bg_str) = args.get("background").and_then(|v| v.as_str()) {
            let trimmed = bg_str.trim();
            if trimmed.eq_ignore_ascii_case("none") {
                next.background = BackgroundStyle::None;
            } else if let Some(preset) = GradientPreset::from_raw(trimmed) {
                next.background = BackgroundStyle::Gradient(preset);
            } else if trimmed.eq_ignore_ascii_case("gradient") {
                next.background = BackgroundStyle::Gradient(GradientPreset::BluePurple);
            } else if trimmed.eq_ignore_ascii_case("wallpaper")
                || trimmed.to_ascii_lowercase().starts_with("wallpaper-")
            {
                let wallpapers = discover_bundled_wallpapers();
                if let Some((_, wp_path)) = wallpapers
                    .iter()
                    .find(|(meta, _)| meta.id.eq_ignore_ascii_case(trimmed))
                    .or_else(|| wallpapers.first())
                {
                    next.background = BackgroundStyle::Wallpaper(wp_path.clone());
                } else {
                    next.background = BackgroundStyle::Gradient(GradientPreset::BluePurple);
                }
            } else if trimmed.eq_ignore_ascii_case("blurred") {
                let wallpapers = discover_bundled_wallpapers();
                if let Some((_, wp_path)) = wallpapers.first() {
                    next.background = BackgroundStyle::Blurred(wp_path.clone());
                } else {
                    next.background = BackgroundStyle::SolidColor(Color::from_hex_u32(0x1E293B));
                }
                next.is_blurred_background_enabled = true;
            } else if let Some(col) = AnnotateAgentColor::parse(trimmed) {
                next.background = if col.a <= 0.01 {
                    BackgroundStyle::None
                } else {
                    BackgroundStyle::SolidColor(col)
                };
            } else {
                return AgentToolResult::failure(format!("Unknown canvas background '{trimmed}'."));
            }

            if !matches!(next.background, BackgroundStyle::None)
                && args.get("padding").is_none()
                && next.padding <= 0.0
            {
                next.padding = 32.0;
            }
        }

        if let Some(blurred) = args.get("blurred").and_then(|v| v.as_bool()) {
            next.is_blurred_background_enabled = blurred;
        }
        if let Some(eff_str) = args
            .get("blurEffect")
            .or_else(|| args.get("blur_effect"))
            .and_then(|v| v.as_str())
            && let Some(eff) = BlurredBackgroundEffect::from_raw(eff_str)
        {
            next.blur_effect = eff;
        }
        if let Some(pad) = args.get("padding").and_then(|v| v.as_f64()) {
            next.padding = pad.clamp(0.0, 200.0);
        }
        if let Some(sh) = args.get("shadow").and_then(|v| v.as_f64()) {
            next.shadow = sh.clamp(0.0, 1.0);
        }
        if let Some(cr) = args
            .get("cornerRadius")
            .or_else(|| args.get("corner_radius"))
            .and_then(|v| v.as_f64())
        {
            next.corner_radius = cr.clamp(0.0, 80.0);
        }
        if let Some(ar_str) = args
            .get("aspectRatio")
            .or_else(|| args.get("aspect_ratio"))
            .and_then(|v| v.as_str())
        {
            let normalized = match ar_str.trim().to_ascii_lowercase().as_str() {
                "auto" => Some(AspectRatioOption::Auto),
                "free" => Some(AspectRatioOption::Free),
                "1:1" | "square" => Some(AspectRatioOption::Square),
                "4:3" => Some(AspectRatioOption::Ratio4x3),
                "3:2" => Some(AspectRatioOption::Ratio3x2),
                "16:9" => Some(AspectRatioOption::Ratio16x9),
                _ => AspectRatioOption::from_raw(ar_str),
            };
            let Some(ar) = normalized else {
                return AgentToolResult::failure(format!("Unknown aspect ratio '{ar_str}'."));
            };
            next.aspect_ratio = ar;
        }
        if let Some(or_str) = args.get("orientation").and_then(|v| v.as_str())
            && let Some(or_val) = AspectRatioOrientation::from_raw(or_str)
        {
            next.orientation = or_val;
        }
        if let Some(al_str) = args.get("alignment").and_then(|v| v.as_str()) {
            let Some(al) = ImageAlignment::from_raw(al_str) else {
                return AgentToolResult::failure(format!("Unknown alignment '{al_str}'."));
            };
            next.alignment = al;
        }

        if next != current_effects {
            if self.canvas_before_run.is_none() {
                self.canvas_before_run = Some(current_effects);
            }
            self.state.with_mut(|s| s.effects = next.clone());
            self.record_mutation();
        }

        AgentToolResult::encoded(&describe_canvas(&next))
    }
}

impl AgentToolbox for AnnotateAgentToolbox<'_> {
    fn tool_specs(&self) -> Vec<AgentToolSpec> {
        AnnotateAgentToolCatalog::specs(self.surface)
    }

    fn scene_summary(&self) -> String {
        let texts: Vec<AnnotateSceneTextEntry> = self
            .analysis
            .text_blocks
            .iter()
            .take(120)
            .enumerate()
            .map(|(i, b)| AnnotateSceneTextEntry {
                id: format!("t{}", i + 1),
                text: b.text.clone(),
                rect: rect_array(b.bounds),
            })
            .collect();
        let elements: Vec<AnnotateSceneElementEntry> = self
            .analysis
            .ui_elements
            .iter()
            .map(|el| AnnotateSceneElementEntry {
                id: el.id.clone(),
                rect: rect_array(el.rect),
            })
            .collect();

        let ref_map = &self.ref_by_uuid;
        let allow_canvas = self.surface.allows_agent_canvas_changes();
        let scene = self.state.with(|state| {
            let img_rect = state.base_canvas_rect();
            let annotations: Vec<AnnotateSceneAnnotationEntry> = state
                .annotations
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let short = ref_map
                        .get(&item.id)
                        .cloned()
                        .unwrap_or_else(|| format!("a{}", idx + 1));
                    describe_annotation_entry(short, item)
                })
                .collect();
            let selection: Vec<String> = state
                .annotations
                .iter()
                .filter(|a| state.selected_annotation_ids.contains(&a.id))
                .filter_map(|a| ref_map.get(&a.id).cloned())
                .collect();
            AnnotateAgentScene {
                coordinates: "top-left".to_string(),
                image: serde_json::json!({
                    "width": round1(img_rect.width),
                    "height": round1(img_rect.height)
                }),
                texts,
                elements,
                annotations,
                selection,
                canvas: allow_canvas.then(|| describe_canvas(&state.effects)),
            }
        });

        serde_json::to_string(&scene).unwrap_or_else(|_| "{}".to_string())
    }

    fn call_tool(&mut self, name: &str, args_json: &str) -> AgentToolResult {
        let Some(tool) = AnnotateAgentToolName::parse(name) else {
            return AgentToolResult::failure(format!("Unknown Annotate tool '{name}'."));
        };

        let raw_args = if args_json.trim().is_empty() {
            "{}"
        } else {
            args_json
        };
        let args: serde_json::Value = match serde_json::from_str(raw_args) {
            Ok(v) => v,
            Err(err) => {
                return AgentToolResult::failure(format!(
                    "Invalid JSON arguments for '{name}': {err}"
                ));
            }
        };

        match tool {
            AnnotateAgentToolName::GetScene => self.tool_get_scene(),
            AnnotateAgentToolName::FindText => self.tool_find_text(&args),
            AnnotateAgentToolName::AddBox => self.tool_add_box(&args),
            AnnotateAgentToolName::AddOval => self.tool_add_oval(&args),
            AnnotateAgentToolName::AddArrow => self.tool_add_arrow(&args),
            AnnotateAgentToolName::AddLine => self.tool_add_line(&args),
            AnnotateAgentToolName::AddText => self.tool_add_text(&args),
            AnnotateAgentToolName::AddHighlight => self.tool_add_highlight(&args),
            AnnotateAgentToolName::AddBlur => self.tool_add_blur(&args),
            AnnotateAgentToolName::AddSpotlight => self.tool_add_spotlight(&args),
            AnnotateAgentToolName::AddCounter => self.tool_add_counter(&args),
            AnnotateAgentToolName::AddWatermark => self.tool_add_watermark(&args),
            AnnotateAgentToolName::UpdateAnnotation => self.tool_update_annotation(&args),
            AnnotateAgentToolName::DeleteAnnotations => self.tool_delete_annotations(&args),
            AnnotateAgentToolName::Arrange => self.tool_arrange(&args),
            AnnotateAgentToolName::Select => self.tool_select(&args),
            AnnotateAgentToolName::SetCanvas => self.tool_set_canvas(&args),
        }
    }

    fn surface(&self) -> AgentSurface {
        self.surface
    }

    fn is_read_only(&self, name: &str) -> bool {
        if name == SNAPSHOT_TOOL_NAME {
            return true;
        }
        AnnotateAgentToolName::parse(name).is_some_and(AnnotateAgentToolName::is_read_only)
    }

    fn change_count(&self) -> usize {
        self.total_changes
    }
}

// =============================================================================
// 7. Geometry, Placement, Z-Order & Equality Helpers (Top-Left Y-Down Space)
// =============================================================================

fn annotations_identical(a: &AnnotationItem, b: &AnnotationItem) -> bool {
    a.id == b.id && a.kind == b.kind && a.bounds == b.bounds && a.properties == b.properties
}

fn clamp_rect_min_size(rect: Rect, min_side: f64) -> Rect {
    let s = rect.standardized();
    Rect::new(s.x, s.y, s.width.max(min_side), s.height.max(min_side))
}

fn clamp_rect_inside(mut rect: Rect, canvas: Rect) -> Rect {
    let canvas = canvas.standardized();
    if canvas.width <= 0.0 || canvas.height <= 0.0 {
        return rect;
    }
    if rect.width <= canvas.width {
        rect.x = rect.x.clamp(canvas.min_x(), canvas.max_x() - rect.width);
    } else {
        rect.x = canvas.min_x();
    }
    if rect.height <= canvas.height {
        rect.y = rect.y.clamp(canvas.min_y(), canvas.max_y() - rect.height);
    } else {
        rect.y = canvas.min_y();
    }
    rect
}

fn point_on_rect_edge_toward(rect: Rect, from: Point, outward_gap: f64) -> Point {
    let r = rect.standardized().inset(-outward_gap, -outward_gap);
    let c = r.center();
    let dx = from.x - c.x;
    let dy = from.y - c.y;
    if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
        return Point::new(c.x, r.min_y());
    }
    let hw = (r.width * 0.5).max(1.0);
    let hh = (r.height * 0.5).max(1.0);
    let scale_x = if dx.abs() > 1e-6 {
        hw / dx.abs()
    } else {
        f64::INFINITY
    };
    let scale_y = if dy.abs() > 1e-6 {
        hh / dy.abs()
    } else {
        f64::INFINITY
    };
    let t = scale_x.min(scale_y);
    Point::new(c.x + dx * t, c.y + dy * t)
}

/// Chooses a clean arrow origin outside `target` in top-left (`y` down) coordinates:
/// prefers diagonals from below (`dy > 0`), then diagonals from above (`dy < 0`), then sides.
fn auto_arrow_endpoints(
    target: &ResolvedTarget,
    length: f64,
    gap: f64,
    canvas: Rect,
    obstacles: &[Rect],
) -> (Point, Point) {
    let target_rect = target.rect_with_fallback_size(8.0, 8.0);
    let c = target_rect.center();
    let directions: [(f64, f64); 8] = [
        (1.0, 1.0),
        (-1.0, 1.0),
        (1.0, -1.0),
        (-1.0, -1.0),
        (1.0, 0.0),
        (-1.0, 0.0),
        (0.0, 1.0),
        (0.0, -1.0),
    ];

    let mut best: Option<(Point, Point, f64)> = None;
    for (idx, (dx, dy)) in directions.into_iter().enumerate() {
        let len = (dx * dx + dy * dy).sqrt().max(1.0);
        let ux = dx / len;
        let uy = dy / len;
        let far_probe = Point::new(c.x + ux * 1000.0, c.y + uy * 1000.0);
        let tip = match target {
            ResolvedTarget::Point(p) => Point::new(p.x + ux * gap, p.y + uy * gap),
            _ => point_on_rect_edge_toward(target_rect, far_probe, gap),
        };
        let raw_start = Point::new(tip.x + ux * length, tip.y + uy * length);
        let clamped_start = Point::new(
            raw_start.x.clamp(
                canvas.min_x() + 8.0,
                (canvas.max_x() - 8.0).max(canvas.min_x() + 8.0),
            ),
            raw_start.y.clamp(
                canvas.min_y() + 8.0,
                (canvas.max_y() - 8.0).max(canvas.min_y() + 8.0),
            ),
        );
        let actual_len = clamped_start.distance_to(tip);
        if actual_len < 16.0 {
            continue;
        }

        let mut score = actual_len.min(length) - (idx as f64) * 2.5;
        score -= raw_start.distance_to(clamped_start) * 1.5;

        let seg_box = Rect::from_points(clamped_start, tip);
        for obs in obstacles {
            if let Some(inter) = seg_box.intersection(*obs) {
                score -= (inter.width * inter.height).sqrt() * 2.0;
            }
        }
        if target_rect.contains_point(clamped_start) {
            score -= 500.0;
        }

        if best.is_none_or(|(_, _, b_score)| score > b_score) {
            best = Some((clamped_start, tip, score));
        }
    }

    best.map_or_else(
        || (Point::new(c.x + length, c.y + length), c),
        |(s, e, _)| (s, e),
    )
}

fn estimate_text_box_size(text: &str, font_size: f64, style: TextStyle, canvas_width: f64) -> Size {
    let insets = TextBubbleGeometry::content_insets(style, font_size);
    let max_box_w = (canvas_width * 0.6).max(120.0);
    let max_text_w = (max_box_w - insets.width * 2.0).max(60.0);
    let char_w = font_size * 0.58;
    let max_cols = (max_text_w / char_w).floor().max(8.0) as usize;

    let mut widest_chars = 1usize;
    let mut total_lines = 0usize;
    for raw_line in text.lines() {
        let count = raw_line.chars().count().max(1);
        widest_chars = widest_chars.max(count.min(max_cols));
        total_lines += count.div_ceil(max_cols);
    }
    total_lines = total_lines.max(1);

    let text_w = (widest_chars as f64) * char_w;
    let text_h = (total_lines as f64) * (font_size * 1.28);
    Size::new(
        (text_w + insets.width * 2.0).ceil().max(32.0),
        (text_h + insets.height * 2.0)
            .ceil()
            .max(font_size + insets.height * 2.0),
    )
}

/// Places a label/callout box near `target` in top-left (`y` down) coordinates:
/// `"above"` -> `y = target.min_y() - gap - h`, `"below"` -> `y = target.max_y() + gap`.
fn place_box_near_target(
    size: Size,
    target: Rect,
    preference: &str,
    gap: f64,
    canvas: Rect,
    obstacles: &[Rect],
) -> Rect {
    let tc = target.center();
    let above = Rect::new(
        tc.x - size.width * 0.5,
        target.min_y() - gap - size.height,
        size.width,
        size.height,
    );
    let below = Rect::new(
        tc.x - size.width * 0.5,
        target.max_y() + gap,
        size.width,
        size.height,
    );
    let right = Rect::new(
        target.max_x() + gap,
        tc.y - size.height * 0.5,
        size.width,
        size.height,
    );
    let left = Rect::new(
        target.min_x() - gap - size.width,
        tc.y - size.height * 0.5,
        size.width,
        size.height,
    );

    let ordered = match preference {
        "above" => [above, below, right, left],
        "below" => [below, above, right, left],
        "right" => [right, left, above, below],
        "left" => [left, right, above, below],
        _ => [above, below, right, left],
    };

    let mut best: Option<(Rect, f64)> = None;
    for (idx, cand) in ordered.into_iter().enumerate() {
        let clamped = clamp_rect_inside(cand, canvas);
        let mut penalty = (idx as f64) * 10.0;
        penalty += cand.origin().distance_to(clamped.origin()) * 2.0;
        if let Some(inter) = clamped.intersection(target) {
            penalty += inter.width * inter.height * 4.0;
        }
        for obs in obstacles {
            if let Some(inter) = clamped.intersection(*obs) {
                penalty += inter.width * inter.height;
            }
        }
        if best.is_none_or(|(_, b_pen)| penalty < b_pen) {
            best = Some((clamped, penalty));
        }
    }

    best.map_or_else(|| clamp_rect_inside(above, canvas), |(r, _)| r)
}

fn reorder_annotations_in_place(
    items: &mut Vec<AnnotationItem>,
    selected: &HashSet<Uuid>,
    action: AnnotationArrangeAction,
) {
    if items.len() <= 1 || selected.is_empty() {
        return;
    }
    match action {
        AnnotationArrangeAction::BringToFront => {
            let mut rest = Vec::with_capacity(items.len());
            let mut moving = Vec::new();
            for item in items.drain(..) {
                if selected.contains(&item.id) {
                    moving.push(item);
                } else {
                    rest.push(item);
                }
            }
            rest.extend(moving);
            *items = rest;
        }
        AnnotationArrangeAction::SendToBack => {
            let mut moving = Vec::new();
            let mut rest = Vec::with_capacity(items.len());
            for item in items.drain(..) {
                if selected.contains(&item.id) {
                    moving.push(item);
                } else {
                    rest.push(item);
                }
            }
            moving.extend(rest);
            *items = moving;
        }
        AnnotationArrangeAction::BringForward => {
            for i in (0..items.len().saturating_sub(1)).rev() {
                if selected.contains(&items[i].id) && !selected.contains(&items[i + 1].id) {
                    items.swap(i, i + 1);
                }
            }
        }
        AnnotationArrangeAction::SendBackward => {
            for i in 1..items.len() {
                if selected.contains(&items[i].id) && !selected.contains(&items[i - 1].id) {
                    items.swap(i, i - 1);
                }
            }
        }
    }
}

fn describe_annotation_entry(
    short_id: String,
    item: &AnnotationItem,
) -> AnnotateSceneAnnotationEntry {
    let rect = rect_array(item.resize_bounds());
    let color = AnnotateAgentColor::describe(item.properties.stroke_color);
    let mut text = None;
    let mut value = None;
    let mut from = None;
    let mut to = None;

    let kind_name = match &item.kind {
        AnnotationKind::Rectangle => "box",
        AnnotationKind::FilledRectangle => "filledBox",
        AnnotationKind::Oval => "oval",
        AnnotationKind::Arrow(g) => {
            from = Some(point_array(g.start));
            to = Some(point_array(g.end));
            "arrow"
        }
        AnnotationKind::Line { start, end } => {
            from = Some(point_array(*start));
            to = Some(point_array(*end));
            "line"
        }
        AnnotationKind::Text(t) => {
            text = Some(t.clone());
            if let Some(tp) = item.properties.callout_tail_target
                && item.properties.text_style == TextStyle::Callout
            {
                to = Some(point_array(tp));
            }
            match item.properties.text_style {
                TextStyle::Plain => "text",
                TextStyle::Label => "label",
                TextStyle::Callout => "callout",
            }
        }
        AnnotationKind::Highlight(_) => "highlight",
        AnnotationKind::Blur(bt) => bt.raw_value(),
        AnnotationKind::Counter(v) => {
            value = Some(*v);
            if let Some(tp) = item.properties.counter_arrow_target {
                to = Some(point_array(tp));
            }
            "counter"
        }
        AnnotationKind::Watermark(w) => {
            text = Some(w.clone());
            "watermark"
        }
        AnnotationKind::Spotlight => "spotlight",
        AnnotationKind::Path(_) => "pencil",
        AnnotationKind::EmbeddedImage(_) => "image",
        AnnotationKind::Measurement(_) => "measurement",
        AnnotationKind::Magnifier(_) => "magnifier",
        AnnotationKind::Translation(tr) => {
            text = Some(tr.translated_text.clone());
            "translation"
        }
        AnnotationKind::Stamp(_) => "stamp",
    };

    AnnotateSceneAnnotationEntry {
        id: short_id,
        kind: kind_name.to_string(),
        rect,
        color,
        text,
        value,
        from,
        to,
    }
}

fn describe_canvas(effects: &CanvasEffects) -> AnnotateSceneCanvas {
    let background = match &effects.background {
        BackgroundStyle::None => "none".to_string(),
        BackgroundStyle::Gradient(p) => p.raw_value().to_string(),
        BackgroundStyle::Wallpaper(path) => path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("wallpaper")
            .to_string(),
        BackgroundStyle::Blurred(_) => "blurred".to_string(),
        BackgroundStyle::SolidColor(c) => AnnotateAgentColor::describe(*c),
    };
    AnnotateSceneCanvas {
        background,
        blurred: effects.is_blurred_background_active(),
        padding: round1(effects.padding),
        shadow: round1(effects.shadow * 10.0) / 10.0,
        corner_radius: round1(effects.corner_radius),
        aspect_ratio: effects.aspect_ratio.raw_value().to_string(),
        alignment: effects.alignment.raw_value().to_string(),
    }
}
