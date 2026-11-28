//! Screen Ruler data models, pixel geometry, measurement values, and text formatting.

use serde::{Deserialize, Serialize};

/// Which directions a span measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MeasureAxis {
    Both,
    Horizontal,
    Vertical,
}

/// Display unit for formatted measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MeasureUnit {
    /// Logical points (pixels divided by the display's backing scale).
    Points,
    /// Physical display pixels.
    Pixels,
}

impl MeasureUnit {
    /// Unit suffix appended in copy output (`"pt"` or `"px"`).
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Points => "pt",
            Self::Pixels => "px",
        }
    }

    /// Returns the opposite unit.
    pub fn toggled(self) -> Self {
        match self {
            Self::Points => Self::Pixels,
            Self::Pixels => Self::Points,
        }
    }
}

/// A pixel in an image, top-left origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MeasurePixel {
    pub x: i32,
    pub y: i32,
}

impl MeasurePixel {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

/// Inclusive pixel rectangle, top-left origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeasurePixelRect {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
}

impl MeasurePixelRect {
    pub fn new(min_x: i32, min_y: i32, max_x: i32, max_y: i32) -> Self {
        Self {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    /// The rectangle spanned by two corner pixels in any order.
    pub fn from_corners(a: MeasurePixel, b: MeasurePixel) -> Self {
        Self {
            min_x: a.x.min(b.x),
            min_y: a.y.min(b.y),
            max_x: a.x.max(b.x),
            max_y: a.y.max(b.y),
        }
    }

    /// Inclusive pixel width.
    pub fn width(&self) -> i32 {
        self.max_x - self.min_x + 1
    }

    /// Inclusive pixel height.
    pub fn height(&self) -> i32 {
        self.max_y - self.min_y + 1
    }
}

/// The run of matching pixels around `origin`. `left`...`right` and `top`...`bottom` are the
/// last pixels that still match the origin color, so lengths are inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MeasureSpan {
    pub origin: MeasurePixel,
    pub axis: MeasureAxis,
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl MeasureSpan {
    pub fn new(
        origin: MeasurePixel,
        axis: MeasureAxis,
        left: i32,
        right: i32,
        top: i32,
        bottom: i32,
    ) -> Self {
        Self {
            origin,
            axis,
            left,
            right,
            top,
            bottom,
        }
    }

    /// Horizontal span length in pixels, or `None` when locked to vertical.
    pub fn width(&self) -> Option<i32> {
        if self.axis == MeasureAxis::Vertical {
            None
        } else {
            Some(self.right - self.left + 1)
        }
    }

    /// Vertical span length in pixels, or `None` when locked to horizontal.
    pub fn height(&self) -> Option<i32> {
        if self.axis == MeasureAxis::Horizontal {
            None
        } else {
            Some(self.bottom - self.top + 1)
        }
    }
}

/// Either an edge-detected span from a point or a snapped bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelMeasurement {
    Span(MeasureSpan),
    Box(MeasurePixelRect),
}

impl PixelMeasurement {
    pub fn pixel_width(&self) -> Option<i32> {
        match self {
            Self::Span(span) => span.width(),
            Self::Box(rect) => Some(rect.width()),
        }
    }

    pub fn pixel_height(&self) -> Option<i32> {
        match self {
            Self::Span(span) => span.height(),
            Self::Box(rect) => Some(rect.height()),
        }
    }
}

/// Formats pixel measurements as human-readable values, labels, and clipboard strings.
pub struct MeasureFormatter;

impl MeasureFormatter {
    /// Formats `pixels` in `unit`: whole numbers without decimals, otherwise one decimal (`120.5`).
    pub fn value(pixels: i32, scale: f64, unit: MeasureUnit) -> String {
        let amount = match unit {
            MeasureUnit::Pixels => f64::from(pixels),
            MeasureUnit::Points => {
                if scale > 0.0 && scale.is_finite() {
                    f64::from(pixels) / scale
                } else {
                    f64::from(pixels)
                }
            }
        };
        let rounded = (amount * 10.0).round() / 10.0;
        if rounded == rounded.round() {
            format!("{}", rounded as i64)
        } else {
            format!("{rounded:.1}")
        }
    }

    /// Formats `120 × 48`, or a single value when only one axis was measured. Widths convert with
    /// `scale_x`, heights with `scale_y`.
    pub fn label(
        measurement: PixelMeasurement,
        scale_x: f64,
        scale_y: f64,
        unit: MeasureUnit,
    ) -> String {
        let w = measurement
            .pixel_width()
            .map(|px| Self::value(px, scale_x, unit));
        let h = measurement
            .pixel_height()
            .map(|px| Self::value(px, scale_y, unit));
        match (w, h) {
            (Some(w), Some(h)) => format!("{w} × {h}"),
            (Some(w), None) => w,
            (None, Some(h)) => h,
            (None, None) => String::new(),
        }
    }

