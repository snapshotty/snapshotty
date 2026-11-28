//! Screen Ruler edge finding.
//!
//! Both hover spans and drag boxes run one 1D edge finder along rows or columns:
//!
//! - A pixel is compared with a running reference (mean of the last few matched pixels), not
//!   with the starting pixel, so slow drifts — window gradients, the soft tail of a shadow —
//!   never read as an edge.
//! - The threshold adapts to the local noise (trimmed mean neighbor difference), so material
//!   noise is ignored while low-contrast edges on flat UI (Δ4) are still found.
//! - Once a pixel deviates, the transition is examined as a whole: the sharpest step in it is
//!   the edge, and a transition with no step clearly sharper than its slope (a shadow ramp)
//!   is not an edge at all.
//! - The anti-aliased pixel at the edge is counted on whichever side covers most of it.

use crate::models::{MeasureAxis, MeasurePixel, MeasurePixelRect, MeasureSpan};
use crate::raster::MeasureRaster;
use std::ops::RangeInclusive;

/// 1D edge-detection engine for point spans and box snapping.
pub struct MeasureEdgeScanner;

impl MeasureEdgeScanner {
    /// Smallest step (0–255, largest channel difference) treated as an edge on noise-free UI.
    pub const DEFAULT_TOLERANCE: i32 = 3;
    pub const TOLERANCE_RANGE: RangeInclusive<i32> = 0..=64;

    /// The threshold is at least `NOISE_FACTOR * noise + 1`.
    pub const NOISE_FACTOR: f64 = 3.0;
    /// Noise level from which single-pixel deviations need confirmation by the next pixel.
    pub const NOISY_LEVEL: f64 = 0.5;
    /// Share of the smallest neighbor differences averaged into the noise level; the rest are
    /// treated as edges (a hairline near the origin adds two columns of large differences).
    pub const NOISE_TRIM: f64 = 0.7;
    /// Pixels averaged into the running reference.
    pub const REFERENCE_LENGTH: usize = 4;
    /// Longest transition examined for its sharpest step.
    pub const MAX_TRANSITION_LENGTH: usize = 64;
    /// An edge's step must be this many times sharper than the rest of its transition.
    pub const SHARPNESS_RATIO: i32 = 3;

    // MARK: - Span

    /// Measures the matching color span around `origin` along `axis`.
    pub fn span(
        raster: &MeasureRaster,
        origin: MeasurePixel,
        axis: MeasureAxis,
        tolerance: i32,
    ) -> MeasureSpan {
        let x0 = origin.x.clamp(0, raster.width - 1);
        let y0 = origin.y.clamp(0, raster.height - 1);
        let noise = Self::noise_level(raster, x0, y0, 4);
        let mut left = x0;
        let mut right = x0;
        let mut top = y0;
        let mut bottom = y0;

        let finder = EdgeFinder::new(raster, tolerance, noise);
        if axis != MeasureAxis::Vertical {
            left = x0 - finder.extent(x0, y0, -1, 0, x0 + 1);
            right = x0 + finder.extent(x0, y0, 1, 0, raster.width - x0);
        }
        if axis != MeasureAxis::Horizontal {
            top = y0 - finder.extent(x0, y0, 0, -1, y0 + 1);
            bottom = y0 + finder.extent(x0, y0, 0, 1, raster.height - y0);
        }

        MeasureSpan {
            origin: MeasurePixel::new(x0, y0),
            axis,
            left,
            right,
            top,
            bottom,
        }
    }

    // MARK: - Box

