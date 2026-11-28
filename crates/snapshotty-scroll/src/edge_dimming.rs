use image::RgbaImage;

/// 8-bit luma plane of a frame for fast row and column comparisons.
/// Row 0 is the top row of the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LumaPlane {
    pub width: usize,
    pub height: usize,
    pixels: Vec<u8>,
}

impl LumaPlane {
    pub fn new(width: usize, height: usize, pixels: Vec<u8>) -> Self {
        debug_assert_eq!(pixels.len(), width * height);
        Self {
            width,
            height,
            pixels,
        }
    }

    /// Builds a luma plane from an RGBA byte buffer using ITU-R BT.601 weights
    /// (`(r * 299 + g * 587 + b * 114) / 1000`).
    pub fn from_rgba(
        rgba_pixels: &[u8],
        width: usize,
        height: usize,
        bytes_per_row: usize,
    ) -> Self {
        let mut luma = vec![0u8; width * height];
        for y in 0..height {
            let source_row = y * bytes_per_row;
            let dest_row = y * width;
            for x in 0..width {
                let idx = source_row + x * 4;
                let value = (u32::from(rgba_pixels[idx]) * 299
                    + u32::from(rgba_pixels[idx + 1]) * 587
                    + u32::from(rgba_pixels[idx + 2]) * 114)
                    / 1000;
                luma[dest_row + x] = value as u8;
            }
        }
        Self::new(width, height, luma)
    }

    pub fn from_rgba_image(image: &RgbaImage) -> Option<Self> {
        let width = image.width() as usize;
        let height = image.height() as usize;
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self::from_rgba(image.as_raw(), width, height, width * 4))
    }

    #[inline]
    pub fn value(&self, x: usize, y: usize) -> i32 {
        if x < self.width && y < self.height {
            i32::from(self.pixels[y * self.width + x])
        } else {
            0
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.pixels
    }
}

/// Measures how deep a page fades or dims content near the bottom edge of a
/// scrolling viewport across the first 8 moving frame pairs, so stitched strips
/// can be cut from above that band.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrollingCaptureEdgeDimmingDetector {
    measured_dimmed_depth: Option<usize>,
    measurement_count: usize,
}

impl ScrollingCaptureEdgeDimmingDetector {
    /// Mean luma difference above which a row counts as drawn differently.
    pub const DIFFERENCE_THRESHOLD: f64 = 5.0;
    /// Contrast a sample needs along its row before it says anything.
    pub const CONTRAST_FLOOR: i32 = 12;
    /// Contrasty samples a row needs before it can be judged.
    pub const MINIMUM_CONTRASTY_SAMPLES: usize = 6;
    /// Undimmed rows tolerated inside the band before it is considered finished.
    pub const MAXIMUM_GAP_ROWS: usize = 60;
    /// Minimum tail clearance kept even on pages with no measured fade.
    pub const MINIMUM_EDGE_CLEARANCE: usize = 80;
    /// Margin added to the measured fade depth.
    pub const EDGE_CLEARANCE_MARGIN: usize = 60;
    /// Minimum scroll movement (px) required for a pair to measure edge fade.
    pub const MINIMUM_MEASUREMENT_DELTA: usize = 8;
    /// Number of moving pairs after which the fade depth measurement freezes.
    pub const MAXIMUM_MEASUREMENTS: usize = 8;
    /// Default fraction of frame height searched upward from content bottom.
    pub const DEFAULT_MAXIMUM_FRACTION: f64 = 0.4;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn measured_dimmed_depth(&self) -> Option<usize> {
        self.measured_dimmed_depth
    }

    pub fn measurement_count(&self) -> usize {
        self.measurement_count
    }

    pub fn is_settled(&self) -> bool {
        self.measurement_count >= Self::MAXIMUM_MEASUREMENTS
    }