    /// Convenience wrapper for uniform X/Y display scale.
    pub fn label_uniform(measurement: PixelMeasurement, scale: f64, unit: MeasureUnit) -> String {
        Self::label(measurement, scale, scale, unit)
    }

    /// Formats the clipboard string: the label plus its unit, e.g. `120 × 48 pt`.
    pub fn copy_text(
        measurement: PixelMeasurement,
        scale_x: f64,
        scale_y: f64,
        unit: MeasureUnit,
    ) -> String {
        format!(
            "{} {}",
            Self::label(measurement, scale_x, scale_y, unit),
            unit.suffix()
        )
    }

    /// Convenience wrapper for uniform X/Y display scale.
    pub fn copy_text_uniform(
        measurement: PixelMeasurement,
        scale: f64,
        unit: MeasureUnit,
    ) -> String {
        Self::copy_text(measurement, scale, scale, unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_suffix_and_toggle() {
        assert_eq!(MeasureUnit::Points.suffix(), "pt");
        assert_eq!(MeasureUnit::Pixels.suffix(), "px");
        assert_eq!(MeasureUnit::Points.toggled(), MeasureUnit::Pixels);
        assert_eq!(MeasureUnit::Pixels.toggled(), MeasureUnit::Points);
    }

    #[test]
    fn pixel_rect_normalizes_corners_and_dimensions() {
        let rect =
            MeasurePixelRect::from_corners(MeasurePixel::new(10, 40), MeasurePixel::new(3, 5));
        assert_eq!(rect, MeasurePixelRect::new(3, 5, 10, 40));
        assert_eq!(rect.width(), 8);
        assert_eq!(rect.height(), 36);
    }

    #[test]
    fn span_axis_dimensions() {
        let both = MeasureSpan::new(MeasurePixel::new(5, 5), MeasureAxis::Both, 1, 10, 2, 8);
        assert_eq!(both.width(), Some(10));
        assert_eq!(both.height(), Some(7));

        let horiz = MeasureSpan::new(
            MeasurePixel::new(5, 5),
            MeasureAxis::Horizontal,
            1,
            10,
            5,
            5,
        );
        assert_eq!(horiz.width(), Some(10));
        assert_eq!(horiz.height(), None);

        let vert = MeasureSpan::new(MeasurePixel::new(5, 5), MeasureAxis::Vertical, 5, 5, 2, 8);
        assert_eq!(vert.width(), None);
        assert_eq!(vert.height(), Some(7));
    }

    #[test]
    fn formatter_points_and_pixels() {
        assert_eq!(
            MeasureFormatter::value(240, 2.0, MeasureUnit::Points),
            "120"
        );
        assert_eq!(
            MeasureFormatter::value(241, 2.0, MeasureUnit::Points),
            "120.5"
        );
        assert_eq!(
            MeasureFormatter::value(241, 2.0, MeasureUnit::Pixels),
            "241"
        );
        assert_eq!(MeasureFormatter::value(37, 1.0, MeasureUnit::Points), "37");
        assert_eq!(MeasureFormatter::value(10, 0.0, MeasureUnit::Points), "10");
        assert_eq!(MeasureFormatter::value(1, 3.0, MeasureUnit::Points), "0.3");
        assert_eq!(
            MeasureFormatter::value(299, 300.0, MeasureUnit::Points),
            "1"
        );
    }

    #[test]
    fn formatter_label_and_copy_text() {
        let box_m = PixelMeasurement::Box(MeasurePixelRect::new(0, 0, 239, 95));
        assert_eq!(
            MeasureFormatter::label(box_m, 2.0, 2.0, MeasureUnit::Points),
            "120 × 48"
        );
        assert_eq!(
            MeasureFormatter::copy_text(box_m, 2.0, 2.0, MeasureUnit::Pixels),
            "240 × 96 px"
        );

        let horizontal = PixelMeasurement::Span(MeasureSpan::new(
            MeasurePixel::new(0, 0),
            MeasureAxis::Horizontal,
            0,
            99,
            0,
            0,
        ));
        assert_eq!(
            MeasureFormatter::copy_text_uniform(horizontal, 2.0, MeasureUnit::Points),
            "50 pt"
        );

        let asymmetric = PixelMeasurement::Box(MeasurePixelRect::new(0, 0, 199, 149));
        assert_eq!(
            MeasureFormatter::label(asymmetric, 2.0, 1.0, MeasureUnit::Points),
            "100 × 150"
        );
    }
}