    /// Shrinks `rect` to the sharp edges inside it: every row is scanned in from the left and
    /// right border, every column from the top and bottom. Returns `rect` (clamped) unchanged
    /// when nothing inside has a sharp edge, so a box drawn over empty space keeps its size.
    pub fn snap(
        rect: MeasurePixelRect,
        raster: &MeasureRaster,
        tolerance: i32,
    ) -> MeasurePixelRect {
        let r = MeasurePixelRect {
            min_x: rect.min_x.max(0),
            min_y: rect.min_y.max(0),
            max_x: rect.max_x.min(raster.width - 1),
            max_y: rect.max_y.min(raster.height - 1),
        };
        if r.min_x > r.max_x || r.min_y > r.max_y {
            return rect;
        }
        let noise = Self::border_noise_level(r, raster);

        // Each side keeps the outermost edge over all rows (columns), so once one is found, later
        // lines only need scanning up to it (plus a pixel for anti-aliasing): with content in the
        // box this skips most pixels.
        let mut min_x = i32::MAX;
        let mut max_x = i32::MIN;
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;

        let finder = EdgeFinder::new(raster, tolerance, noise);
        for y in r.min_y..=r.max_y {
            let left_limit = if min_x == i32::MAX {
                r.width()
            } else {
                r.width().min(min_x - r.min_x + 2)
            };
            if let Some(from_left) = finder.edge_index(r.min_x, y, 1, 0, left_limit) {
                min_x = min_x.min(r.min_x + from_left);
            } else if left_limit == r.width() {
                // The whole line has no edge, so scanning it back from the right is moot.
                continue;
            }
            let right_limit = if max_x == i32::MIN {
                r.width()
            } else {
                r.width().min(r.max_x - max_x + 2)
            };
            if let Some(from_right) = finder.edge_index(r.max_x, y, -1, 0, right_limit) {
                max_x = max_x.max(r.max_x - from_right);
            }
        }

        for x in r.min_x..=r.max_x {
            let top_limit = if min_y == i32::MAX {
                r.height()
            } else {
                r.height().min(min_y - r.min_y + 2)
            };
            if let Some(from_top) = finder.edge_index(x, r.min_y, 0, 1, top_limit) {
                min_y = min_y.min(r.min_y + from_top);
            } else if top_limit == r.height() {
                continue;
            }
            let bottom_limit = if max_y == i32::MIN {
                r.height()
            } else {
                r.height().min(r.max_y - max_y + 2)
            };
            if let Some(from_bottom) = finder.edge_index(x, r.max_y, 0, -1, bottom_limit) {
                max_y = max_y.max(r.max_y - from_bottom);
            }
        }

        if min_x <= max_x && min_y <= max_y {
            MeasurePixelRect::new(min_x, min_y, max_x, max_y)
        } else {
            r
        }
    }

    // MARK: - Noise

    /// Mean of the smallest 70% largest-channel differences between horizontal neighbors in a
    /// `(2 * radius + 1) × (2 * radius + 1)` window (default `radius = 4` gives 9×9): 0 on flat
    /// UI, a few levels on materials and wallpapers. Edges in the window fall in the discarded 30%.
    pub fn noise_level(raster: &MeasureRaster, x: i32, y: i32, radius: i32) -> f64 {
        if radius <= 0 {
            return 0.0;
        }
        let side = (2 * radius + 1) as usize;
        let mut samples = Vec::with_capacity(side * (2 * radius as usize));
        let y_start = (y - radius).max(0);
        let y_end = (y + radius).min(raster.height - 1);
        for yy in y_start..=y_end {
            let lower = (x - radius).max(0);
            let upper = (x + radius).min(raster.width - 1);
            if lower >= upper {
                continue;
            }
            for xx in (lower + 1)..=upper {
                samples.push(raster.delta(xx, yy, xx - 1, yy));
            }
        }
        trimmed_mean(samples)
    }

