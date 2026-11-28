use serde::{Deserialize, Serialize};
use snapshotty_config::AnnotationToolType;
pub use snapshotty_config::{MagnifierShape, MagnifierStyle};
use snapshotty_core::{Color, Point, Rect, Size};
pub use snapshotty_measure::{MeasureAxis, MeasureFormatter, MeasureUnit};
use std::io::Cursor;
use uuid::Uuid;

// =============================================================================
// Tool Helpers
// =============================================================================

pub const DRAWABLE_TOOLS: [AnnotationToolType; 16] = AnnotationToolType::INLINE_ANNOTATE_TOOLS;

pub fn tool_supports_quick_properties_bar(tool: AnnotationToolType) -> bool {
    !matches!(
        tool,
        AnnotationToolType::Selection
            | AnnotationToolType::Crop
            | AnnotationToolType::CutOut
            | AnnotationToolType::Mockup
    )
}

pub fn tool_supports_quick_stroke_color(tool: AnnotationToolType) -> bool {
    matches!(
        tool,
        AnnotationToolType::Rectangle
            | AnnotationToolType::FilledRectangle
            | AnnotationToolType::Oval
            | AnnotationToolType::Arrow
            | AnnotationToolType::Line
            | AnnotationToolType::Text
            | AnnotationToolType::Highlighter
            | AnnotationToolType::Pencil
            | AnnotationToolType::Spotlight
            | AnnotationToolType::Counter
            | AnnotationToolType::Watermark
            | AnnotationToolType::Measure
            | AnnotationToolType::Magnifier
    )
}

pub fn tool_supports_quick_fill_color(tool: AnnotationToolType) -> bool {
    matches!(
        tool,
        AnnotationToolType::FilledRectangle | AnnotationToolType::Text
    )
}

pub fn tool_supports_quick_stroke_width(tool: AnnotationToolType) -> bool {
    matches!(
        tool,
        AnnotationToolType::Rectangle
            | AnnotationToolType::FilledRectangle
            | AnnotationToolType::Oval
            | AnnotationToolType::Arrow
            | AnnotationToolType::Line
            | AnnotationToolType::Highlighter
            | AnnotationToolType::Pencil
            | AnnotationToolType::Blur
            | AnnotationToolType::Spotlight
            | AnnotationToolType::Counter
            | AnnotationToolType::Magnifier
    )
}

pub fn tool_requires_drag_to_create(tool: AnnotationToolType) -> bool {
    !matches!(
        tool,
        AnnotationToolType::Selection
            | AnnotationToolType::Text
            | AnnotationToolType::Counter
            | AnnotationToolType::Watermark
            | AnnotationToolType::Measure
            | AnnotationToolType::Magnifier
            | AnnotationToolType::Stamp
    )
}

// =============================================================================
// Line / Arrow / Blur / Watermark / Text Enums
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum LineDashStyle {
    #[default]
    Solid,
    Dashed,
    Dotted,
}