    /// Observes a frame pair that moved by `delta_y` pixels during one of the
    /// first 8 moving pairs and updates the tracked maximum fade depth.
    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &mut self,
        previous: &LumaPlane,
        current: &LumaPlane,
        delta_y: usize,
        header_height: usize,
        footer_height: usize,
        x_start: usize,
        x_end: Option<usize>,
    ) -> Option<usize> {
        if self.measurement_count >= Self::MAXIMUM_MEASUREMENTS
            || delta_y < Self::MINIMUM_MEASUREMENT_DELTA
        {
            return None;
        }
        let depth = Self::dimmed_depth(
            previous,
            current,
            delta_y,
            header_height,
            footer_height,
            x_start,
            x_end,
            Self::DEFAULT_MAXIMUM_FRACTION,
        )?;
        self.measurement_count += 1;
        self.measured_dimmed_depth = Some(self.measured_dimmed_depth.unwrap_or(0).max(depth));
        Some(depth)
    }

    /// Rows the uncommitted tail must be carried clear of the bottom edge before
    /// it is committed: `(fade_depth + 60).clamp(80, content_height / 3)`.
    /// Returns `0` when `content_height == 0`, and caps at `content_height / 3`
    /// when the content area is very short.
    pub fn edge_clearance(&self, content_height: usize) -> usize {
        Self::edge_clearance_for_depth(self.measured_dimmed_depth, content_height)
    }

    pub fn edge_clearance_for_depth(measured_depth: Option<usize>, content_height: usize) -> usize {
        if content_height == 0 {
            return 0;
        }
        let measured = measured_depth.unwrap_or(0) + Self::EDGE_CLEARANCE_MARGIN;
        measured
            .max(Self::MINIMUM_EDGE_CLEARANCE)
            .min(content_height / 3)
    }

    /// Effective footer height during offset verification so faded rows near the
    /// bottom are excluded from mismatching the true offset.
    pub fn verification_footer(
        &self,
        footer_height: usize,
        header_height: usize,
        frame_height: usize,
    ) -> usize {
        let Some(depth) = self.measured_dimmed_depth else {
            return footer_height;
        };
        if depth == 0 {
            return footer_height;
        }
        let usable_height = frame_height.saturating_sub(header_height + footer_height);
        if usable_height == 0 {
            return footer_height;
        }
        footer_height + depth.min(usable_height / 3)
    }

    /// Measures how many rows above the bottom of the content area in `previous`
    /// were drawn differently when carried `offset` rows higher in `current`.
    #[allow(clippy::too_many_arguments)]
    pub fn dimmed_depth(
        previous: &LumaPlane,
        current: &LumaPlane,
        offset: usize,
        header_height: usize,
        footer_height: usize,
        x_start: usize,
        x_end: Option<usize>,
        maximum_fraction: f64,
    ) -> Option<usize> {
        if offset == 0 || previous.width != current.width || previous.height != current.height {
            return None;
        }

        let column_start = x_start.min(previous.width);
        let column_end = x_end.unwrap_or(previous.width).min(previous.width);
        let column_span = column_end.saturating_sub(column_start);
        if column_span <= 1 {
            return None;
        }

        let bottom = previous.height.saturating_sub(footer_height);
        let max_by_fraction = (previous.height as f64 * maximum_fraction) as usize;
        let max_by_span = bottom.saturating_sub(header_height).saturating_sub(offset);
        let limit = max_by_fraction.min(max_by_span);
        if limit == 0 {
            return None;
        }

        let column_step = (column_span / 80).max(1);
        let mut depth = 0usize;
        let mut gap = 0usize;

        for rows_up in 0..limit {
            let row_in_prev = bottom - 1 - rows_up;
            let Some(matching_row) = row_in_prev.checked_sub(offset) else {
                continue;
            };
            if matching_row < header_height {
                continue;
            }

            let mut contrasty = 0usize;
            let mut total = 0i64;
            let mut column = column_start;
            while column < column_end {
                let value = previous.value(column, row_in_prev);
                let neighbour =
                    previous.value((column + column_step).min(column_end - 1), row_in_prev);
                if (value - neighbour).abs() >= Self::CONTRAST_FLOOR {
                    contrasty += 1;
                    total += i64::from((value - current.value(column, matching_row)).abs());
                }
                column += column_step;
            }

            if contrasty < Self::MINIMUM_CONTRASTY_SAMPLES {
                continue;
            }

            let mean_diff = (total as f64) / (contrasty as f64);
            if mean_diff > Self::DIFFERENCE_THRESHOLD {
                depth = rows_up + 1;
                gap = 0;
            } else {
                gap += 1;
                if gap > Self::MAXIMUM_GAP_ROWS {
                    return Some(depth);
                }
            }
        }

        Some(depth)
    }
}