    /// Noise along the box border, which the user drew over background.
    pub fn border_noise_level(rect: MeasurePixelRect, raster: &MeasureRaster) -> f64 {
        let r = MeasurePixelRect {
            min_x: rect.min_x.clamp(0, raster.width - 1),
            min_y: rect.min_y.clamp(0, raster.height - 1),
            max_x: rect.max_x.clamp(0, raster.width - 1),
            max_y: rect.max_y.clamp(0, raster.height - 1),
        };
        let mut samples = Vec::new();
        if r.min_x < r.max_x {
            for x in (r.min_x + 1)..=r.max_x {
                samples.push(raster.delta(x, r.min_y, x - 1, r.min_y));
                samples.push(raster.delta(x, r.max_y, x - 1, r.max_y));
            }
        }
        if r.min_y < r.max_y {
            for y in (r.min_y + 1)..=r.max_y {
                samples.push(raster.delta(r.min_x, y, r.min_x, y - 1));
                samples.push(raster.delta(r.max_x, y, r.max_x, y - 1));
            }
        }
        trimmed_mean(samples)
    }
}

fn trimmed_mean(mut values: Vec<i32>) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_unstable();
    let keep = ((values.len() as f64 * MeasureEdgeScanner::NOISE_TRIM) as usize)
        .max(1)
        .min(values.len());
    let sum: i64 = values[..keep].iter().map(|&v| i64::from(v)).sum();
    sum as f64 / keep as f64
}

// MARK: - 1D edge finder

struct EdgeFinder<'a> {
    raster: &'a MeasureRaster,
    pixels: &'a [u8],
    /// Smallest deviation from the reference that starts a transition.
    threshold: i32,
    /// Whether single-pixel deviations need the next pixel to agree.
    is_noisy: bool,
}

impl<'a> EdgeFinder<'a> {
    fn new(raster: &'a MeasureRaster, tolerance: i32, noise: f64) -> Self {
        let noise_threshold = if noise > 0.0 {
            (noise * MeasureEdgeScanner::NOISE_FACTOR).ceil() as i32 + 1
        } else {
            0
        };
        Self {
            raster,
            pixels: raster.pixels(),
            threshold: tolerance.max(noise_threshold),
            is_noisy: noise >= MeasureEdgeScanner::NOISY_LEVEL,
        }
    }

    /// Matched pixels past the start (`0` when the very next pixel is an edge).
    fn extent(&self, x: i32, y: i32, dx: i32, dy: i32, count: i32) -> i32 {
        match self.edge_index(x, y, dx, dy, count) {
            Some(index) => index - 1,
            None => count - 1,
        }
    }

    /// Index (steps from the start pixel) of the first pixel past the edge, or `None` when the
    /// line has no edge. The start pixel itself is index `0` and always matches.
    fn edge_index(&self, x: i32, y: i32, dx: i32, dy: i32, count: i32) -> Option<i32> {
        if count <= 1 {
            return None;
        }
        // On noisy backgrounds each sample averages three pixels across the scan direction:
        // edges crossing the line stay sharp, noise drops by sqrt(3).
        let px = dy;
        let py = dx;
        let width = self.raster.width;
        let height = self.raster.height;
        let row_bytes = self.raster.bytes_per_row as isize;
        let pixels = self.pixels;
        let smooths = self.is_noisy;
        let origin = (y as isize) * row_bytes + (x as isize) * 4;
        let stride = (dy as isize) * row_bytes + (dx as isize) * 4;

        let value = |i: i32, c: usize| -> i32 {
            let center_idx = (origin + (i as isize) * stride + (c as isize)) as usize;
            if !smooths {
                return i32::from(pixels[center_idx]);
            }
            let sx = x + i * dx;
            let sy = y + i * dy;
            let ax = (sx - px).clamp(0, width - 1) as isize;
            let ay = (sy - py).clamp(0, height - 1) as isize;
            let bx = (sx + px).clamp(0, width - 1) as isize;
            let by = (sy + py).clamp(0, height - 1) as isize;
            let a_idx = (ay * row_bytes + ax * 4 + (c as isize)) as usize;
            let b_idx = (by * row_bytes + bx * 4 + (c as isize)) as usize;
            let sum =
                i32::from(pixels[a_idx]) + i32::from(pixels[center_idx]) + i32::from(pixels[b_idx]);
            (sum + 1) / 3
        };

        let mut reference = Reference::new(MeasureEdgeScanner::REFERENCE_LENGTH);
        reference.reset(value(0, 0), value(0, 1), value(0, 2));
        let mut i = 1;
        while i < count {
            let r = value(i, 0);
            let g = value(i, 1);
            let b = value(i, 2);
            if !reference.exceeds(r, g, b, self.threshold) {
                reference.add(r, g, b);
                i += 1;
                continue;
            }
            let (deviation, channel) = reference.deviation(r, g, b);
            let mut starts = deviation > self.threshold;
            if starts && self.is_noisy && deviation <= 2 * self.threshold {
                // A lone noisy pixel: only a transition if the next pixel deviates too.
                starts = i + 1 < count
                    && reference
                        .deviation(value(i + 1, 0), value(i + 1, 1), value(i + 1, 2))
                        .0
                        > self.threshold;
            }
            if !starts {
                reference.add(value(i, 0), value(i, 1), value(i, 2));
                i += 1;
                continue;
            }

            let (edge, end) = self.examine_transition(i, count, channel, &value);
            if let Some(edge) = edge {
                return Some(edge);
            }
            // A soft ramp (shadow, vignette): keep scanning from where it ended.
            i = end.max(i + 1);
            if i < count {
                reference.reset(value(i - 1, 0), value(i - 1, 1), value(i - 1, 2));
            }
        }
        None
    }