impl LineDashStyle {
    pub const ALL: [Self; 3] = [Self::Solid, Self::Dashed, Self::Dotted];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Solid => "solid",
            Self::Dashed => "dashed",
            Self::Dotted => "dotted",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "solid" => Some(Self::Solid),
            "dashed" => Some(Self::Dashed),
            "dotted" => Some(Self::Dotted),
            _ => None,
        }
    }

    pub fn dash_lengths(self, stroke_width: f64) -> Vec<f64> {
        let width = stroke_width.max(1.0);
        match self {
            Self::Solid => Vec::new(),
            Self::Dashed => vec![width * 3.0, width * 2.0],
            Self::Dotted => vec![0.0, width * 2.0],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ArrowStyle {
    #[default]
    Straight,
    CurvedRight,
    CurvedLeft,
}

impl ArrowStyle {
    pub const ALL: [Self; 3] = [Self::Straight, Self::CurvedRight, Self::CurvedLeft];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Straight => "straight",
            Self::CurvedRight => "curvedRight",
            Self::CurvedLeft => "curvedLeft",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "straight" => Some(Self::Straight),
            "curvedRight" | "curve" | "elbow" => Some(Self::CurvedRight),
            "curvedLeft" => Some(Self::CurvedLeft),
            _ => None,
        }
    }

    pub fn supports_bend_direction(self) -> bool {
        matches!(self, Self::CurvedRight | Self::CurvedLeft)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ArrowBendDirection {
    #[default]
    Primary,
    Alternate,
}

impl ArrowBendDirection {
    pub fn toggled(self) -> Self {
        match self {
            Self::Primary => Self::Alternate,
            Self::Alternate => Self::Primary,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ArrowType {
    Classic,
    #[default]
    Tapered,
    Outlined,
}

impl ArrowType {
    pub const ALL: [Self; 3] = [Self::Classic, Self::Tapered, Self::Outlined];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Tapered => "tapered",
            Self::Outlined => "outlined",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "classic" => Some(Self::Classic),
            "tapered" => Some(Self::Tapered),
            "outlined" => Some(Self::Outlined),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ArrowEndpointStyle {
    #[default]
    None,
    Arrow,
    FilledArrow,
    #[serde(alias = "circle")]
    Dot,
    Bar,
}

impl ArrowEndpointStyle {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Arrow,
        Self::FilledArrow,
        Self::Dot,
        Self::Bar,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Arrow => "arrow",
            Self::FilledArrow => "filledArrow",
            Self::Dot => "dot",
            Self::Bar => "bar",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "none" => Some(Self::None),
            "arrow" => Some(Self::Arrow),
            "filledArrow" => Some(Self::FilledArrow),
            "dot" | "circle" => Some(Self::Dot),
            "bar" => Some(Self::Bar),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum BlurType {
    #[default]
    Pixelated,
    Gaussian,
    Hexagonal,
    Crystallized,
    Pointillism,
    Halftone,
    Tape,
    Washi,
}

impl BlurType {
    pub const ALL: [Self; 8] = [
        Self::Pixelated,
        Self::Gaussian,
        Self::Hexagonal,
        Self::Crystallized,
        Self::Pointillism,
        Self::Halftone,
        Self::Tape,
        Self::Washi,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Pixelated => "pixelated",
            Self::Gaussian => "gaussian",
            Self::Hexagonal => "hexagonal",
            Self::Crystallized => "crystallized",
            Self::Pointillism => "pointillism",
            Self::Halftone => "halftone",
            Self::Tape => "tape",
            Self::Washi => "washi",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.raw_value() == raw.trim())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum WatermarkStyle {
    #[default]
    Single,
    Diagonal,
    Tiled,
}

impl WatermarkStyle {
    pub const ALL: [Self; 3] = [Self::Single, Self::Diagonal, Self::Tiled];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Diagonal => "diagonal",
            Self::Tiled => "tiled",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.raw_value() == raw.trim())
    }

    pub fn default_rotation_degrees(self) -> f64 {
        match self {
            Self::Single => 0.0,
            Self::Diagonal | Self::Tiled => -24.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TextStyle {
    #[default]
    Plain,
    Label,
    Callout,
}

impl TextStyle {
    pub const ALL: [Self; 3] = [Self::Plain, Self::Label, Self::Callout];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Label => "label",
            Self::Callout => "callout",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.raw_value() == raw.trim())
    }
}

// =============================================================================
// Arrow Geometry
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaperedArrowMetrics {
    pub shaft_base_width: f64,
    pub shaft_neck_width: f64,
    pub head_width: f64,
    pub head_length: f64,
    pub outline_width: f64,
    pub sweep_back: f64,
}

impl TaperedArrowMetrics {
    pub fn max_half_width(&self) -> f64 {
        self.shaft_base_width.max(self.head_width) * 0.5
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArrowGeometry {
    pub start: Point,
    pub end: Point,
    pub style: ArrowStyle,
    pub control_point: Option<Point>,
    pub arrow_type: ArrowType,
    pub start_head: ArrowEndpointStyle,
    pub end_head: ArrowEndpointStyle,
}

impl ArrowGeometry {
    pub fn new(
        start: Point,
        end: Point,
        style: ArrowStyle,
        control_point: Option<Point>,
        arrow_type: ArrowType,
        start_head: ArrowEndpointStyle,
        end_head: ArrowEndpointStyle,
    ) -> Self {
        let dir = if style == ArrowStyle::CurvedLeft {
            ArrowBendDirection::Primary
        } else {
            ArrowBendDirection::Alternate
        };
        let normalized_cp = Self::normalized_control_point(start, end, style, dir, control_point);
        Self {
            start,
            end,
            style,
            control_point: normalized_cp,
            arrow_type,
            start_head,
            end_head,
        }
    }

    pub fn tapered_metrics(stroke_width: f64, chord_length: f64) -> TaperedArrowMetrics {
        let safe_stroke = stroke_width.max(1.0);
        let scale = (chord_length / 180.0).clamp(0.75, 1.08);
        let shaft_neck = (2.6 + safe_stroke * 1.75) * scale;
        let shaft_base = shaft_neck * 0.5;
        let head_width = (shaft_neck * 2.0).max(shaft_neck + 5.5 * scale);
        let ideal_head_length = (9.0 + safe_stroke * 2.2) * scale;
        let head_length = ideal_head_length
            .max(shaft_neck * 1.1)
            .min(chord_length * 0.32);
        let outline_width = (1.1 + safe_stroke * 0.32).max(1.5);
        let sweep_back = head_length * 0.10;
        TaperedArrowMetrics {
            shaft_base_width: shaft_base,
            shaft_neck_width: shaft_neck,
            head_width,
            head_length,
            outline_width,
            sweep_back,
        }
    }

    pub fn resolved_control_point(&self) -> Option<Point> {
        let dir = if self.style == ArrowStyle::CurvedLeft {
            ArrowBendDirection::Primary
        } else {
            ArrowBendDirection::Alternate
        };
        Self::normalized_control_point(self.start, self.end, self.style, dir, self.control_point)
    }

    pub fn is_renderable(&self) -> bool {
        let pts = self.sampled_points(16);
        let Some(first) = pts.first() else {
            return false;
        };
        pts.iter().skip(1).any(|p| p != first)
    }

    pub fn sampled_points(&self, curve_segments: usize) -> Vec<Point> {
        let mut raw = Vec::new();
        match self.style {
            ArrowStyle::Straight => {
                raw.push(self.start);
                raw.push(self.end);
            }
            ArrowStyle::CurvedRight | ArrowStyle::CurvedLeft => {
                if let Some(cp) = self.resolved_control_point() {
                    let segs = curve_segments.max(2);
                    raw.reserve(segs + 1);
                    for i in 0..=segs {
                        let t = i as f64 / segs as f64;
                        let omt = 1.0 - t;
                        raw.push(Point::new(
                            omt * omt * self.start.x + 2.0 * omt * t * cp.x + t * t * self.end.x,
                            omt * omt * self.start.y + 2.0 * omt * t * cp.y + t * t * self.end.y,
                        ));
                    }
                } else {
                    raw.push(self.start);
                    raw.push(self.end);
                }
            }
        }
        let mut out = Vec::with_capacity(raw.len());
        for p in raw {
            if out.last() != Some(&p) {
                out.push(p);
            }
        }
        out
    }

    pub fn tangent_angle_at_end(&self) -> f64 {
        if self.style != ArrowStyle::Straight
            && let Some(cp) = self.resolved_control_point()
            && cp != self.end
        {
            return (self.end.y - cp.y).atan2(self.end.x - cp.x);
        }
        (self.end.y - self.start.y).atan2(self.end.x - self.start.x)
    }

    pub fn tangent_angle_at_start(&self) -> f64 {
        if self.style != ArrowStyle::Straight
            && let Some(cp) = self.resolved_control_point()
            && cp != self.start
        {
            return (self.start.y - cp.y).atan2(self.start.x - cp.x);
        }
        (self.start.y - self.end.y).atan2(self.start.x - self.end.x)
    }

    pub fn bounds(&self) -> Rect {
        let pts = self.sampled_points(16);
        let Some(first) = pts.first() else {
            return Rect::new(self.start.x, self.start.y, 1.0, 1.0);
        };
        let mut min_x = first.x;
        let mut max_x = first.x;
        let mut min_y = first.y;
        let mut max_y = first.y;
        for p in pts.iter().skip(1) {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_y = min_y.min(p.y);
            max_y = max_y.max(p.y);
        }
        let mut rect = Rect::new(min_x, min_y, max_x - min_x, max_y - min_y).standardized();
        if rect.width < 1.0 {
            rect.x -= (1.0 - rect.width) * 0.5;
            rect.width = 1.0;
        }
        if rect.height < 1.0 {
            rect.y -= (1.0 - rect.height) * 0.5;
            rect.height = 1.0;
        }
        rect
    }

    pub fn translated_by(&self, dx: f64, dy: f64) -> Self {
        Self::new(
            self.start.offset(dx, dy),
            self.end.offset(dx, dy),
            self.style,
            self.resolved_control_point().map(|p| p.offset(dx, dy)),
            self.arrow_type,
            self.start_head,
            self.end_head,
        )
    }

    pub fn remapped(&self, old_bounds: Rect, new_bounds: Rect) -> Self {
        Self::new(
            remap_point(self.start, old_bounds, new_bounds),
            remap_point(self.end, old_bounds, new_bounds),
            self.style,
            self.resolved_control_point()
                .map(|p| remap_point(p, old_bounds, new_bounds)),
            self.arrow_type,
            self.start_head,
            self.end_head,
        )
    }

    pub fn with_endpoints(&self, new_start: Point, new_end: Point) -> Self {
        let new_cp = if self.style == ArrowStyle::Straight {
            None
        } else {
            self.resolved_control_point().map(|cp| {
                Self::control_point_preserving_relative_shape(
                    cp, self.start, self.end, new_start, new_end,
                )
            })
        };
        Self::new(
            new_start,
            new_end,
            self.style,
            new_cp,
            self.arrow_type,
            self.start_head,
            self.end_head,
        )
    }

    pub fn with_control_point(&self, new_cp: Point) -> Self {
        if self.style == ArrowStyle::Straight {
            return self.clone();
        }
        let chord = self.start.distance_to(self.end);
        let updated_style = if chord <= 1e-4 {
            self.style
        } else {
            let ux = (self.end.x - self.start.x) / chord;
            let uy = (self.end.y - self.start.y) / chord;
            let nx = -uy;
            let ny = ux;
            let mid_x = (self.start.x + self.end.x) * 0.5;
            let mid_y = (self.start.y + self.end.y) * 0.5;
            let signed_offset = (new_cp.x - mid_x) * nx + (new_cp.y - mid_y) * ny;
            if signed_offset.abs() <= 1e-4 {
                self.style
            } else if signed_offset > 0.0 {
                ArrowStyle::CurvedLeft
            } else {
                ArrowStyle::CurvedRight
            }
        };
        Self::new(
            self.start,
            self.end,
            updated_style,
            Some(new_cp),
            self.arrow_type,
            self.start_head,
            self.end_head,
        )
    }

    pub fn with_style(&self, new_style: ArrowStyle) -> Self {
        if new_style == self.style {
            return self.clone();
        }
        let new_cp = if new_style == ArrowStyle::Straight {
            None
        } else if self.style == ArrowStyle::Straight {
            let dir = if new_style == ArrowStyle::CurvedLeft {
                ArrowBendDirection::Primary
            } else {
                ArrowBendDirection::Alternate
            };
            Some(Self::default_curve_control_point(self.start, self.end, dir))
        } else {
            self.resolved_control_point()
                .map(|cp| Self::mirrored_control_point(cp, self.start, self.end))
        };
        Self::new(
            self.start,
            self.end,
            new_style,
            new_cp,
            self.arrow_type,
            self.start_head,
            self.end_head,
        )
    }

    fn normalized_control_point(
        start: Point,
        end: Point,
        style: ArrowStyle,
        bend_direction: ArrowBendDirection,
        current: Option<Point>,
    ) -> Option<Point> {
        match style {
            ArrowStyle::Straight => None,
            ArrowStyle::CurvedRight | ArrowStyle::CurvedLeft => {
                Some(current.unwrap_or_else(|| {
                    Self::default_curve_control_point(start, end, bend_direction)
                }))
            }
        }
    }

    fn default_curve_control_point(
        start: Point,
        end: Point,
        bend_direction: ArrowBendDirection,
    ) -> Point {
        let mid_x = (start.x + end.x) * 0.5;
        let mid_y = (start.y + end.y) * 0.5;
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let len = (dx * dx + dy * dy).sqrt().max(1.0);
        let nx = -dy / len;
        let ny = dx / len;
        let mag = (len * 0.22).clamp(18.0, 72.0);
        let offset = if bend_direction == ArrowBendDirection::Primary {
            mag
        } else {
            -mag
        };
        Point::new(mid_x + nx * offset, mid_y + ny * offset)
    }

    fn control_point_preserving_relative_shape(
        cp: Point,
        old_start: Point,
        old_end: Point,
        new_start: Point,
        new_end: Point,
    ) -> Point {
        let old_dx = old_end.x - old_start.x;
        let old_dy = old_end.y - old_start.y;
        let old_len = (old_dx * old_dx + old_dy * old_dy).sqrt();
        if old_len <= 1e-4 {
            return cp;
        }
        let ux = old_dx / old_len;
        let uy = old_dy / old_len;
        let nx = -uy;
        let ny = ux;
        let cx = cp.x - old_start.x;
        let cy = cp.y - old_start.y;
        let long_prog = (cx * ux + cy * uy) / old_len;
        let norm_off = (cx * nx + cy * ny) / old_len;

        let new_dx = new_end.x - new_start.x;
        let new_dy = new_end.y - new_start.y;
        let new_len = (new_dx * new_dx + new_dy * new_dy).sqrt();
        if new_len <= 1e-4 {
            return cp;
        }
        let nux = new_dx / new_len;
        let nuy = new_dy / new_len;
        let nnx = -nuy;
        let nny = nux;
        Point::new(
            new_start.x + nux * (long_prog * new_len) + nnx * (norm_off * new_len),
            new_start.y + nuy * (long_prog * new_len) + nny * (norm_off * new_len),
        )
    }

    fn mirrored_control_point(cp: Point, start: Point, end: Point) -> Point {
        let dx = end.x - start.x;
        let dy = end.y - start.y;
        let len_sq = dx * dx + dy * dy;
        if len_sq <= 1e-4 {
            return cp;
        }
        let prog = ((cp.x - start.x) * dx + (cp.y - start.y) * dy) / len_sq;
        let px = start.x + prog * dx;
        let py = start.y + prog * dy;
        Point::new(px * 2.0 - cp.x, py * 2.0 - cp.y)
    }

    /// Computes left/right shaft boundary samples + head triangle vertices for tapered/outlined rendering.
    pub fn tapered_polygon(&self, stroke_width: f64) -> Option<TaperedPolygon> {
        let dx = self.end.x - self.start.x;
        let dy = self.end.y - self.start.y;
        let chord_len = (dx * dx + dy * dy).sqrt();
        if chord_len <= 1.0 {
            return None;
        }
        let metrics = Self::tapered_metrics(stroke_width, chord_len);
        let w_start = metrics.shaft_base_width;
        let w_end = metrics.shaft_neck_width;
        let w_head = metrics.head_width;
        let resolved_head_len = metrics.head_length;

        let steps = 48usize;
        let mut points = Vec::with_capacity(steps + 1);
        let mut tangents = Vec::with_capacity(steps + 1);
        let cp = self.resolved_control_point();

        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let (p, tx, ty) = if self.style != ArrowStyle::Straight
                && let Some(c) = cp
            {
                let omt = 1.0 - t;
                let px = omt * omt * self.start.x + 2.0 * omt * t * c.x + t * t * self.end.x;
                let py = omt * omt * self.start.y + 2.0 * omt * t * c.y + t * t * self.end.y;
                let tx = 2.0 * omt * (c.x - self.start.x) + 2.0 * t * (self.end.x - c.x);
                let ty = 2.0 * omt * (c.y - self.start.y) + 2.0 * t * (self.end.y - c.y);
                (Point::new(px, py), tx, ty)
            } else {
                (
                    Point::new(self.start.x + t * dx, self.start.y + t * dy),
                    dx,
                    dy,
                )
            };
            points.push(p);
            let tlen = (tx * tx + ty * ty).sqrt();
            if tlen > 1e-4 {
                tangents.push(Point::new(tx / tlen, ty / tlen));
            } else if let Some(last) = tangents.last() {
                tangents.push(*last);
            } else {
                tangents.push(Point::new(dx / chord_len, dy / chord_len));
            }
        }

        let mut neck_index = steps;
        let mut accum = 0.0;
        for i in (1..=steps).rev() {
            accum += points[i].distance_to(points[i - 1]);
            if accum >= resolved_head_len {
                neck_index = (i - 1).max(1);
                break;
            }
        }
        neck_index = neck_index.max(1);

        let neck_pt = points[neck_index];
        let neck_tan = tangents[neck_index];
        let neck_norm = Point::new(-neck_tan.y, neck_tan.x);
        let base_center = Point::new(
            neck_pt.x - neck_tan.x * metrics.sweep_back,
            neck_pt.y - neck_tan.y * metrics.sweep_back,
        );
        let head_left = Point::new(
            base_center.x + neck_norm.x * (w_head * 0.5),
            base_center.y + neck_norm.y * (w_head * 0.5),
        );
        let head_right = Point::new(
            base_center.x - neck_norm.x * (w_head * 0.5),
            base_center.y - neck_norm.y * (w_head * 0.5),
        );

        let mut left_shaft = Vec::with_capacity(neck_index + 1);
        let mut right_shaft = Vec::with_capacity(neck_index + 1);
        for i in 0..=neck_index {
            let progress = i as f64 / neck_index as f64;
            let eased = progress * progress * (3.0 - 2.0 * progress);
            let half_w = (w_start + (w_end - w_start) * eased) * 0.5;
            let p = points[i];
            let norm = Point::new(-tangents[i].y, tangents[i].x);
            left_shaft.push(Point::new(p.x + norm.x * half_w, p.y + norm.y * half_w));
            right_shaft.push(Point::new(p.x - norm.x * half_w, p.y - norm.y * half_w));
        }

        let tail_norm = Point::new(-tangents[0].y, tangents[0].x);
        let tail_start_angle = tail_norm.y.atan2(tail_norm.x);

        Some(TaperedPolygon {
            tip: self.end,
            start: self.start,
            tail_radius: w_start * 0.5,
            tail_start_angle,
            head_left,
            head_right,
            left_shaft,
            right_shaft,
            metrics,
        })
    }
}

#[derive(Debug, Clone)]
pub struct TaperedPolygon {
    pub tip: Point,
    pub start: Point,
    pub tail_radius: f64,
    pub tail_start_angle: f64,
    pub head_left: Point,
    pub head_right: Point,
    pub left_shaft: Vec<Point>,
    pub right_shaft: Vec<Point>,
    pub metrics: TaperedArrowMetrics,
}

// =============================================================================
// Text Bubble Geometry (top-left origin, y-down)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailSide {
    MinX,
    MaxX,
    MinY,
    MaxY,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TailGeometry {
    pub side: TailSide,
    pub target: Point,
    pub entry: Point,
    pub exit: Point,
    pub tangent: Point,
    pub root_half_width: f64,
}

pub struct TextBubbleGeometry;

impl TextBubbleGeometry {
    pub fn content_insets(style: TextStyle, font_size: f64) -> Size {
        if style == TextStyle::Plain {
            return Size::new(4.0, 4.0);
        }
        Size::new(
            (font_size * 0.55).clamp(9.0, 18.0),
            (font_size * 0.32).clamp(5.0, 10.0),
        )
    }

    pub fn corner_radius(bounds: Rect, font_size: f64) -> f64 {
        (font_size * 0.16)
            .max(4.0)
            .min(bounds.width.min(bounds.height) * 0.12)
    }

    /// Default tail target sits below-right of the bubble (top-left origin: max_y + offset).
    pub fn default_tail_target(bounds: Rect, _font_size: f64) -> Point {
        Point::new(
            bounds.min_x() + bounds.width * 0.795,
            bounds.max_y() + bounds.height * 0.35,
        )
    }

    pub fn is_default_tail(target: Point, bounds: Rect, font_size: f64) -> bool {
        let expected = Self::default_tail_target(bounds, font_size);
        target.distance_to(expected) < 1.0
    }

    pub fn resolved_tail_target(rect: Rect, requested: Point, font_size: f64) -> Point {
        if requested.x.is_finite() && requested.y.is_finite() {
            requested
        } else {
            Self::default_tail_target(rect, font_size)
        }
    }

    pub fn tail_geometry(
        rect: Rect,
        requested_target: Point,
        font_size: f64,
    ) -> Option<TailGeometry> {
        let rect = rect.standardized();
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }
        let target = Self::resolved_tail_target(rect, requested_target, font_size);
        if rect.contains_point(target) {
            return None;
        }
        let side = Self::attachment_side(target, rect);
        let base_half_width = (font_size * 0.44)
            .max(5.0)
            .min(rect.width.min(rect.height) * 0.2);
        let anchor = Self::attachment_point(target, side, rect, base_half_width);
        let tangent = Self::tangent_for_side(side);
        let distance = target.distance_to(anchor);
        if distance <= 1.0 {
            return None;
        }
        let short_tail_limit = (font_size * 1.25).max(rect.width.min(rect.height) * 0.55);
        let root_half_width = base_half_width
            * if distance > short_tail_limit {
                1.1
            } else {
                1.0
            };
        Some(TailGeometry {
            side,
            target,
            entry: Point::new(
                anchor.x - tangent.x * root_half_width,
                anchor.y - tangent.y * root_half_width,
            ),
            exit: Point::new(
                anchor.x + tangent.x * root_half_width,
                anchor.y + tangent.y * root_half_width,
            ),
            tangent,
            root_half_width,
        })
    }

    pub fn tail_bounding_box(rect: Rect, requested_target: Point, font_size: f64) -> Option<Rect> {
        let tail = Self::tail_geometry(rect, requested_target, font_size)?;
        let r1 = Rect::from_points(tail.entry, tail.target);
        let r2 = Rect::from_points(tail.exit, tail.target);
        Some(r1.union(r2))
    }

    fn attachment_side(target: Point, rect: Rect) -> TailSide {
        let c = rect.center();
        let nx = (target.x - c.x) / (rect.width * 0.5).max(1.0);
        let ny = (target.y - c.y) / (rect.height * 0.5).max(1.0);
        if nx.abs() > ny.abs() {
            if nx < 0.0 {
                TailSide::MinX
            } else {
                TailSide::MaxX
            }
        } else if ny < 0.0 {
            TailSide::MinY
        } else {
            TailSide::MaxY
        }
    }

    fn attachment_point(target: Point, side: TailSide, rect: Rect, base_half_width: f64) -> Point {
        let inset = (base_half_width + 2.0)
            .max(Self::corner_radius(rect, base_half_width * 2.0))
            .min(rect.width.min(rect.height) * 0.42);
        match side {
            TailSide::MinX => Point::new(
                rect.min_x(),
                target.y.clamp(rect.min_y() + inset, rect.max_y() - inset),
            ),
            TailSide::MaxX => Point::new(
                rect.max_x(),
                target.y.clamp(rect.min_y() + inset, rect.max_y() - inset),
            ),
            TailSide::MinY => Point::new(
                target.x.clamp(rect.min_x() + inset, rect.max_x() - inset),
                rect.min_y(),
            ),
            TailSide::MaxY => Point::new(
                target.x.clamp(rect.min_x() + inset, rect.max_x() - inset),
                rect.max_y(),
            ),
        }
    }

    /// Clockwise tangent around rect in top-left (y-down) space:
    /// top (`MinY`) goes left->right `(+1, 0)`
    /// right (`MaxX`) goes top->bottom `(0, +1)`
    /// bottom (`MaxY`) goes right->left `(-1, 0)`
    /// left (`MinX`) goes bottom->top `(0, -1)`
    fn tangent_for_side(side: TailSide) -> Point {
        match side {
            TailSide::MinY => Point::new(1.0, 0.0),
            TailSide::MaxX => Point::new(0.0, 1.0),
            TailSide::MaxY => Point::new(-1.0, 0.0),
            TailSide::MinX => Point::new(0.0, -1.0),
        }
    }
}

// =============================================================================
// Magnifier Geometry
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MagnifierGeometry {
    pub bounds: Rect,
    pub source_center: Point,
    pub zoom: f64,
    pub shape: MagnifierShape,
    pub shows_connector: bool,
    pub shows_shadow: bool,
}

impl MagnifierGeometry {
    pub const MIN_ZOOM: f64 = 1.5;
    pub const MAX_ZOOM: f64 = 8.0;
    pub const DEFAULT_ZOOM: f64 = 2.0;
    pub const ZOOM_PRESETS: [f64; 6] = [1.5, 2.0, 3.0, 4.0, 6.0, 8.0];
    pub const CALLOUT_GAP: f64 = 24.0;
    pub const MIN_CREATED_LENS_SIDE: f64 = 72.0;

    pub fn new(
        bounds: Rect,
        source_center: Point,
        zoom: f64,
        shape: MagnifierShape,
        shows_connector: bool,
        shows_shadow: bool,
    ) -> Self {
        Self {
            bounds: bounds.standardized(),
            source_center,
            zoom: Self::clamped_zoom(zoom),
            shape,
            shows_connector,
            shows_shadow,
        }
    }

    pub fn from_style(bounds: Rect, source_center: Point, style: &MagnifierStyle) -> Self {
        Self::new(
            bounds,
            source_center,
            style.zoom,
            style.shape,
            style.shows_connector,
            style.shows_shadow,
        )
    }

    pub fn style(&self) -> MagnifierStyle {
        MagnifierStyle {
            zoom: self.zoom,
            shape: self.shape,
            shows_connector: self.shows_connector,
            shows_shadow: self.shows_shadow,
        }
    }

    pub fn clamped_zoom(zoom: f64) -> f64 {
        if !zoom.is_finite() {
            return Self::DEFAULT_ZOOM;
        }
        zoom.clamp(Self::MIN_ZOOM, Self::MAX_ZOOM)
    }

    pub fn stepped_zoom(zoom: f64, up: bool) -> f64 {
        let current = Self::clamped_zoom(zoom);
        if up {
            Self::ZOOM_PRESETS
                .into_iter()
                .find(|&p| p > current + 0.001)
                .unwrap_or(Self::MAX_ZOOM)
        } else {
            Self::ZOOM_PRESETS
                .into_iter()
                .rev()
                .find(|&p| p < current - 0.001)
                .unwrap_or(Self::MIN_ZOOM)
        }
    }

    pub fn source_rect_for_lens(&self, lens_bounds: Rect) -> Rect {
        let lens = lens_bounds.standardized();
        let w = lens.width / self.zoom;
        let h = lens.height / self.zoom;
        Rect::new(
            self.source_center.x - w * 0.5,
            self.source_center.y - h * 0.5,
            w,
            h,
        )
    }

    pub fn corner_radius_for_lens(lens_bounds: Rect) -> f64 {
        lens_bounds.width.min(lens_bounds.height) * 0.18
    }

    pub fn default_lens_size(canvas_bounds: Rect) -> Size {
        let short_side = canvas_bounds.width.min(canvas_bounds.height);
        let side = (short_side * 0.28).clamp(72.0, 220.0);
        Size::new(side, side)
    }

    pub fn lens_bounds_centered(center: Point, size: Size, canvas: Rect) -> Rect {
        let mut rect = Rect::new(
            center.x - size.width * 0.5,
            center.y - size.height * 0.5,
            size.width,
            size.height,
        );
        let canvas = canvas.standardized();
        if canvas.size().is_empty() {
            return rect;
        }
        if rect.width <= canvas.width {
            rect.x = rect
                .min_x()
                .clamp(canvas.min_x(), canvas.max_x() - rect.width);
        }
        if rect.height <= canvas.height {
            rect.y = rect
                .min_y()
                .clamp(canvas.min_y(), canvas.max_y() - rect.height);
        }
        rect
    }

    pub fn creation(
        start: Point,
        end: Point,
        is_drag: bool,
        style: &MagnifierStyle,
        canvas_bounds: Rect,
    ) -> (Rect, Self) {
        let canvas = canvas_bounds.standardized();
        if !is_drag {
            let lens = Self::lens_bounds_centered(start, Self::default_lens_size(canvas), canvas);
            return (lens, Self::from_style(lens, start, style));
        }

        let mut region = Rect::new(
            start.x.min(end.x),
            start.y.min(end.y),
            (end.x - start.x).abs().max(4.0),
            (end.y - start.y).abs().max(4.0),
        );
        if style.shape == MagnifierShape::Circle {
            let side = region.width.max(region.height);
            let c = region.center();
            region = Rect::new(c.x - side * 0.5, c.y - side * 0.5, side, side);
        }

        let region_long = region.width.max(region.height);
        let canvas_short = if canvas.size().is_empty() {
            600.0
        } else {
            canvas.width.min(canvas.height)
        };
        let max_lens_side = Self::MIN_CREATED_LENS_SIDE.max(canvas_short * 0.6);
        let mut zoom = Self::clamped_zoom(style.zoom);
        if region_long * zoom > max_lens_side {
            zoom = Self::MIN_ZOOM.max(max_lens_side / region_long);
        } else if region_long * zoom < Self::MIN_CREATED_LENS_SIDE {
            zoom = Self::MAX_ZOOM.min(Self::MIN_CREATED_LENS_SIDE / region_long);
        }

        let mut lens_size = Size::new(region.width * zoom, region.height * zoom);
        let lens_long = lens_size.width.max(lens_size.height);
        if lens_long > max_lens_side {
            let s = max_lens_side / lens_long;
            lens_size = Size::new(lens_size.width * s, lens_size.height * s);
        }

        let lens = Self::callout_lens_bounds(lens_size, region, canvas);
        let geom = Self::new(
            lens,
            region.center(),
            zoom,
            style.shape,
            style.shows_connector,
            style.shows_shadow,
        );
        (lens, geom)
    }

    pub fn callout_lens_bounds(size: Size, region: Rect, canvas: Rect) -> Rect {
        let gap = Self::CALLOUT_GAP;
        let rc = region.center();
        let mut candidates = [
            (
                canvas.max_x() - region.max_x(),
                Rect::new(
                    region.max_x() + gap,
                    rc.y - size.height * 0.5,
                    size.width,
                    size.height,
                ),
            ),
            (
                region.min_x() - canvas.min_x(),
                Rect::new(
                    region.min_x() - gap - size.width,
                    rc.y - size.height * 0.5,
                    size.width,
                    size.height,
                ),
            ),
            (
                region.min_y() - canvas.min_y(),
                Rect::new(
                    rc.x - size.width * 0.5,
                    region.min_y() - gap - size.height,
                    size.width,
                    size.height,
                ),
            ),
            (
                canvas.max_y() - region.max_y(),
                Rect::new(
                    rc.x - size.width * 0.5,
                    region.max_y() + gap,
                    size.width,
                    size.height,
                ),
            ),
        ];
        if canvas.size().is_empty() {
            return candidates[0].1;
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (_, mut rect) in candidates {
            if rect.width <= canvas.width {
                rect.x = rect
                    .min_x()
                    .clamp(canvas.min_x(), canvas.max_x() - rect.width);
            }
            if rect.height <= canvas.height {
                rect.y = rect
                    .min_y()
                    .clamp(canvas.min_y(), canvas.max_y() - rect.height);
            }
            let fits_inside = rect.min_x() >= canvas.min_x() - 1e-6
                && rect.max_x() <= canvas.max_x() + 1e-6
                && rect.min_y() >= canvas.min_y() - 1e-6
                && rect.max_y() <= canvas.max_y() + 1e-6;
            if fits_inside && rect.intersection(region).is_none() {
                return rect;
            }
        }
        Self::lens_bounds_centered(rc, size, canvas)
    }

    pub fn translated(&self, dx: f64, dy: f64) -> Self {
        let mut copy = self.clone();
        copy.bounds.x += dx;
        copy.bounds.y += dy;
        copy.source_center = self.source_center.offset(dx, dy);
        copy
    }

    pub fn moving_source<F: Fn(Point) -> Point>(&self, f: F) -> Self {
        let mut copy = self.clone();
        copy.source_center = f(self.source_center);
        copy
    }

    /// Convex-hull outer tangent callout cone `[source_a, lens_a, lens_b, source_b]`.
    pub fn callout_cone(shape: MagnifierShape, source: Rect, lens: Rect) -> Option<[Point; 4]> {
        if source.width <= 0.0
            || source.height <= 0.0
            || lens.width <= 0.0
            || lens.height <= 0.0
            || lens.contains_point(source.center())
            || source.contains_point(lens.center())
        {
            return None;
        }

        let samples = 96usize;
        let mut pts = Vec::with_capacity(samples * 2);
        for (rect, is_lens) in [(source, false), (lens, true)] {
            let rc = rect.center();
            for i in 0..samples {
                let angle = (i as f64 / samples as f64) * std::f64::consts::TAU;
                let target = Point::new(rc.x + angle.cos(), rc.y + angle.sin());
                pts.push((Self::boundary_point(shape, rect, target), is_lens));
            }
        }

        let hull = Self::convex_hull(pts);
        if hull.len() < 4 {
            return None;
        }
        let mut bridges = Vec::new();
        for i in 0..hull.len() {
            let curr = hull[i];
            let next = hull[(i + 1) % hull.len()];
            if curr.1 != next.1 {
                bridges.push((curr.0, next.0, next.1));
            }
        }
        if bridges.len() != 2 {
            return None;
        }
        let to_lens = bridges.iter().find(|b| b.2)?;
        let to_source = bridges.iter().find(|b| !b.2)?;
        Some([to_lens.0, to_lens.1, to_source.0, to_source.1])
    }

    fn convex_hull(mut points: Vec<(Point, bool)>) -> Vec<(Point, bool)> {
        points.sort_by(|a, b| {
            a.0.x
                .total_cmp(&b.0.x)
                .then_with(|| a.0.y.total_cmp(&b.0.y))
        });
        if points.len() <= 2 {
            return points;
        }
        let cross = |o: Point, a: Point, b: Point| -> f64 {
            (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
        };
        let mut lower: Vec<(Point, bool)> = Vec::new();
        for item in &points {
            while lower.len() >= 2
                && cross(lower[lower.len() - 2].0, lower[lower.len() - 1].0, item.0) <= 0.0
            {
                lower.pop();
            }
            lower.push(*item);
        }
        let mut upper: Vec<(Point, bool)> = Vec::new();
        for item in points.iter().rev() {
            while upper.len() >= 2
                && cross(upper[upper.len() - 2].0, upper[upper.len() - 1].0, item.0) <= 0.0
            {
                upper.pop();
            }
            upper.push(*item);
        }
        lower.pop();
        upper.pop();
        lower.extend(upper);
        lower
    }

    pub fn boundary_point(shape: MagnifierShape, rect: Rect, target: Point) -> Point {
        let center = rect.center();
        let dx = target.x - center.x;
        let dy = target.y - center.y;
        let length = (dx * dx + dy * dy).sqrt();
        if length <= 0.0 || rect.width <= 0.0 || rect.height <= 0.0 {
            return center;
        }
        let ux = dx / length;
        let uy = dy / length;
        let a = rect.width * 0.5;
        let b = rect.height * 0.5;
        let distance = match shape {
            MagnifierShape::Circle => 1.0 / ((ux * ux) / (a * a) + (uy * uy) / (b * b)).sqrt(),
            MagnifierShape::RoundedRect => {
                let tx = if ux == 0.0 {
                    f64::INFINITY
                } else {
                    a / ux.abs()
                };
                let ty = if uy == 0.0 {
                    f64::INFINITY
                } else {
                    b / uy.abs()
                };
                let dist = tx.min(ty);
                let px = center.x + ux * dist;
                let py = center.y + uy * dist;
                let radius = Self::corner_radius_for_lens(rect).min(a.min(b));
                let inset_x = a - radius;
                let inset_y = b - radius;
                if radius > 0.0
                    && (px - center.x).abs() > inset_x
                    && (py - center.y).abs() > inset_y
                {
                    let cx = center.x + if px > center.x { inset_x } else { -inset_x };
                    let cy = center.y + if py > center.y { inset_y } else { -inset_y };
                    let clen = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
                    if clen > 0.0 {
                        return Point::new(
                            cx + (px - cx) / clen * radius,
                            cy + (py - cy) / clen * radius,
                        );
                    }
                }
                return Point::new(px, py);
            }
        };
        Point::new(center.x + ux * distance, center.y + uy * distance)
    }

    pub fn path_contains_point(shape: MagnifierShape, rect: Rect, point: Point) -> bool {
        let rect = rect.standardized();
        if !rect.contains_point(point) {
            return false;
        }
        match shape {
            MagnifierShape::Circle => point_in_ellipse(point, rect),
            MagnifierShape::RoundedRect => {
                let r = Self::corner_radius_for_lens(rect).min(rect.width.min(rect.height) * 0.5);
                point_in_rounded_rect(point, rect, r)
            }
        }
    }
}

// =============================================================================
// Measure Geometry
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MeasureKind {
    Span,
    Box,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureSegment {
    pub start: Point,
    pub end: Point,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasureGeometry {
    pub kind: MeasureKind,
    pub bounds: Rect,
    pub origin: Point,
    pub axis: MeasureAxis,
    pub pixel_scale: Size,
    pub unit: MeasureUnit,
}

impl MeasureGeometry {
    pub fn span(
        bounds: Rect,
        axis: MeasureAxis,
        origin: Point,
        pixel_scale: Size,
        unit: MeasureUnit,
    ) -> Self {
        Self {
            kind: MeasureKind::Span,
            bounds,
            origin,
            axis,
            pixel_scale,
            unit,
        }
    }

    pub fn r#box(bounds: Rect, pixel_scale: Size, unit: MeasureUnit) -> Self {
        Self {
            kind: MeasureKind::Box,
            bounds,
            origin: Point::ZERO,
            axis: MeasureAxis::Both,
            pixel_scale,
            unit,
        }
    }

    pub fn measures_width(&self) -> bool {
        self.kind == MeasureKind::Box || self.axis != MeasureAxis::Vertical
    }

    pub fn measures_height(&self) -> bool {
        self.kind == MeasureKind::Box || self.axis != MeasureAxis::Horizontal
    }

    pub fn segments(&self, bounds: Rect) -> Vec<MeasureSegment> {
        if self.kind != MeasureKind::Span {
            return Vec::new();
        }
        let mut segs = Vec::new();
        if self.measures_width() {
            segs.push(MeasureSegment {
                start: Point::new(bounds.min_x(), self.origin.y),
                end: Point::new(bounds.max_x(), self.origin.y),
            });
        }
        if self.measures_height() {
            segs.push(MeasureSegment {
                start: Point::new(self.origin.x, bounds.min_y()),
                end: Point::new(self.origin.x, bounds.max_y()),
            });
        }
        segs
    }

    pub fn pixel_size(&self, bounds: Rect) -> (Option<i32>, Option<i32>) {
        let sx = self.pixel_scale.width.max(0.01);
        let sy = self.pixel_scale.height.max(0.01);
        (
            self.measures_width()
                .then_some((bounds.width * sx).round() as i32),
            self.measures_height()
                .then_some((bounds.height * sy).round() as i32),
        )
    }

    pub fn label(&self, bounds: Rect) -> String {
        let (w, h) = self.pixel_size(bounds);
        let mut parts = Vec::new();
        if let Some(px) = w {
            parts.push(MeasureFormatter::value(
                px,
                self.pixel_scale.width,
                self.unit,
            ));
        }
        if let Some(px) = h {
            parts.push(MeasureFormatter::value(
                px,
                self.pixel_scale.height,
                self.unit,
            ));
        }
        format!("{} {}", parts.join(" × "), self.unit.suffix())
    }

    pub fn translated(&self, dx: f64, dy: f64) -> Self {
        let mut copy = self.clone();
        copy.bounds.x += dx;
        copy.bounds.y += dy;
        copy.origin = self.origin.offset(dx, dy);
        copy
    }

    pub fn rotated<F: Fn(Point) -> Point>(&self, rotate_point: F, new_bounds: Rect) -> Self {
        let mut copy = self.clone();
        copy.bounds = new_bounds;
        copy.origin = rotate_point(self.origin);
        copy.pixel_scale = Size::new(self.pixel_scale.height, self.pixel_scale.width);
        copy.axis = match self.axis {
            MeasureAxis::Horizontal => MeasureAxis::Vertical,
            MeasureAxis::Vertical => MeasureAxis::Horizontal,
            MeasureAxis::Both => MeasureAxis::Both,
        };
        copy
    }

    pub fn mirrored<F: Fn(Point) -> Point>(&self, flip_point: F, new_bounds: Rect) -> Self {
        let mut copy = self.clone();
        copy.bounds = new_bounds;
        copy.origin = flip_point(self.origin);
        copy
    }

    pub fn span_bounds(
        axis: MeasureAxis,
        origin: Point,
        min_x: f64,
        max_x: f64,
        min_y: f64,
        max_y: f64,
    ) -> Rect {
        let x0 = if axis == MeasureAxis::Vertical {
            origin.x
        } else {
            min_x
        };
        let x1 = if axis == MeasureAxis::Vertical {
            origin.x
        } else {
            max_x
        };
        let y0 = if axis == MeasureAxis::Horizontal {
            origin.y
        } else {
            min_y
        };
        let y1 = if axis == MeasureAxis::Horizontal {
            origin.y
        } else {
            max_y
        };
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// Label capsule rectangle in top-left image coordinates (below-right of span origin, or below box).
    pub fn label_rect(&self, bounds: Rect) -> Rect {
        const LABEL_FONT_SIZE: f64 = 12.0;
        const LABEL_GAP: f64 = 6.0;
        const PAD_X: f64 = 7.0;
        const PAD_Y: f64 = 3.0;
        let text = self.label(bounds);
        let text_w = (text.chars().count() as f64) * (LABEL_FONT_SIZE * 0.62);
        let cap_w = text_w.ceil() + PAD_X * 2.0;
        let cap_h = (LABEL_FONT_SIZE * 1.35).ceil() + PAD_Y * 2.0;

        let mut rect = match self.kind {
            MeasureKind::Span => Rect::new(
                self.origin.x + LABEL_GAP,
                self.origin.y + LABEL_GAP,
                cap_w,
                cap_h,
            ),
            MeasureKind::Box => Rect::new(
                bounds.center().x - cap_w * 0.5,
                bounds.max_y() + LABEL_GAP,
                cap_w,
                cap_h,
            ),
        };
        if rect.x < 0.0 {
            rect.x = 0.0;
        }
        if rect.y < 0.0 {
            rect.y = 0.0;
        }
        rect
    }
}

// =============================================================================
// Stamps & Stickers (14 badges + 13 round icons + emoji + PNG <=1024px)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StampStickerShape {
    Badge,
    Round,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StampSticker {
    // 14 text badges
    Approved,
    Rejected,
    Lgtm,
    Done,
    Todo,
    Wip,
    Blocked,
    Bug,
    Fixed,
    New,
    Beta,
    Hot,
    Note,
    Fyi,
    // 13 round vector icons
    ThumbsUp,
    Heart,
    Star,
    Check,
    Cross,
    Warning,
    Question,
    Idea,
    Pin,
    Smile,
    Eyes,
    Party,
    Fire,
}

impl StampSticker {
    pub const BADGES: [Self; 14] = [
        Self::Approved,
        Self::Rejected,
        Self::Lgtm,
        Self::Done,
        Self::Todo,
        Self::Wip,
        Self::Blocked,
        Self::Bug,
        Self::Fixed,
        Self::New,
        Self::Beta,
        Self::Hot,
        Self::Note,
        Self::Fyi,
    ];

    pub const ICONS: [Self; 13] = [
        Self::ThumbsUp,
        Self::Heart,
        Self::Star,
        Self::Check,
        Self::Cross,
        Self::Warning,
        Self::Question,
        Self::Idea,
        Self::Pin,
        Self::Smile,
        Self::Eyes,
        Self::Party,
        Self::Fire,
    ];

    pub const ALL: [Self; 27] = [
        Self::Approved,
        Self::Rejected,
        Self::Lgtm,
        Self::Done,
        Self::Todo,
        Self::Wip,
        Self::Blocked,
        Self::Bug,
        Self::Fixed,
        Self::New,
        Self::Beta,
        Self::Hot,
        Self::Note,
        Self::Fyi,
        Self::ThumbsUp,
        Self::Heart,
        Self::Star,
        Self::Check,
        Self::Cross,
        Self::Warning,
        Self::Question,
        Self::Idea,
        Self::Pin,
        Self::Smile,
        Self::Eyes,
        Self::Party,
        Self::Fire,
    ];

    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Lgtm => "lgtm",
            Self::Done => "done",
            Self::Todo => "todo",
            Self::Wip => "wip",
            Self::Blocked => "blocked",
            Self::Bug => "bug",
            Self::Fixed => "fixed",
            Self::New => "new",
            Self::Beta => "beta",
            Self::Hot => "hot",
            Self::Note => "note",
            Self::Fyi => "fyi",
            Self::ThumbsUp => "thumbsUp",
            Self::Heart => "heart",
            Self::Star => "star",
            Self::Check => "check",
            Self::Cross => "cross",
            Self::Warning => "warning",
            Self::Question => "question",
            Self::Idea => "idea",
            Self::Pin => "pin",
            Self::Smile => "smile",
            Self::Eyes => "eyes",
            Self::Party => "party",
            Self::Fire => "fire",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.raw_value() == raw.trim())
    }

    pub fn shape(self) -> StampStickerShape {
        match self {
            Self::Approved
            | Self::Rejected
            | Self::Lgtm
            | Self::Done
            | Self::Todo
            | Self::Wip
            | Self::Blocked
            | Self::Bug
            | Self::Fixed
            | Self::New
            | Self::Beta
            | Self::Hot
            | Self::Note
            | Self::Fyi => StampStickerShape::Badge,
            _ => StampStickerShape::Round,
        }
    }

    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Approved => Some("APPROVED"),
            Self::Rejected => Some("REJECTED"),
            Self::Lgtm => Some("LGTM"),
            Self::Done => Some("DONE"),
            Self::Todo => Some("TODO"),
            Self::Wip => Some("WIP"),
            Self::Blocked => Some("BLOCKED"),
            Self::Bug => Some("BUG"),
            Self::Fixed => Some("FIXED"),
            Self::New => Some("NEW"),
            Self::Beta => Some("BETA"),
            Self::Hot => Some("HOT"),
            Self::Note => Some("NOTE"),
            Self::Fyi => Some("FYI"),
            _ => None,
        }
    }

    pub fn fill_color(self) -> Color {
        match self {
            Self::Approved | Self::Done | Self::Check => Color::from_hex_u32(0x22C55E),
            Self::Rejected | Self::Blocked | Self::Cross | Self::Pin => {
                Color::from_hex_u32(0xEF4444)
            }
            Self::Lgtm => Color::from_hex_u32(0x14B8A6),
            Self::Fixed | Self::Fyi | Self::ThumbsUp => Color::from_hex_u32(0x3B82F6),
            Self::New | Self::Question | Self::Party => Color::from_hex_u32(0x8B5CF6),
            Self::Beta | Self::Hot | Self::Warning | Self::Fire => Color::from_hex_u32(0xF97316),
            Self::Todo | Self::Note | Self::Star | Self::Idea | Self::Smile => {
                Color::from_hex_u32(0xFACC15)
            }
            Self::Bug | Self::Heart => Color::from_hex_u32(0xEC4899),
            Self::Wip | Self::Eyes => Color::from_hex_u32(0x64748B),
        }
    }

    pub fn foreground_color(self) -> Color {
        if self.fill_color() == Color::from_hex_u32(0xFACC15) {
            Color::from_hex_u32(0x422006)
        } else {
            Color::WHITE
        }
    }

    pub fn aspect_ratio(self) -> f64 {
        match self.shape() {
            StampStickerShape::Round => 1.0,
            StampStickerShape::Badge => {
                let label = self.label().unwrap_or("");
                let h_pad = 0.36;
                let icon_size = 0.46;
                let icon_gap = 0.16;
                let font_size = 0.42;
                let text_w = (label.len() as f64) * font_size * 0.68;
                h_pad + icon_size + icon_gap + text_w + h_pad * 1.05
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StampImage {
    pub id: Uuid,
    pub png_data: Vec<u8>,
    pub pixel_size: Size,
}

impl StampImage {
    pub const MAXIMUM_PIXEL_DIMENSION: u32 = 1024;

    pub fn new(id: Uuid, png_data: Vec<u8>, pixel_size: Size) -> Self {
        Self {
            id,
            png_data,
            pixel_size,
        }
    }

    /// Encodes an RGBA image to a PNG <= 1024px on its longest side, preserving alpha.
    pub fn from_rgba_image(img: &image::RgbaImage) -> anyhow::Result<Self> {
        let (w, h) = img.dimensions();
        if w == 0 || h == 0 {
            anyhow::bail!("stamp image cannot be empty");
        }
        let max_dim = Self::MAXIMUM_PIXEL_DIMENSION;
        let resized;
        let target = if w > max_dim || h > max_dim {
            let scale = max_dim as f64 / w.max(h) as f64;
            let nw = ((w as f64 * scale).round() as u32).max(1);
            let nh = ((h as f64 * scale).round() as u32).max(1);
            resized = image::imageops::resize(img, nw, nh, image::imageops::FilterType::Lanczos3);
            &resized
        } else {
            img
        };
        let (tw, th) = target.dimensions();
        let mut png_data = Vec::new();
        image::DynamicImage::ImageRgba8(target.clone())
            .write_to(&mut Cursor::new(&mut png_data), image::ImageFormat::Png)?;
        Ok(Self {
            id: Uuid::new_v4(),
            png_data,
            pixel_size: Size::new(f64::from(tw), f64::from(th)),
        })
    }

    pub fn aspect_ratio(&self) -> f64 {
        if self.pixel_size.width > 0.0 && self.pixel_size.height > 0.0 {
            self.pixel_size.width / self.pixel_size.height
        } else {
            1.0
        }
    }
}

impl PartialEq for StampImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StampContent {
    Sticker(StampSticker),
    Emoji(String),
    Image(StampImage),
}

impl StampContent {
    pub fn aspect_ratio(&self) -> f64 {
        match self {
            Self::Sticker(s) => s.aspect_ratio(),
            Self::Emoji(_) => 1.0,
            Self::Image(img) => img.aspect_ratio(),
        }
    }

    pub fn recent_key(&self) -> Option<String> {
        match self {
            Self::Sticker(s) => Some(format!("sticker:{}", s.raw_value())),
            Self::Emoji(e) => Some(format!("emoji:{e}")),
            Self::Image(_) => None,
        }
    }

    pub fn from_recent_key(key: &str) -> Option<Self> {
        if let Some(raw) = key.strip_prefix("sticker:") {
            StampSticker::from_raw(raw).map(Self::Sticker)
        } else if let Some(emoji) = key.strip_prefix("emoji:") {
            (!emoji.is_empty()).then(|| Self::Emoji(emoji.to_string()))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StampAnnotation {
    pub content: StampContent,
    pub is_sticker_style: bool,
}

impl StampAnnotation {
    pub fn new(content: StampContent, is_sticker_style: bool) -> Self {
        Self {
            content,
            is_sticker_style,
        }
    }

    pub fn fitted_rect(content: &StampContent, bounds: Rect) -> Rect {
        aspect_fit_rect(content.aspect_ratio(), bounds.standardized())
    }

    pub fn bounds_for_size(content: &StampContent, size: f64, center: Point) -> Rect {
        let ratio = content.aspect_ratio().max(0.01);
        let w = if ratio >= 1.0 { size } else { size * ratio };
        let h = if ratio >= 1.0 { size / ratio } else { size };
        Rect::new(center.x - w * 0.5, center.y - h * 0.5, w, h)
    }

    pub fn shadow_overhang(bounds: Rect) -> f64 {
        bounds.width.abs().min(bounds.height.abs()) * 0.06
    }
}

pub fn aspect_fit_rect(aspect_ratio: f64, rect: Rect) -> Rect {
    if rect.width <= 0.0 || rect.height <= 0.0 || aspect_ratio <= 0.0 || !aspect_ratio.is_finite() {
        return rect;
    }
    let mut w = rect.width;
    let mut h = rect.width / aspect_ratio;
    if h > rect.height {
        h = rect.height;
        w = rect.height * aspect_ratio;
    }
    let c = rect.center();
    Rect::new(c.x - w * 0.5, c.y - h * 0.5, w, h)
}

// =============================================================================
// Translated Text Block & Embedded Image Item
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TranslationCoverStyle {
    #[default]
    Solid,
    Frosted,
    None,
}

impl TranslationCoverStyle {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Solid => "solid",
            Self::Frosted => "frosted",
            Self::None => "none",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "solid" => Some(Self::Solid),
            "frosted" => Some(Self::Frosted),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum TranslationTextAlignment {
    #[default]
    Leading,
    Center,
    Trailing,
}

impl TranslationTextAlignment {
    pub fn raw_value(self) -> &'static str {
        match self {
            Self::Leading => "leading",
            Self::Center => "center",
            Self::Trailing => "trailing",
        }
    }

    pub fn from_raw(raw: &str) -> Option<Self> {
        match raw.trim() {
            "leading" => Some(Self::Leading),
            "center" => Some(Self::Center),
            "trailing" => Some(Self::Trailing),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslatedTextBlock {
    pub source_text: String,
    pub translated_text: String,
    pub source_language: Option<String>,
    pub target_language: String,
    pub cover: TranslationCoverStyle,
    pub alignment: TranslationTextAlignment,
    pub is_bold: bool,
    pub is_font_size_manual: bool,
    pub base_font_size: f64,
    pub group_id: Uuid,
}

impl TranslatedTextBlock {
    pub const MIN_FONT_SIZE: f64 = 4.0;
    pub const MAX_FONT_SIZE: f64 = 200.0;
    pub const ROW_HEIGHT_TO_FONT_SIZE: f64 = 1.0 / 1.2;
    pub const MIN_FIT_SCALE: f64 = 0.6;
    pub const MAX_HEIGHT_GROWTH: f64 = 0.5;

    pub fn cover_corner_radius(bounds: Rect) -> f64 {
        (bounds.standardized().height * 0.12).min(4.0)
    }

    pub fn padding(bounds: Rect) -> f64 {
        (bounds.height * 0.06).clamp(0.5, 4.0)
    }

    /// Estimates wrapped text height and fits the largest font size in `[0.6 * base, base]`,
    /// growing downward (`height` increases in top-left space) by up to 50% if needed.
    pub fn fit_text_layout(
        text: &str,
        bounds: Rect,
        base_font_size: f64,
        allows_growth: bool,
    ) -> (f64, Rect) {
        let base = base_font_size.clamp(Self::MIN_FONT_SIZE, Self::MAX_FONT_SIZE);
        let pad = Self::padding(bounds);
        let width = (bounds.width - pad * 2.0).max(1.0);
        let height = (bounds.height - pad * 2.0).max(1.0);

        let estimate_height = |size: f64| -> f64 {
            let line_h = size * 1.25;
            let char_w = size * 0.56;
            let cols = (width / char_w).floor().max(1.0) as usize;
            let mut lines = 0usize;
            for para in text.split('\n') {
                let len = para.chars().count().max(1);
                lines += len.div_ceil(cols);
            }
            (lines.max(1) as f64 * line_h).ceil()
        };

        if estimate_height(base) <= height + 0.5 {
            return (base, bounds);
        }

        let mut low = (base * Self::MIN_FIT_SCALE).max(Self::MIN_FONT_SIZE);
        let mut high = base;
        if estimate_height(low) > height + 0.5 {
            if !allows_growth {
                return (low, bounds);
            }
            let needed = estimate_height(low) + pad * 2.0;
            let grown_h = needed.min(bounds.height * (1.0 + Self::MAX_HEIGHT_GROWTH));
            return (low, Rect::new(bounds.x, bounds.y, bounds.width, grown_h));
        }

        for _ in 0..12 {
            if high - low <= 0.25 {
                break;
            }
            let mid = (low + high) * 0.5;
            if estimate_height(mid) <= height + 0.5 {
                low = mid;
            } else {
                high = mid;
            }
        }
        (low, bounds)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedImageItem {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub bounds: Rect,
    pub image_data: Vec<u8>,
}

// =============================================================================
// Annotation Kind, Properties, Item
// =============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnnotationKind {
    Path(Vec<Point>),
    Rectangle,
    FilledRectangle,
    Oval,
    Arrow(ArrowGeometry),
    Line { start: Point, end: Point },
    Text(String),
    Highlight(Vec<Point>),
    Blur(BlurType),
    Counter(i32),
    Watermark(String),
    EmbeddedImage(Uuid),
    Spotlight,
    Measurement(MeasureGeometry),
    Magnifier(MagnifierGeometry),
    Translation(TranslatedTextBlock),
    Stamp(StampAnnotation),
}

impl AnnotationKind {
    pub fn tool_type(&self) -> AnnotationToolType {
        match self {
            Self::Path(_) => AnnotationToolType::Pencil,
            Self::Rectangle => AnnotationToolType::Rectangle,
            Self::FilledRectangle => AnnotationToolType::FilledRectangle,
            Self::Oval => AnnotationToolType::Oval,
            Self::Arrow(_) => AnnotationToolType::Arrow,
            Self::Line { .. } => AnnotationToolType::Line,
            Self::Text(_) => AnnotationToolType::Text,
            Self::Highlight(_) => AnnotationToolType::Highlighter,
            Self::Blur(_) => AnnotationToolType::Blur,
            Self::Counter(_) => AnnotationToolType::Counter,
            Self::Watermark(_) => AnnotationToolType::Watermark,
            Self::EmbeddedImage(_) | Self::Translation(_) => AnnotationToolType::Selection,
            Self::Spotlight => AnnotationToolType::Spotlight,
            Self::Measurement(_) => AnnotationToolType::Measure,
            Self::Magnifier(_) => AnnotationToolType::Magnifier,
            Self::Stamp(_) => AnnotationToolType::Stamp,
        }
    }

    pub fn supports_rotation(&self) -> bool {
        matches!(
            self,
            Self::Text(_)
                | Self::EmbeddedImage(_)
                | Self::Rectangle
                | Self::FilledRectangle
                | Self::Oval
                | Self::Stamp(_)
        )
    }

    pub fn clamped_rotation_degrees(&self, value: f64) -> f64 {
        if self.supports_rotation() {
            AnnotationProperties::normalized_rotation_degrees(value)
        } else {
            AnnotationProperties::clamped_rotation_degrees(value)
        }
    }

    pub fn render_tier(&self) -> u8 {
        match self {
            Self::EmbeddedImage(_) => 0,
            Self::Blur(_) => 1,
            _ => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationProperties {
    pub stroke_color: Color,
    pub fill_color: Color,
    pub stroke_width: f64,
    pub line_style: LineDashStyle,
    pub corner_radius: f64,
    pub font_size: f64,
    pub font_name: String,
    pub opacity: f64,
    pub rotation_degrees: f64,
    pub watermark_style: WatermarkStyle,
    pub spotlight_opacity: f64,
    pub text_style: TextStyle,
    pub callout_tail_target: Option<Point>,
    pub counter_arrow_target: Option<Point>,
}

impl Default for AnnotationProperties {
    fn default() -> Self {
        Self {
            stroke_color: Color::from_hex_u32(0xEF4444),
            fill_color: Color::TRANSPARENT,
            stroke_width: 3.0,
            line_style: LineDashStyle::Solid,
            corner_radius: 0.0,
            font_size: 16.0,
            font_name: "Sans".to_string(),
            opacity: 1.0,
            rotation_degrees: 0.0,
            watermark_style: WatermarkStyle::Single,
            spotlight_opacity: 0.5,
            text_style: TextStyle::Plain,
            callout_tail_target: None,
            counter_arrow_target: None,
        }
    }
}

impl AnnotationProperties {
    pub fn clamped_control_value(value: f64) -> f64 {
        value.clamp(1.0, 20.0)
    }

    pub fn counter_diameter(control_value: f64) -> f64 {
        12.0 + Self::clamped_control_value(control_value) * 4.0
    }

    pub fn control_value_for_counter_diameter(diameter: f64) -> f64 {
        Self::clamped_control_value((diameter.max(16.0) - 12.0) / 4.0)
    }

    pub fn pixelated_blur_size(control_value: f64) -> f64 {
        6.0 + Self::clamped_control_value(control_value) * 2.0
    }

    pub fn gaussian_blur_radius(control_value: f64) -> f64 {
        8.0 + Self::clamped_control_value(control_value) * 4.0
    }

    pub fn hexagonal_scale(control_value: f64) -> f64 {
        8.0 + Self::clamped_control_value(control_value) * 3.0
    }

    pub fn crystallize_radius(control_value: f64) -> f64 {
        10.0 + Self::clamped_control_value(control_value) * 4.0
    }

    pub fn pointillism_radius(control_value: f64) -> f64 {
        8.0 + Self::clamped_control_value(control_value) * 3.0
    }

    pub fn halftone_width(control_value: f64) -> f64 {
        6.0 + Self::clamped_control_value(control_value) * 2.0
    }

    pub fn tape_pattern_spacing(control_value: f64) -> f64 {
        8.0 + Self::clamped_control_value(control_value) * 2.0
    }

    pub fn washi_pattern_spacing(control_value: f64) -> f64 {
        8.0 + Self::clamped_control_value(control_value) * 2.0
    }

    pub fn blur_effect_value(&self, blur_type: BlurType) -> f64 {
        match blur_type {
            BlurType::Pixelated => Self::pixelated_blur_size(self.stroke_width),
            BlurType::Gaussian => Self::gaussian_blur_radius(self.stroke_width),
            BlurType::Hexagonal => Self::hexagonal_scale(self.stroke_width),
            BlurType::Crystallized => Self::crystallize_radius(self.stroke_width),
            BlurType::Pointillism => Self::pointillism_radius(self.stroke_width),
            BlurType::Halftone => Self::halftone_width(self.stroke_width),
            BlurType::Tape => Self::tape_pattern_spacing(self.stroke_width),
            BlurType::Washi => Self::washi_pattern_spacing(self.stroke_width),
        }
    }

    pub fn clamped_opacity(value: f64) -> f64 {
        value.clamp(0.05, 0.65)
    }

    pub fn clamped_spotlight_opacity(value: f64) -> f64 {
        value.clamp(0.1, 0.9)
    }

    pub fn clamped_rotation_degrees(value: f64) -> f64 {
        value.clamp(-45.0, 45.0)
    }

    /// Wraps angle into `(-180, 180]`.
    pub fn normalized_rotation_degrees(value: f64) -> f64 {
        if !value.is_finite() {
            return 0.0;
        }
        let mut wrapped = value % 360.0;
        if wrapped > 180.0 {
            wrapped -= 360.0;
        }
        if wrapped <= -180.0 {
            wrapped += 360.0;
        }
        wrapped
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnnotationItem {
    pub id: Uuid,
    pub kind: AnnotationKind,
    pub bounds: Rect,
    pub properties: AnnotationProperties,
}

impl PartialEq for AnnotationItem {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl AnnotationItem {
    pub fn new(kind: AnnotationKind, bounds: Rect, properties: AnnotationProperties) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind,
            bounds,
            properties,
        }
    }

    pub fn with_id(
        id: Uuid,
        kind: AnnotationKind,
        bounds: Rect,
        properties: AnnotationProperties,
    ) -> Self {
        Self {
            id,
            kind,
            bounds,
            properties,
        }
    }

    /// Render tier: `0 = Image`, `1 = Blur`, `2 = Markup`.
    pub fn render_tier(&self) -> u8 {
        self.kind.render_tier()
    }

    /// Returns items in deterministic render order (Image -> Blur -> Markup), stable within each tier.
    pub fn render_ordered(items: &[Self]) -> Vec<Self> {
        let mut images = Vec::new();
        let mut blurs = Vec::new();
        let mut markup = Vec::new();
        for item in items {
            match item.render_tier() {
                0 => images.push(item.clone()),
                1 => blurs.push(item.clone()),
                _ => markup.push(item.clone()),
            }
        }
        images.extend(blurs);
        images.extend(markup);
        images
    }

    pub fn rotation_degrees_if_rotated(&self) -> Option<f64> {
        if !self.kind.supports_rotation() {
            return None;
        }
        let deg =
            AnnotationProperties::normalized_rotation_degrees(self.properties.rotation_degrees);
        (deg != 0.0).then_some(deg)
    }

    pub fn rotate_point_to_local(&self, pt: Point) -> Point {
        let Some(deg) = self.rotation_degrees_if_rotated() else {
            return pt;
        };
        let c = self.bounds.center();
        let rad = -deg.to_radians();
        let dx = pt.x - c.x;
        let dy = pt.y - c.y;
        Point::new(
            c.x + dx * rad.cos() - dy * rad.sin(),
            c.y + dx * rad.sin() + dy * rad.cos(),
        )
    }

    pub fn rotate_point_from_local(&self, pt: Point) -> Point {
        let Some(deg) = self.rotation_degrees_if_rotated() else {
            return pt;
        };
        let c = self.bounds.center();
        let rad = deg.to_radians();
        let dx = pt.x - c.x;
        let dy = pt.y - c.y;
        Point::new(
            c.x + dx * rad.cos() - dy * rad.sin(),
            c.y + dx * rad.sin() + dy * rad.cos(),
        )
    }

    pub fn unrotated_local_item(&self) -> Self {
        if self.rotation_degrees_if_rotated().is_none() {
            return self.clone();
        }
        let mut local = self.clone();
        local.properties.rotation_degrees = 0.0;
        local.properties.callout_tail_target = self
            .properties
            .callout_tail_target
            .map(|p| self.rotate_point_to_local(p));
        local
    }

    pub fn translated_by(&self, dx: f64, dy: f64) -> Self {
        let mut copy = self.clone();
        copy.bounds.x += dx;
        copy.bounds.y += dy;
        if let Some(t) = copy.properties.callout_tail_target {
            copy.properties.callout_tail_target = Some(t.offset(dx, dy));
        }
        if let Some(t) = copy.properties.counter_arrow_target {
            copy.properties.counter_arrow_target = Some(t.offset(dx, dy));
        }
        match &mut copy.kind {
            AnnotationKind::Arrow(geom) => {
                *geom = geom.translated_by(dx, dy);
                copy.bounds = geom.bounds();
            }
            AnnotationKind::Line { start, end } => {
                *start = start.offset(dx, dy);
                *end = end.offset(dx, dy);
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                for p in pts {
                    *p = p.offset(dx, dy);
                }
            }
            AnnotationKind::Measurement(geom) => {
                *geom = geom.translated(dx, dy);
            }
            AnnotationKind::Magnifier(geom) => {
                *geom = geom.translated(dx, dy);
            }
            _ => {}
        }
        copy
    }

    pub fn duplicated_by(&self, dx: f64, dy: f64) -> Self {
        let mut copy = self.translated_by(dx, dy);
        copy.id = Uuid::new_v4();
        copy
    }

    pub fn resize_bounds(&self) -> Rect {
        match &self.kind {
            AnnotationKind::Arrow(g) => g.bounds(),
            AnnotationKind::Line { start, end } => {
                normalized_bounds(Rect::from_points(*start, *end), 1.0)
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                normalized_bounds(bounds_of_points(pts).unwrap_or(self.bounds), 1.0)
            }
            AnnotationKind::Counter(_) => {
                let b = if self.bounds.size().is_empty() {
                    let d = AnnotationProperties::counter_diameter(self.properties.stroke_width);
                    Rect::new(self.bounds.x - d * 0.5, self.bounds.y - d * 0.5, d, d)
                } else {
                    self.bounds
                };
                normalized_bounds(b, 1.0)
            }
            _ => normalized_bounds(self.bounds, 1.0),
        }
    }

    pub fn applying_resize_bounds(&self, new_bounds: Rect) -> Self {
        let mut copy = self.clone();
        let old_bounds = self.resize_bounds();
        let norm = new_bounds.standardized();

        if matches!(copy.kind, AnnotationKind::Text(_))
            && copy.properties.text_style == TextStyle::Callout
            && let Some(tail) = copy.properties.callout_tail_target
        {
            if TextBubbleGeometry::is_default_tail(tail, old_bounds, copy.properties.font_size) {
                copy.properties.callout_tail_target = Some(
                    TextBubbleGeometry::default_tail_target(norm, copy.properties.font_size),
                );
            } else if (old_bounds.width - norm.width).abs() < 1e-6
                && (old_bounds.height - norm.height).abs() < 1e-6
            {
                copy.properties.callout_tail_target = Some(Point::new(
                    tail.x + norm.min_x() - old_bounds.min_x(),
                    tail.y + norm.min_y() - old_bounds.min_y(),
                ));
            }
        }
        copy.bounds = norm;

        match &mut copy.kind {
            AnnotationKind::Arrow(geom) => {
                let updated = geom.remapped(old_bounds, norm);
                copy.bounds = updated.bounds();
                *geom = updated;
            }
            AnnotationKind::Line { start, end } => {
                *start = remap_point(*start, old_bounds, norm);
                *end = remap_point(*end, old_bounds, norm);
            }
            AnnotationKind::Path(pts) | AnnotationKind::Highlight(pts) => {
                for p in pts {
                    *p = remap_point(*p, old_bounds, norm);
                }
            }
            AnnotationKind::Counter(_) => {
                if (old_bounds.width - norm.width).abs() < 1e-6
                    && (old_bounds.height - norm.height).abs() < 1e-6
                    && let Some(target) = copy.properties.counter_arrow_target
                {
                    copy.properties.counter_arrow_target = Some(Point::new(
                        target.x + norm.min_x() - old_bounds.min_x(),
                        target.y + norm.min_y() - old_bounds.min_y(),
                    ));
                }
                let diameter = norm.width.max(norm.height);
                let ctrl = AnnotationProperties::control_value_for_counter_diameter(diameter);
                let counter_d = AnnotationProperties::counter_diameter(ctrl);
                let c = norm.center();
                copy.bounds = Rect::new(
                    c.x - counter_d * 0.5,
                    c.y - counter_d * 0.5,
                    counter_d,
                    counter_d,
                );
                copy.properties.stroke_width = ctrl;
            }
            AnnotationKind::Measurement(geom) => {
                if geom.kind == MeasureKind::Span
                    || ((old_bounds.width - norm.width).abs() < 1e-6
                        && (old_bounds.height - norm.height).abs() < 1e-6)
                {
                    let dx = norm.min_x() - old_bounds.min_x();
                    let dy = norm.min_y() - old_bounds.min_y();
                    return self.translated_by(dx, dy);
                }
                geom.bounds = norm;
            }
            AnnotationKind::Magnifier(geom) => {
                geom.bounds = norm;
            }
            AnnotationKind::Stamp(stamp) => {
                let fitted = StampAnnotation::fitted_rect(&stamp.content, norm);
                let anchor_right = (norm.max_x() - old_bounds.max_x()).abs()
                    < (norm.min_x() - old_bounds.min_x()).abs();
                let anchor_bottom = (norm.max_y() - old_bounds.max_y()).abs()
                    < (norm.min_y() - old_bounds.min_y()).abs();
                copy.bounds = Rect::new(
                    if anchor_right {
                        norm.max_x() - fitted.width
                    } else {
                        norm.min_x()
                    },
                    if anchor_bottom {
                        norm.max_y() - fitted.height
                    } else {
                        norm.min_y()
                    },
                    fitted.width,
                    fitted.height,
                );
            }
            _ => {}
        }

        copy
    }

    pub fn normalized_counter_arrow_target(&self, target: Option<Point>) -> Option<Point> {
        let AnnotationKind::Counter(_) = self.kind else {
            return None;
        };
        let target = target?;
        if !target.x.is_finite() || !target.y.is_finite() {
            return None;
        }
        let badge = self.resize_bounds();
        if badge.width <= 0.0 || badge.height <= 0.0 {
            return None;
        }
        let c = badge.center();
        let nx = (target.x - c.x) / (badge.width * 0.5);
        let ny = (target.y - c.y) / (badge.height * 0.5);
        let dist = (nx * nx + ny * ny).sqrt();
        if dist.is_finite() && dist > 1.0 {
            Some(target)
        } else {
            None
        }
    }

    pub fn counter_arrow_geometry(&self) -> Option<ArrowGeometry> {
        let target = self.normalized_counter_arrow_target(self.properties.counter_arrow_target)?;
        let badge = self.resize_bounds();
        let c = badge.center();
        let dx = target.x - c.x;
        let dy = target.y - c.y;
        let norm_dist =
            ((dx / (badge.width * 0.5)).powi(2) + (dy / (badge.height * 0.5)).powi(2)).sqrt();
        if norm_dist <= 0.0 || !norm_dist.is_finite() {
            return None;
        }
        let start = Point::new(c.x + dx / norm_dist, c.y + dy / norm_dist);
        Some(ArrowGeometry::new(
            start,
            target,
            ArrowStyle::Straight,
            None,
            ArrowType::Tapered,
            ArrowEndpointStyle::None,
            ArrowEndpointStyle::Arrow,
        ))
    }

    pub fn selection_bounds(&self) -> Rect {
        if self.rotation_degrees_if_rotated().is_some() {
            let local_sel = self.unrotated_local_item().selection_bounds();
            let corners = [
                self.rotate_point_from_local(Point::new(local_sel.min_x(), local_sel.min_y())),
                self.rotate_point_from_local(Point::new(local_sel.max_x(), local_sel.min_y())),
                self.rotate_point_from_local(Point::new(local_sel.max_x(), local_sel.max_y())),
                self.rotate_point_from_local(Point::new(local_sel.min_x(), local_sel.max_y())),
            ];
            return bounds_of_points(&corners).unwrap_or(local_sel);
        }

        if let AnnotationKind::Highlight(pts) = &self.kind {
            return Self::highlighter_selection_bounds(
                pts,
                self.properties.stroke_width,
                self.resize_bounds(),
            );
        }

        let padding = if matches!(self.kind, AnnotationKind::Arrow(_)) {
            16.0f64.max(self.properties.stroke_width * 3.0)
        } else {
            6.0f64.max(self.properties.stroke_width * 0.5)
        };
        let mut result = self.resize_bounds().inset(-padding, -padding);

        if let AnnotationKind::Arrow(geom) = &self.kind
            && geom.style != ArrowStyle::Straight
            && let Some(cp) = geom.resolved_control_point()
        {
            let cp_bounds = Rect::new(cp.x - padding, cp.y - padding, padding * 2.0, padding * 2.0);
            result = result.union(cp_bounds);
        }

        if matches!(self.kind, AnnotationKind::Text(_))
            && self.properties.text_style == TextStyle::Callout
            && let Some(tail) = self.properties.callout_tail_target
            && let Some(tail_box) =
                TextBubbleGeometry::tail_bounding_box(self.bounds, tail, self.properties.font_size)
        {
            result = result.union(tail_box.inset(-padding, -padding));
        }

        if let Some(geom) = self.counter_arrow_geometry() {
            result = result.union(geom.bounds().inset(-7.0, -7.0));
        }
        result
    }

    pub fn render_bounds(&self) -> Rect {
        let mut result = self.selection_bounds();
        if let AnnotationKind::Stamp(stamp) = &self.kind
            && stamp.is_sticker_style
        {
            let overhang = StampAnnotation::shadow_overhang(self.bounds);
            result = result.inset(-overhang, -overhang);
        }
        if let AnnotationKind::Measurement(geom) = &self.kind {
            let label = geom.label_rect(self.bounds).inset(-2.0, -2.0);
            result = result.union(label);
        }
        if let AnnotationKind::Magnifier(geom) = &self.kind {
            let lens = self.bounds.standardized();
            let border = self.properties.stroke_width.max(0.0) * 0.5;
            let mut ext = lens.inset(-border, -border);
            if geom.shows_shadow {
                let blur = (lens.width.min(lens.height) * 0.08).max(6.0);
                let offset = (lens.height * 0.02).max(2.0);
                let mut shadow_rect = lens.inset(-blur, -blur);
                shadow_rect.y += offset;
                ext = ext.union(shadow_rect);
            }
            if geom.shows_connector {
                let lw = (self.properties.stroke_width * 0.6).max(1.0);
                ext = ext.union(geom.source_rect_for_lens(lens).inset(-lw, -lw));
            }
            result = result.union(ext);
        }
        result
    }

    pub fn contains_point(&self, point: Point, base_tolerance: f64) -> bool {
        if self.rotation_degrees_if_rotated().is_some() {
            let local_pt = self.rotate_point_to_local(point);
            return self
                .unrotated_local_item()
                .contains_point(local_pt, base_tolerance);
        }
        let tol = base_tolerance + self.properties.stroke_width * 0.5;
        match &self.kind {
            AnnotationKind::Rectangle
            | AnnotationKind::FilledRectangle
            | AnnotationKind::Blur(_)
            | AnnotationKind::Watermark(_)
            | AnnotationKind::EmbeddedImage(_)
            | AnnotationKind::Spotlight
            | AnnotationKind::Translation(_)
            | AnnotationKind::Stamp(_) => self.bounds.standardized().contains_point(point),
            AnnotationKind::Oval => point_in_ellipse(point, self.bounds.standardized()),
            AnnotationKind::Arrow(geom) => {
                let max_arrow_w = (3.2 + self.properties.stroke_width * 2.0) * 1.2;
                let arrow_tol = base_tolerance + max_arrow_w * 0.5;
                distance_to_polyline(point, &geom.sampled_points(16)) <= arrow_tol
            }
            AnnotationKind::Line { start, end } => distance_to_segment(point, *start, *end) <= tol,
            AnnotationKind::Path(pts) => distance_to_polyline(point, pts) <= tol,
            AnnotationKind::Highlight(pts) => distance_to_polyline(point, pts) <= tol * 3.0,
            AnnotationKind::Text(_) => {
                if self.bounds.standardized().contains_point(point) {
                    return true;
                }
                if self.properties.text_style == TextStyle::Callout
                    && let Some(tail) = self.properties.callout_tail_target
                    && let Some(tbox) = TextBubbleGeometry::tail_bounding_box(
                        self.bounds,
                        tail,
                        self.properties.font_size,
                    )
                {
                    return tbox.inset(-tol, -tol).contains_point(point);
                }
                false
            }
            AnnotationKind::Measurement(geom) => {
                if geom
                    .label_rect(self.bounds)
                    .inset(-2.0, -2.0)
                    .contains_point(point)
                {
                    return true;
                }
                match geom.kind {
                    MeasureKind::Box => {
                        let outer = self.bounds.standardized().inset(-tol, -tol);
                        if !outer.contains_point(point) {
                            return false;
                        }
                        let inner = self.bounds.standardized().inset(tol, tol);
                        inner.size().is_empty() || !inner.contains_point(point)
                    }
                    MeasureKind::Span => geom
                        .segments(self.bounds)
                        .iter()
                        .any(|s| distance_to_segment(point, s.start, s.end) <= tol),
                }
            }
            AnnotationKind::Magnifier(geom) => {
                let outer = self
                    .bounds
                    .standardized()
                    .inset(-base_tolerance, -base_tolerance);
                MagnifierGeometry::path_contains_point(geom.shape, outer, point)
            }
            AnnotationKind::Counter(_) => {
                let b = self.resize_bounds();
                if point_in_ellipse(point, b.inset(-base_tolerance, -base_tolerance)) {
                    return true;
                }
                if let Some(geom) = self.counter_arrow_geometry() {
                    return distance_to_polyline(point, &geom.sampled_points(4))
                        <= base_tolerance + self.properties.stroke_width;
                }
                false
            }
        }
    }

    pub fn edge_band_contains(&self, point: Point, base_tolerance: f64) -> bool {
        if self.rotation_degrees_if_rotated().is_some() {
            let local_pt = self.rotate_point_to_local(point);
            return self
                .unrotated_local_item()
                .edge_band_contains(local_pt, base_tolerance);
        }
        let tol = match self.kind {
            AnnotationKind::Blur(_) | AnnotationKind::Watermark(_) => base_tolerance,
            _ => base_tolerance + self.properties.stroke_width * 0.5,
        };
        let b = self.bounds.standardized();
        match self.kind {
            AnnotationKind::Rectangle
            | AnnotationKind::FilledRectangle
            | AnnotationKind::Blur(_)
            | AnnotationKind::Watermark(_)
            | AnnotationKind::Spotlight => {
                let outer = b.inset(-tol, -tol);
                if !outer.contains_point(point) {
                    return false;
                }
                let radius = Self::clamped_corner_radius(self.properties.corner_radius, b);
                if radius > 0.0
                    && matches!(
                        self.kind,
                        AnnotationKind::Rectangle
                            | AnnotationKind::FilledRectangle
                            | AnnotationKind::Spotlight
                    )
                {
                    let deep = b.inset(tol + radius, tol + radius);
                    if !deep.size().is_empty() && deep.contains_point(point) {
                        return false;
                    }
                    let band_outer = point_in_rounded_rect(point, outer, radius + tol);
                    let inner = b.inset(tol, tol);
                    if inner.size().is_empty() {
                        return point_in_rounded_rect(point, b, radius);
                    }
                    let band_inner = point_in_rounded_rect(point, inner, (radius - tol).max(0.0));
                    return band_outer && !band_inner;
                }
                let inner = b.inset(tol, tol);
                if inner.size().is_empty() {
                    return true;
                }
                !inner.contains_point(point)
            }
            AnnotationKind::Oval => {
                let outer = b.inset(-tol, -tol);
                if !point_in_ellipse(point, outer) {
                    return false;
                }
                let inner = b.inset(tol, tol);
                if inner.size().is_empty() {
                    return true;
                }
                !point_in_ellipse(point, inner)
            }
            AnnotationKind::EmbeddedImage(_) => false,
            _ => self.contains_point(point, base_tolerance),
        }
    }

    pub fn occludes_items_below(&self, point: Point, base_tolerance: f64) -> bool {
        if self.rotation_degrees_if_rotated().is_some() {
            let local_pt = self.rotate_point_to_local(point);
            return self
                .unrotated_local_item()
                .occludes_items_below(local_pt, base_tolerance);
        }
        match self.kind {
            AnnotationKind::FilledRectangle
            | AnnotationKind::Blur(_)
            | AnnotationKind::EmbeddedImage(_) => {
                let b = self.bounds.standardized();
                let radius = Self::clamped_corner_radius(self.properties.corner_radius, b);
                if radius > 0.0 && matches!(self.kind, AnnotationKind::FilledRectangle) {
                    point_in_rounded_rect(point, b, radius)
                } else {
                    self.contains_point(point, base_tolerance)
                }
            }
            _ => false,
        }
    }

    pub fn clamped_corner_radius(corner_radius: f64, rect: Rect) -> f64 {
        let rect = rect.standardized();
        corner_radius
            .max(0.0)
            .min(rect.width.min(rect.height) * 0.5)
    }

    fn highlighter_selection_bounds(points: &[Point], stroke_width: f64, fallback: Rect) -> Rect {
        let base = normalized_bounds(bounds_of_points(points).unwrap_or(fallback), 1.0);
        let visible_radius = (stroke_width * 1.5).max(1.0);
        let h_pad = 6.0f64.max(visible_radius);
        let v_pad = 6.0f64.max(visible_radius + 4.0);
        let mut bounds = base.inset(-h_pad, -v_pad);
        let min_h = 16.0f64.max(stroke_width * 3.0 + 8.0);
        if bounds.height < min_h {
            let delta = min_h - bounds.height;
            bounds.y -= delta * 0.5;
            bounds.height = min_h;
        }
        let min_w = 16.0f64.max(stroke_width * 3.0);
        if bounds.width < min_w {
            let delta = min_w - bounds.width;
            bounds.x -= delta * 0.5;
            bounds.width = min_w;
        }
        bounds.standardized()
    }
}

// =============================================================================
// Annotation Factory
// =============================================================================

#[derive(Debug, Clone)]
pub struct AnnotationCreationContext {
    pub properties: AnnotationProperties,
    pub arrow_style: ArrowStyle,
    pub arrow_type: ArrowType,
    pub arrow_bend_direction: ArrowBendDirection,
    pub arrow_start_head: ArrowEndpointStyle,
    pub arrow_end_head: ArrowEndpointStyle,
    pub blur_type: BlurType,
    pub counter_value: i32,
    pub watermark_text: String,
    pub active_annotation_bounds: Rect,
    pub counter_arrow_min_drag_distance: f64,
    pub magnifier_style: MagnifierStyle,
    pub stamp: Option<StampAnnotation>,
    pub stamp_size: f64,
    pub stamp_opacity: f64,
    pub stamp_min_drag_distance: f64,
}

impl Default for AnnotationCreationContext {
    fn default() -> Self {
        Self {
            properties: AnnotationProperties::default(),
            arrow_style: ArrowStyle::Straight,
            arrow_type: ArrowType::Tapered,
            arrow_bend_direction: ArrowBendDirection::Primary,
            arrow_start_head: ArrowEndpointStyle::None,
            arrow_end_head: ArrowEndpointStyle::Arrow,
            blur_type: BlurType::Pixelated,
            counter_value: 1,
            watermark_text: "Snapshotty".to_string(),
            active_annotation_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
            counter_arrow_min_drag_distance: 4.0,
            magnifier_style: MagnifierStyle::default(),
            stamp: Some(StampAnnotation::new(
                StampContent::Sticker(StampSticker::Approved),
                true,
            )),
            stamp_size: 120.0,
            stamp_opacity: 1.0,
            stamp_min_drag_distance: 8.0,
        }
    }
}

pub struct AnnotationFactory;

impl AnnotationFactory {
    pub fn create(
        tool: AnnotationToolType,
        start: Point,
        end: Point,
        path: &[Point],
        ctx: &AnnotationCreationContext,
    ) -> Option<AnnotationItem> {
        let mut props = ctx.properties.clone();
        props.counter_arrow_target = None;

        let mut magnifier_lens: Option<Rect> = None;
        let kind = match tool {
            AnnotationToolType::Rectangle => AnnotationKind::Rectangle,
            AnnotationToolType::FilledRectangle => AnnotationKind::FilledRectangle,
            AnnotationToolType::Oval => AnnotationKind::Oval,
            AnnotationToolType::Arrow => {
                let resolved_style = if ctx.arrow_bend_direction == ArrowBendDirection::Alternate {
                    match ctx.arrow_style {
                        ArrowStyle::CurvedRight => ArrowStyle::CurvedLeft,
                        ArrowStyle::CurvedLeft => ArrowStyle::CurvedRight,
                        ArrowStyle::Straight => ArrowStyle::Straight,
                    }
                } else {
                    ctx.arrow_style
                };
                AnnotationKind::Arrow(ArrowGeometry::new(
                    start,
                    end,
                    resolved_style,
                    None,
                    ctx.arrow_type,
                    ctx.arrow_start_head,
                    ctx.arrow_end_head,
                ))
            }
            AnnotationToolType::Line => AnnotationKind::Line { start, end },
            AnnotationToolType::Pencil => {
                if path.len() <= 1 {
                    return None;
                }
                AnnotationKind::Path(path.to_vec())
            }
            AnnotationToolType::Highlighter => {
                if path.len() <= 1 {
                    return None;
                }
                AnnotationKind::Highlight(normalized_highlighter_path(path, props.stroke_width))
            }
            AnnotationToolType::Blur => AnnotationKind::Blur(ctx.blur_type),
            AnnotationToolType::Spotlight => {
                if (end.x - start.x).abs() < 8.0 || (end.y - start.y).abs() < 8.0 {
                    return None;
                }
                AnnotationKind::Spotlight
            }
            AnnotationToolType::Counter => AnnotationKind::Counter(ctx.counter_value),
            AnnotationToolType::Watermark => {
                let text = ctx.watermark_text.trim();
                AnnotationKind::Watermark(if text.is_empty() {
                    "Snapshotty".to_string()
                } else {
                    text.to_string()
                })
            }
            AnnotationToolType::Magnifier => {
                let is_drag = start.distance_to(end) >= ctx.counter_arrow_min_drag_distance;
                let (lens, geom) = MagnifierGeometry::creation(
                    start,
                    end,
                    is_drag,
                    &ctx.magnifier_style,
                    ctx.active_annotation_bounds,
                );
                magnifier_lens = Some(lens);
                AnnotationKind::Magnifier(geom)
            }
            AnnotationToolType::Stamp => {
                let stamp = ctx.stamp.clone()?;
                props.opacity = ctx.stamp_opacity;
                props.rotation_degrees = 0.0;
                AnnotationKind::Stamp(stamp)
            }
            AnnotationToolType::Selection
            | AnnotationToolType::Crop
            | AnnotationToolType::CutOut
            | AnnotationToolType::Text
            | AnnotationToolType::Measure
            | AnnotationToolType::Mockup => return None,
        };

        let bounds = match &kind {
            AnnotationKind::Arrow(g) => g.bounds(),
            AnnotationKind::Counter(_) => {
                let d = AnnotationProperties::counter_diameter(props.stroke_width);
                Rect::new(start.x - d * 0.5, start.y - d * 0.5, d, d)
            }
            AnnotationKind::Watermark(_) => {
                let drawn = Rect::from_points(start, end);
                watermark_bounds(drawn, start, ctx.active_annotation_bounds)
            }
            AnnotationKind::Magnifier(_) => magnifier_lens.unwrap_or(Rect::ZERO),
            AnnotationKind::Stamp(stamp) => stamp_bounds(
                &stamp.content,
                start,
                end,
                ctx.stamp_size,
                ctx.stamp_min_drag_distance,
            ),
            AnnotationKind::Highlight(pts) | AnnotationKind::Path(pts) => normalized_bounds(
                bounds_of_points(pts).unwrap_or_else(|| Rect::from_points(start, end)),
                1.0,
            ),
            _ => Rect::from_points(start, end),
        };

        let mut item = AnnotationItem::new(kind, bounds, props);
        if matches!(item.kind, AnnotationKind::Counter(_))
            && start.distance_to(end) >= ctx.counter_arrow_min_drag_distance
        {
            item.properties.counter_arrow_target = item.normalized_counter_arrow_target(Some(end));
        }
        Some(item)
    }
}

fn stamp_bounds(
    content: &StampContent,
    start: Point,
    end: Point,
    default_size: f64,
    min_drag_dist: f64,
) -> Rect {
    if start.distance_to(end) < min_drag_dist {
        return StampAnnotation::bounds_for_size(content, default_size, start);
    }
    let dragged = Rect::new(
        start.x.min(end.x),
        start.y.min(end.y),
        (end.x - start.x).abs().max(1.0),
        (end.y - start.y).abs().max(1.0),
    );
    let fitted = aspect_fit_rect(content.aspect_ratio(), dragged);
    Rect::new(
        if end.x >= start.x {
            start.x
        } else {
            start.x - fitted.width
        },
        if end.y >= start.y {
            start.y
        } else {
            start.y - fitted.height
        },
        fitted.width,
        fitted.height,
    )
}

fn watermark_bounds(drawn: Rect, center: Point, canvas: Rect) -> Rect {
    if drawn.width >= 24.0 && drawn.height >= 24.0 {
        return drawn.standardized();
    }
    let w = (canvas.width * 0.42).max(220.0).min(canvas.width.max(1.0));
    let h = (canvas.height * 0.18).max(72.0).min(canvas.height.max(1.0));
    let x = (center.x - w * 0.5).clamp(canvas.min_x(), (canvas.max_x() - w).max(canvas.min_x()));
    let y = (center.y - h * 0.5).clamp(canvas.min_y(), (canvas.max_y() - h).max(canvas.min_y()));
    Rect::new(x, y, w, h)
}

fn normalized_highlighter_path(path: &[Point], stroke_width: f64) -> Vec<Point> {
    if path.len() <= 2 {
        return path.to_vec();
    }
    let first = path[0];
    let last = path[path.len() - 1];
    let dx = last.x - first.x;
    let dy = last.y - first.y;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 24.0 || dx.abs() < 24.0 {
        return path.to_vec();
    }
    let angle = dy.atan2(dx).abs();
    let angle_from_h = angle.min((std::f64::consts::PI - angle).abs());
    if angle_from_h > 10.0f64.to_radians() {
        return path.to_vec();
    }
    let mut min_y = f64::MAX;
    let mut max_y = f64::MIN;
    let mut min_x = f64::MAX;
    let mut max_x = f64::MIN;
    let mut ys = Vec::with_capacity(path.len());
    for p in path {
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        ys.push(p.y);
    }
    let max_v_range = (stroke_width * 3.0 * 0.6).max(8.0);
    if max_y - min_y > max_v_range || max_x - min_x < 24.0 {
        return path.to_vec();
    }
    ys.sort_by(|a, b| a.total_cmp(b));
    let mid = ys.len() / 2;
    let y = if ys.len().is_multiple_of(2) {
        (ys[mid - 1] + ys[mid]) * 0.5
    } else {
        ys[mid]
    };
    vec![Point::new(min_x, y), Point::new(max_x, y)]
}

// =============================================================================
// Shared Geometry Helpers
// =============================================================================

pub(crate) fn bounds_of_points(points: &[Point]) -> Option<Rect> {
    let first = points.first()?;
    let mut min_x = first.x;
    let mut max_x = first.x;
    let mut min_y = first.y;
    let mut max_y = first.y;
    for p in points.iter().skip(1) {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    Some(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y).standardized())
}

pub(crate) fn normalized_bounds(rect: Rect, min_dim: f64) -> Rect {
    let mut norm = rect.standardized();
    if norm.width < min_dim {
        norm.x -= (min_dim - norm.width) * 0.5;
        norm.width = min_dim;
    }
    if norm.height < min_dim {
        norm.y -= (min_dim - norm.height) * 0.5;
        norm.height = min_dim;
    }
    norm
}

pub(crate) fn remap_point(pt: Point, old_bounds: Rect, new_bounds: Rect) -> Point {
    Point::new(
        remap_coord(
            pt.x,
            old_bounds.min_x(),
            old_bounds.width,
            new_bounds.min_x(),
            new_bounds.width,
        ),
        remap_coord(
            pt.y,
            old_bounds.min_y(),
            old_bounds.height,
            new_bounds.min_y(),
            new_bounds.height,
        ),
    )
}

fn remap_coord(val: f64, old_min: f64, old_size: f64, new_min: f64, new_size: f64) -> f64 {
    if old_size == 0.0 {
        new_min + new_size * 0.5
    } else {
        new_min + ((val - old_min) / old_size) * new_size
    }
}

pub(crate) fn point_in_ellipse(pt: Point, rect: Rect) -> bool {
    let rx = rect.width * 0.5;
    let ry = rect.height * 0.5;
    if rx <= 0.0 || ry <= 0.0 {
        return false;
    }
    let c = rect.center();
    let dx = (pt.x - c.x) / rx;
    let dy = (pt.y - c.y) / ry;
    (dx * dx + dy * dy) <= 1.0
}

pub(crate) fn point_in_rounded_rect(pt: Point, rect: Rect, radius: f64) -> bool {
    let rect = rect.standardized();
    if !rect.contains_point(pt) {
        return false;
    }
    let r = radius.clamp(0.0, rect.width.min(rect.height) * 0.5);
    if r <= 0.0 {
        return true;
    }
    let inner_min_x = rect.min_x() + r;
    let inner_max_x = rect.max_x() - r;
    let inner_min_y = rect.min_y() + r;
    let inner_max_y = rect.max_y() - r;
    let cx = if pt.x < inner_min_x {
        inner_min_x
    } else if pt.x > inner_max_x {
        inner_max_x
    } else {
        return true;
    };
    let cy = if pt.y < inner_min_y {
        inner_min_y
    } else if pt.y > inner_max_y {
        inner_max_y
    } else {
        return true;
    };
    (pt.x - cx).powi(2) + (pt.y - cy).powi(2) <= r * r
}

pub(crate) fn distance_to_segment(pt: Point, start: Point, end: Point) -> f64 {
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 0.0 {
        return pt.distance_to(start);
    }
    let t = (((pt.x - start.x) * dx + (pt.y - start.y) * dy) / len_sq).clamp(0.0, 1.0);
    let px = start.x + t * dx;
    let py = start.y + t * dy;
    pt.distance_to(Point::new(px, py))
}

pub(crate) fn distance_to_polyline(pt: Point, pts: &[Point]) -> f64 {
    if pts.len() < 2 {
        return pts
            .first()
            .map(|p| pt.distance_to(*p))
            .unwrap_or(f64::INFINITY);
    }
    let mut min_d = f64::INFINITY;
    for pair in pts.windows(2) {
        min_d = min_d.min(distance_to_segment(pt, pair[0], pair[1]));
    }
    min_d
}

// =============================================================================
// Annotate Color Palette Store & Searchable Emoji Catalog
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AnnotateColorRole {
    AnnotationStroke,
    AnnotationFill,
    TextBackground,
}

impl AnnotateColorRole {
    pub const ALL: [Self; 3] = [
        Self::AnnotationStroke,
        Self::AnnotationFill,
        Self::TextBackground,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AnnotationStroke => "annotationStroke",
            Self::AnnotationFill => "annotationFill",
            Self::TextBackground => "textBackground",
        }
    }

    pub fn from_str_value(raw: &str) -> Option<Self> {
        match raw.trim() {
            "annotationStroke" | "annotation_stroke" | "stroke" => Some(Self::AnnotationStroke),
            "annotationFill" | "annotation_fill" | "fill" => Some(Self::AnnotationFill),
            "textBackground" | "text_background" | "textBg" => Some(Self::TextBackground),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AnnotateColorPaletteStore {
    pub custom_colors: Vec<Color>,
    pub favorite_colors_by_role: std::collections::HashMap<AnnotateColorRole, Vec<Color>>,
}

impl AnnotateColorPaletteStore {
    pub const MAXIMUM_CUSTOM_COLOR_COUNT: usize = 16;
    pub const MAXIMUM_FAVORITE_COUNT: usize = 8;

    pub fn from_preferences(
        custom_hex: &[String],
        favorites_by_role: &std::collections::BTreeMap<String, Vec<String>>,
    ) -> Self {
        let mut store = Self::default();
        for hex in custom_hex {
            if let Some(c) = Color::from_hex_str(hex) {
                store.add_color(c);
            }
        }
        for (role_key, hexes) in favorites_by_role {
            if let Some(role) = AnnotateColorRole::from_str_value(role_key) {
                for hex in hexes {
                    if let Some(c) = Color::from_hex_str(hex) {
                        store.add_favorite(c, role);
                    }
                }
            }
        }
        store
    }

    pub fn to_preferences(&self) -> (Vec<String>, std::collections::BTreeMap<String, Vec<String>>) {
        let custom = self
            .custom_colors
            .iter()
            .map(|c| c.to_hex_alpha())
            .collect();
        let mut favs = std::collections::BTreeMap::new();
        for (role, colors) in &self.favorite_colors_by_role {
            if !colors.is_empty() {
                favs.insert(
                    role.as_str().to_string(),
                    colors.iter().map(|c| c.to_hex_alpha()).collect(),
                );
            }
        }
        (custom, favs)
    }

    pub fn add_color(&mut self, color: Color) {
        if color.a <= 0.001 {
            return;
        }
        if self
            .custom_colors
            .iter()
            .any(|existing| Self::approx_eq(*existing, color))
        {
            return;
        }
        self.custom_colors.push(color);
        if self.custom_colors.len() > Self::MAXIMUM_CUSTOM_COLOR_COUNT {
            let overflow = self.custom_colors.len() - Self::MAXIMUM_CUSTOM_COLOR_COUNT;
            self.custom_colors.drain(0..overflow);
        }
    }

    pub fn remove_color(&mut self, color: Color) {
        self.custom_colors
            .retain(|existing| !Self::approx_eq(*existing, color));
    }

    pub fn add_favorite(&mut self, color: Color, role: AnnotateColorRole) {
        if color.a <= 0.001 {
            return;
        }
        let list = self.favorite_colors_by_role.entry(role).or_default();
        if list
            .iter()
            .any(|existing| Self::approx_eq(*existing, color))
        {
            return;
        }
        list.push(color);
        if list.len() > Self::MAXIMUM_FAVORITE_COUNT {
            let overflow = list.len() - Self::MAXIMUM_FAVORITE_COUNT;
            list.drain(0..overflow);
        }
    }

    pub fn remove_favorite(&mut self, color: Color, role: AnnotateColorRole) {
        if let Some(list) = self.favorite_colors_by_role.get_mut(&role) {
            list.retain(|existing| !Self::approx_eq(*existing, color));
            if list.is_empty() {
                self.favorite_colors_by_role.remove(&role);
            }
        }
    }

    pub fn favorites_for(&self, role: AnnotateColorRole) -> &[Color] {
        self.favorite_colors_by_role
            .get(&role)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn approx_eq(a: Color, b: Color) -> bool {
        (a.r - b.r).abs() <= 0.004
            && (a.g - b.g).abs() <= 0.004
            && (a.b - b.b).abs() <= 0.004
            && (a.a - b.a).abs() <= 0.004
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmojiEntry {
    pub glyph: &'static str,
    pub keywords: &'static str,
    pub category: &'static str,
}

pub struct AnnotateEmojiCatalog;

impl AnnotateEmojiCatalog {
    pub const CATEGORIES: [&'static str; 4] = ["Callouts", "Status", "Objects", "Reactions"];

    pub const ENTRIES: &'static [EmojiEntry] = &[
        EmojiEntry {
            glyph: "👉",
            keywords: "point right finger callout",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "👆",
            keywords: "point up finger callout",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "👇",
            keywords: "point down finger callout",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "⭐",
            keywords: "star favorite highlight",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "✨",
            keywords: "sparkles magic new ai",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "💡",
            keywords: "idea bulb tip hint",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "🎯",
            keywords: "target bullseye focus",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "📌",
            keywords: "pin note bookmark",
            category: "Callouts",
        },
        EmojiEntry {
            glyph: "✅",
            keywords: "check ok done pass success",
            category: "Status",
        },
        EmojiEntry {
            glyph: "❌",
            keywords: "cross error wrong fail cancel",
            category: "Status",
        },
        EmojiEntry {
            glyph: "⚠️",
            keywords: "warning alert caution",
            category: "Status",
        },
        EmojiEntry {
            glyph: "🚫",
            keywords: "prohibited blocked stop no",
            category: "Status",
        },
        EmojiEntry {
            glyph: "🔒",
            keywords: "lock private security secret",
            category: "Status",
        },
        EmojiEntry {
            glyph: "🚀",
            keywords: "rocket launch ship fast",
            category: "Objects",
        },
        EmojiEntry {
            glyph: "🐛",
            keywords: "bug issue defect",
            category: "Objects",
        },
        EmojiEntry {
            glyph: "🔥",
            keywords: "fire hot urgent flame",
            category: "Reactions",
        },
        EmojiEntry {
            glyph: "❤️",
            keywords: "heart love like",
            category: "Reactions",
        },
        EmojiEntry {
            glyph: "👍",
            keywords: "thumbs up approve lgtm",
            category: "Reactions",
        },
        EmojiEntry {
            glyph: "👀",
            keywords: "eyes look review inspect",
            category: "Reactions",
        },
        EmojiEntry {
            glyph: "🎉",
            keywords: "party celebrate congrats",
            category: "Reactions",
        },
    ];

    pub fn search(query: &str) -> Vec<&'static EmojiEntry> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Self::ENTRIES.iter().collect();
        }
        Self::ENTRIES
            .iter()
            .filter(|e| {
                e.glyph.contains(&q)
                    || e.keywords.to_ascii_lowercase().contains(&q)
                    || e.category.to_ascii_lowercase().contains(&q)
            })
            .collect()
    }
}

#[cfg(test)]
mod palette_and_emoji_tests {
    use super::*;

    #[test]
    fn custom_and_favorite_colors_preserve_order_dedupe_reject_clear_and_cap() {
        let mut store = AnnotateColorPaletteStore::default();
        store.add_color(Color::rgba(0.0, 0.0, 0.0, 0.0));
        assert!(store.custom_colors.is_empty());

        let c1 = Color::rgba(0.95, 0.12, 0.18, 1.0);
        let c2 = Color::rgba(0.10, 0.45, 0.90, 0.6);
        store.add_color(c1);
        store.add_color(c2);
        store.add_color(c1);
        assert_eq!(store.custom_colors.len(), 2);
        assert_eq!(store.custom_colors[0], c1);
        assert_eq!(store.custom_colors[1], c2);

        store.remove_color(c1);
        assert_eq!(store.custom_colors, vec![c2]);

        let total = AnnotateColorPaletteStore::MAXIMUM_CUSTOM_COLOR_COUNT + 4;
        let mut cap_store = AnnotateColorPaletteStore::default();
        for i in 0..total {
            let v = (i as f64) / (total as f64);
            cap_store.add_color(Color::rgb(v, 0.4, 0.8));
        }
        assert_eq!(
            cap_store.custom_colors.len(),
            AnnotateColorPaletteStore::MAXIMUM_CUSTOM_COLOR_COUNT
        );

        cap_store.add_favorite(c1, AnnotateColorRole::AnnotationStroke);
        cap_store.add_favorite(c2, AnnotateColorRole::AnnotationFill);
        assert_eq!(
            cap_store
                .favorites_for(AnnotateColorRole::AnnotationStroke)
                .len(),
            1
        );
        assert!(
            cap_store
                .favorites_for(AnnotateColorRole::TextBackground)
                .is_empty()
        );

        let (hexes, fav_map) = cap_store.to_preferences();
        let reloaded = AnnotateColorPaletteStore::from_preferences(&hexes, &fav_map);
        assert_eq!(reloaded.custom_colors.len(), cap_store.custom_colors.len());
        assert_eq!(
            reloaded
                .favorites_for(AnnotateColorRole::AnnotationStroke)
                .len(),
            1
        );

        assert!(!AnnotateEmojiCatalog::search("bug").is_empty());
        assert_eq!(
            AnnotateEmojiCatalog::search("").len(),
            AnnotateEmojiCatalog::ENTRIES.len()
        );
    }
}