    /// Walks the monotonic run that starts at `start` (plus one step back the other way, which
    /// is how a shadow meets the element casting it) and picks its sharpest step.
    fn examine_transition<F>(
        &self,
        start: i32,
        count: i32,
        channel: usize,
        value: &F,
    ) -> (Option<i32>, i32)
    where
        F: Fn(i32, usize) -> i32,
    {
        let direction = if value(start, channel) >= value(start - 1, channel) {
            1
        } else {
            -1
        };
        let mut steps = [(0i32, 0i32); MeasureEdgeScanner::MAX_TRANSITION_LENGTH];
        let mut step_len = 0usize;
        let mut terminal: Option<(i32, i32)> = None;
        let mut j = start;
        while j < count && (j - start) < MeasureEdgeScanner::MAX_TRANSITION_LENGTH as i32 {
            let step = value(j, channel) - value(j - 1, channel);
            if step * direction > 0 {
                steps[step_len] = (j, step.abs());
                step_len += 1;
                j += 1;
                continue;
            }
            if step * direction < 0 && step.abs() > self.threshold {
                terminal = Some((j, step.abs()));
            }
            break;
        }

        // The sharpest step; an anti-aliased edge splits it over two neighboring pixels.
        let mut best_index: Option<usize> = None;
        let mut best_strength = 0i32;
        let mut best_start = 0i32;
        let mut best_end = 0i32;
        for offset in 0..step_len {
            let step = steps[offset];
            let neighbor = if offset + 1 < step_len {
                steps[offset + 1].1
            } else {
                0
            };
            let strength = step.1 + neighbor;
            if strength > best_strength {
                best_strength = strength;
                best_index = Some(offset);
                best_start = step.0;
                best_end = if neighbor > 0 { step.0 + 1 } else { step.0 };
            }
        }

        let paired_count = if best_index.is_some() {
            if best_end > best_start { 2 } else { 1 }
        } else {
            0
        };
        let end = terminal.map(|t| t.0).unwrap_or(j);
        let ratio = MeasureEdgeScanner::SHARPNESS_RATIO;

        // A step is sharp when it towers over the steps right next to it: the middle of a
        // blurred shadow has a large step too, but its neighbors are almost as large.
        if let Some(best_idx) = best_index
            && best_strength > self.threshold
        {
            // On noisy backgrounds the neighbors carry noise; only what exceeds it is slope.
            let noise_floor = if self.is_noisy { self.threshold } else { 0 };
            let before = if best_idx > 0 {
                (steps[best_idx - 1].1 - noise_floor).max(0)
            } else {
                0
            };
            let after_offset = best_idx + paired_count as usize;
            let after = if after_offset < step_len {
                (steps[after_offset].1 - noise_floor).max(0)
            } else {
                0
            };
            // ...so a sharp step in the run itself (an edge, a hairline) is the edge...
            // Per step: an anti-aliased pair is compared step for step, not as one big jump.
            if best_strength >= ratio * before.max(after) * paired_count {
                return (
                    Some(self.refine(best_start, best_end, count, channel, value)),
                    end,
                );
            }
        }

        // ...otherwise the run is a soft ramp, and a sharp step back the other way is the element
        // that casts it (a card at the end of its shadow).
        if let Some((term_idx, term_size)) = terminal {
            let last_step_size = if step_len > 0 {
                steps[step_len - 1].1
            } else {
                0
            };
            if term_size > self.threshold && term_size >= ratio * last_step_size {
                return (
                    Some(self.refine(term_idx, term_idx, count, channel, value)),
                    end,
                );
            }
        }

        (None, end)
    }

    /// The first pixel past the edge: the transition's first pixel, unless the scanned side
    /// covers at least half of it.
    fn refine<F>(&self, start: i32, end: i32, count: i32, channel: usize, value: &F) -> i32
    where
        F: Fn(i32, usize) -> i32,
    {
        let after = (end + if end > start { 0 } else { 1 }).min(count - 1);
        if after <= start {
            return start;
        }
        let before = value(start - 1, channel);
        let partial = value(start, channel);
        let settled = value(after, channel);
        let span = settled - before;
        if span == 0 || (partial - before) * span < 0 || (settled - partial) * span < 0 {
            return start;
        }
        let coverage_of_scanned_side = f64::from(settled - partial) / f64::from(span);
        if coverage_of_scanned_side >= 0.5 {
            start + 1
        } else {
            start
        }
    }
}

/// Running mean of the last four matched pixels, in fixed storage (reset per line, zero allocation).
struct Reference {
    reds: [i32; 4],
    greens: [i32; 4],
    blues: [i32; 4],
    count: i32,
    next: usize,
    sum: (i32, i32, i32),
}

impl Reference {
    fn new(length: usize) -> Self {
        debug_assert_eq!(length, 4, "Reference keeps exactly four pixels");
        Self {
            reds: [0; 4],
            greens: [0; 4],
            blues: [0; 4],
            count: 0,
            next: 0,
            sum: (0, 0, 0),
        }
    }

    fn reset(&mut self, r: i32, g: i32, b: i32) {
        self.reds = [r, 0, 0, 0];
        self.greens = [g, 0, 0, 0];
        self.blues = [b, 0, 0, 0];
        self.count = 1;
        self.next = 1;
        self.sum = (r, g, b);
    }

    fn add(&mut self, r: i32, g: i32, b: i32) {
        if self.count < 4 {
            self.count += 1;
        } else {
            self.sum.0 -= self.reds[self.next];
            self.sum.1 -= self.greens[self.next];
            self.sum.2 -= self.blues[self.next];
        }
        self.reds[self.next] = r;
        self.greens[self.next] = g;
        self.blues[self.next] = b;
        self.next = (self.next + 1) & 3;
        self.sum.0 += r;
        self.sum.1 += g;
        self.sum.2 += b;
    }

    /// Whether any channel is more than `threshold` from the mean (no division).
    #[inline(always)]
    fn exceeds(&self, r: i32, g: i32, b: i32, threshold: i32) -> bool {
        let count = i64::from(self.count);
        let limit = i64::from(threshold) * count;
        (i64::from(r) * count - i64::from(self.sum.0)).abs() > limit
            || (i64::from(g) * count - i64::from(self.sum.1)).abs() > limit
            || (i64::from(b) * count - i64::from(self.sum.2)).abs() > limit
    }

    /// Largest channel deviation from the mean, and which channel it is in.
    fn deviation(&self, r: i32, g: i32, b: i32) -> (i32, usize) {
        let n = self.count;
        let dr = (r * n - self.sum.0).abs() / n;
        let dg = (g * n - self.sum.1).abs() / n;
        let db = (b * n - self.sum.2).abs() / n;
        if dr >= dg && dr >= db {
            (dr, 0)
        } else if dg >= db {
            (dg, 1)
        } else {
            (db, 2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_raster(
        width: i32,
        height: i32,
        mut pixel: impl FnMut(i32, i32) -> (u8, u8, u8),
    ) -> MeasureRaster {
        let mut bytes = vec![255u8; (width as usize) * (height as usize) * 4];
        for y in 0..height {
            for x in 0..width {
                let (r, g, b) = pixel(x, y);
                let offset = ((y as usize) * (width as usize) + (x as usize)) * 4;
                bytes[offset] = r;
                bytes[offset + 1] = g;
                bytes[offset + 2] = b;
            }
        }
        MeasureRaster::from_raw_rgba(width, height, bytes).unwrap()
    }

    /// White 100×60 canvas with a black 1px-bordered box at x 20..=59, y 10..=39 (inclusive).
    fn boxed_raster() -> MeasureRaster {
        make_raster(100, 60, |x, y| {
            let on_border = ((x == 20 || x == 59) && (10..=39).contains(&y))
                || ((y == 10 || y == 39) && (20..=59).contains(&x));
            if on_border {
                (0, 0, 0)
            } else {
                (255, 255, 255)
            }
        })
    }

    #[test]
    fn span_inside_box_measures_inner_gap() {
        let raster = boxed_raster();
        let span =
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(30, 20), MeasureAxis::Both, 8);
        assert_eq!(span.left, 21);
        assert_eq!(span.right, 58);
        assert_eq!(span.top, 11);
        assert_eq!(span.bottom, 38);
        assert_eq!(span.width(), Some(38));
        assert_eq!(span.height(), Some(28));
    }

    #[test]
    fn span_outside_box_measures_gap_to_edges() {
        let raster = boxed_raster();
        let span =
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(5, 20), MeasureAxis::Both, 8);
        assert_eq!(span.left, 0);
        assert_eq!(span.right, 19);
        assert_eq!(span.width(), Some(20));
        assert_eq!(span.height(), Some(60));
    }

    #[test]
    fn span_axis_lock_skips_other_axis() {
        let raster = boxed_raster();
        let horizontal = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(30, 20),
            MeasureAxis::Horizontal,
            8,
        );
        assert_eq!(horizontal.width(), Some(38));
        assert_eq!(horizontal.height(), None);

        let vertical =
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(30, 20), MeasureAxis::Vertical, 8);
        assert_eq!(vertical.width(), None);
        assert_eq!(vertical.height(), Some(28));
    }

    #[test]
    fn span_tolerance_absorbs_near_colors() {
        let raster = make_raster(20, 4, |x, _| {
            if x < 10 {
                (200, 200, 200)
            } else {
                (205, 205, 205)
            }
        });
        assert_eq!(
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(2, 1), MeasureAxis::Horizontal, 8)
                .width(),
            Some(20)
        );
        assert_eq!(
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(2, 1), MeasureAxis::Horizontal, 2)
                .width(),
            Some(10)
        );
    }

    #[test]
    fn span_clamps_origin_to_raster() {
        let raster = boxed_raster();
        let span =
            MeasureEdgeScanner::span(&raster, MeasurePixel::new(-5, 500), MeasureAxis::Both, 8);
        assert_eq!(span.origin, MeasurePixel::new(0, 59));
    }

    #[test]
    fn span_finds_low_contrast_edge_on_flat_background() {
        let raster = make_raster(60, 20, |x, _| {
            if (20..40).contains(&x) {
                (42, 42, 42)
            } else {
                (38, 38, 38)
            }
        });
        let span = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(30, 10),
            MeasureAxis::Horizontal,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(span.left, 20);
        assert_eq!(span.right, 39);
    }

    #[test]
    fn span_walks_through_shadow_ramp_to_card_edge() {
        let raster = make_raster(100, 4, |x, _| {
            if x >= 60 {
                return (255, 255, 255);
            }
            let value = if x < 40 { 236 } else { 236 - (x - 40) * 3 } as u8;
            (value, value, value)
        });
        let span = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(10, 1),
            MeasureAxis::Horizontal,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(span.left, 0);
        assert_eq!(span.right, 59);
    }

    #[test]
    fn span_ignores_slow_gradient() {
        let raster = make_raster(4, 200, |_, y| {
            let value = (246 - y / 4) as u8;
            (value, value, value)
        });
        let span = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(1, 100),
            MeasureAxis::Vertical,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(span.height(), Some(200));
    }

    #[test]
    fn span_counts_mostly_covered_anti_aliased_pixel() {
        let raster = make_raster(60, 4, |x, _| match x {
            20 | 39 => (64, 64, 64),
            21..=38 => (0, 0, 0),
            _ => (255, 255, 255),
        });
        let inside = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(30, 1),
            MeasureAxis::Horizontal,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(inside.width(), Some(20));

        let gap = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(5, 1),
            MeasureAxis::Horizontal,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(gap.right, 19);
    }

    #[test]
    fn span_ignores_material_noise() {
        let mut state: u64 = 42;
        let raster = make_raster(300, 40, |x, _| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((state >> 33) % 11) as i32 - 5;
            let base = if (100..200).contains(&x) { 255 } else { 236 };
            let value = (base + noise).clamp(0, 255) as u8;
            (value, value, value)
        });
        let gap = MeasureEdgeScanner::span(
            &raster,
            MeasurePixel::new(50, 20),
            MeasureAxis::Horizontal,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(gap.left, 0);
        assert_eq!(gap.right, 99);
    }

    #[test]
    fn snap_tightens_over_gradient_background() {
        let raster = make_raster(120, 120, |x, y| {
            if (40..80).contains(&x) && (30..70).contains(&y) {
                return (52, 120, 246);
            }
            let value = (246 - y / 4) as u8;
            (value, value, value)
        });
        let snapped = MeasureEdgeScanner::snap(
            MeasurePixelRect::new(5, 5, 110, 110),
            &raster,
            MeasureEdgeScanner::DEFAULT_TOLERANCE,
        );
        assert_eq!(snapped, MeasurePixelRect::new(40, 30, 79, 69));
    }

    #[test]
    fn snap_tightens_to_drawn_shape() {
        let raster = boxed_raster();
        let snapped = MeasureEdgeScanner::snap(MeasurePixelRect::new(5, 2, 80, 55), &raster, 8);
        assert_eq!(snapped, MeasurePixelRect::new(20, 10, 59, 39));
    }

    #[test]
    fn snap_keeps_rect_over_uniform_area() {
        let raster = boxed_raster();
        let rect = MeasurePixelRect::new(70, 45, 90, 55);
        assert_eq!(MeasureEdgeScanner::snap(rect, &raster, 8), rect);
    }

    #[test]
    fn noise_level_and_border_noise_level() {
        let flat = boxed_raster();
        // Flat region away from box border has 0 noise.
        assert_eq!(MeasureEdgeScanner::noise_level(&flat, 80, 50, 4), 0.0);
        assert_eq!(
            MeasureEdgeScanner::border_noise_level(MeasurePixelRect::new(5, 2, 80, 55), &flat),
            0.0
        );
    }
}
